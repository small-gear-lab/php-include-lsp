//! LSP クライアント。子プロセスの言語サーバーと stdio で話す。
//! ファイルは、問い合わせがあったものだけを `didOpen` する（全ファイルは開かない）。

use std::{
	collections::HashMap,
	path::{Path, PathBuf},
	process::Stdio,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicI64, Ordering},
	},
	time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::{
	io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
	process::{Child, ChildStdin, ChildStdout, Command},
	sync::{Mutex, Notify, oneshot},
};

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>>;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const READY_MAX_WAIT: Duration = Duration::from_secs(600);
/// How long the language server has to be quiet, after it began to index, for the index to count as ready. The end of the indexing
/// is logged ("Indexing finished"), so this only matters when that line never comes.
const READY_QUIET: Duration = Duration::from_secs(3);
/// The same, once the indexer has said that it is working through a queue: it logs nothing between the start and the end of the
/// queue, and a large workspace takes a while.
const READY_QUIET_QUEUED: Duration = Duration::from_secs(120);

struct Shared {
	pending: Pending,
	diagnostics: Mutex<HashMap<String, Value>>,
	diag_notify: Notify,
	last_activity: Mutex<Instant>,
	index_started: AtomicBool,
	index_queued: AtomicBool,
	index_done: AtomicBool,
	ready: AtomicBool,
	dead: AtomicBool,
}

pub struct LspClient {
	stdin: Arc<Mutex<ChildStdin>>,
	next_id: AtomicI64,
	shared: Arc<Shared>,
	opened: Mutex<HashMap<String, i32>>,
	root: PathBuf,
	_child: Child,
}

#[must_use]
pub fn path_to_uri(path: &Path) -> String {
	let mut out = String::from("file://");
	for byte in path.to_string_lossy().as_bytes() {
		match byte {
			b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
				out.push(*byte as char);
			}
			other => {
				use std::fmt::Write as _;
				let _ = write!(out, "%{other:02X}");
			}
		}
	}
	out
}

#[must_use]
pub fn uri_to_path(uri: &str) -> String {
	let rest = uri.strip_prefix("file://").unwrap_or(uri);
	let bytes = rest.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'%'
			&& i + 2 < bytes.len()
			&& let Ok(v) = u8::from_str_radix(&rest[i + 1..i + 3], 16)
		{
			out.push(v);
			i += 3;
			continue;
		}
		out.push(bytes[i]);
		i += 1;
	}
	String::from_utf8_lossy(&out).into_owned()
}

/// Write one LSP message: the `Content-Length` header and the body.
///
/// # Errors
///
/// Fails when `writer` cannot be written to or flushed.
pub async fn write_frame<W: AsyncWrite + Unpin>(
	writer: &mut W,
	body: &[u8],
) -> std::io::Result<()> {
	writer
		.write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
		.await?;
	writer.write_all(body).await?;
	writer.flush().await
}

/// Read the body of one LSP message; `None` at the end of the stream (or when the header has no length).
///
/// # Errors
///
/// Fails when `reader` cannot be read from or the header is not valid.
pub async fn read_frame<R: AsyncBufRead + Unpin>(
	reader: &mut R,
) -> std::io::Result<Option<Vec<u8>>> {
	let mut length: Option<usize> = None;
	loop {
		let mut line = String::new();
		if reader.read_line(&mut line).await? == 0 {
			return Ok(None);
		}
		let line = line.trim_end();
		if line.is_empty() {
			break;
		}
		if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
			length = value.trim().parse().ok();
		}
	}
	let Some(length) = length else {
		return Ok(None);
	};
	let mut body = vec![0u8; length];
	reader.read_exact(&mut body).await?;
	Ok(Some(body))
}

async fn write_message(stdin: &Mutex<ChildStdin>, message: &Value) -> Result<()> {
	let body = serde_json::to_vec(message)?;
	let mut guard = stdin.lock().await;
	write_frame(&mut *guard, &body).await?;
	drop(guard);
	Ok(())
}

async fn read_message(reader: &mut BufReader<ChildStdout>) -> Result<Option<Value>> {
	match read_frame(reader).await? {
		Some(body) => Ok(Some(serde_json::from_slice(&body)?)),
		None => Ok(None),
	}
}

async fn read_loop(
	mut reader: BufReader<ChildStdout>,
	stdin: Arc<Mutex<ChildStdin>>,
	shared: Arc<Shared>,
) {
	loop {
		let Ok(Some(message)) = read_message(&mut reader).await else {
			break;
		};
		*shared.last_activity.lock().await = Instant::now();
		let method = message
			.get("method")
			.and_then(Value::as_str)
			.map(str::to_owned);
		let id = message.get("id").cloned();
		match (method, id) {
			// サーバーからの要求（応答が要る）
			(Some(method), Some(id)) => {
				let result = if method == "workspace/configuration" {
					let count = message["params"]["items"].as_array().map_or(0, Vec::len);
					Value::Array(vec![Value::Null; count])
				} else {
					Value::Null
				};
				let _ = write_message(
					&stdin,
					&json!({"jsonrpc": "2.0", "id": id, "result": result}),
				)
				.await;
			}
			// サーバーからの通知
			(Some(method), None) => match method.as_str() {
				"textDocument/publishDiagnostics" => {
					if let Some(uri) = message["params"]["uri"].as_str() {
						shared
							.diagnostics
							.lock()
							.await
							.insert(uri.to_owned(), message["params"]["diagnostics"].clone());
						shared.diag_notify.notify_waiters();
					}
				}
				"window/logMessage" => {
					let text = message["params"]["message"].as_str().unwrap_or("");
					if text.contains("Index") {
						eprintln!(
							"[lsp {}] {}",
							std::time::SystemTime::now()
								.duration_since(std::time::UNIX_EPOCH)
								.map_or(0, |d| d.as_secs() % 100_000),
							text.chars().take(160).collect::<String>()
						);
					}
					if text.contains("Indexer:") {
						shared.index_started.store(true, Ordering::SeqCst);
					}
					if text.contains("Processing queue") {
						shared.index_queued.store(true, Ordering::SeqCst);
					}
					if text.contains("Indexing ended")
						|| (text.contains("files indexed") && !text.contains("cancelled"))
					{
						shared.index_done.store(true, Ordering::SeqCst);
					}
				}
				_ => {}
			},
			// 要求への応答
			(None, Some(id)) => {
				if let Some(id) = id.as_i64()
					&& let Some(sender) = shared.pending.lock().await.remove(&id)
				{
					let outcome = message.get("error").map_or_else(
						|| Ok(message.get("result").cloned().unwrap_or(Value::Null)),
						|error| Err(error.to_string()),
					);
					let _ = sender.send(outcome);
				}
			}
			(None, None) => {}
		}
	}
	shared.dead.store(true, Ordering::SeqCst);
	for (_, sender) in shared.pending.lock().await.drain() {
		let _ = sender.send(Err("言語サーバーのプロセスが終了した".to_owned()));
	}
}

impl LspClient {
	/// Start the language server and complete the `initialize` handshake.
	///
	/// # Errors
	///
	/// Fails when the server cannot be started or does not answer `initialize`.
	pub async fn start(
		root: PathBuf,
		command: &str,
		args: &[String],
		init_options: Value,
	) -> Result<Self> {
		let mut child = Command::new(command)
			.args(args)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::inherit())
			.kill_on_drop(true)
			.spawn()
			.with_context(|| format!("言語サーバーを起動できない: {command}"))?;
		let stdin = Arc::new(Mutex::new(child.stdin.take().context("stdin を取れない")?));
		let stdout = child.stdout.take().context("stdout を取れない")?;
		let shared = Arc::new(Shared {
			pending: Arc::new(Mutex::new(HashMap::new())),
			diagnostics: Mutex::new(HashMap::new()),
			diag_notify: Notify::new(),
			last_activity: Mutex::new(Instant::now()),
			index_started: AtomicBool::new(false),
			index_queued: AtomicBool::new(false),
			index_done: AtomicBool::new(false),
			ready: AtomicBool::new(false),
			dead: AtomicBool::new(false),
		});
		tokio::spawn(read_loop(
			BufReader::new(stdout),
			stdin.clone(),
			shared.clone(),
		));

		let client = Self {
			stdin,
			next_id: AtomicI64::new(1),
			shared,
			opened: Mutex::new(HashMap::new()),
			root,
			_child: child,
		};
		let root_uri = path_to_uri(&client.root);
		client
			.request(
				"initialize",
				json!({
					"processId": std::process::id(),
					"clientInfo": {"name": "php-lsp-mcp", "version": env!("CARGO_PKG_VERSION")},
					"rootUri": root_uri,
					"initializationOptions": init_options,
					"workspaceFolders": [{"uri": root_uri, "name": "workspace"}],
					"capabilities": {
						"workspace": {"configuration": true, "workspaceFolders": true, "symbol": {}},
						"textDocument": {
							"synchronization": {},
							"publishDiagnostics": {},
							"references": {},
							"definition": {"linkSupport": false},
							"hover": {"contentFormat": ["plaintext", "markdown"]},
							"documentSymbol": {"hierarchicalDocumentSymbolSupport": false}
						}
					}
				}),
			)
			.await
			.context("initialize に失敗")?;
		client.notify("initialized", json!({})).await?;
		Ok(client)
	}

	pub fn root(&self) -> &Path {
		&self.root
	}

	/// Whether the language server process is still running.
	#[must_use]
	pub fn is_alive(&self) -> bool {
		!self.shared.dead.load(Ordering::SeqCst)
	}

	/// Send a request and wait for its reply.
	///
	/// # Errors
	///
	/// Fails when the server has exited, the request cannot be written, or the server answers with an error.
	pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
		if self.shared.dead.load(Ordering::SeqCst) {
			bail!("言語サーバーのプロセスが終了している");
		}
		let id = self.next_id.fetch_add(1, Ordering::SeqCst);
		let (sender, receiver) = oneshot::channel();
		self.shared.pending.lock().await.insert(id, sender);
		write_message(
			&self.stdin,
			&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
		)
		.await?;
		match tokio::time::timeout(REQUEST_TIMEOUT, receiver).await {
			Ok(Ok(Ok(value))) => Ok(value),
			Ok(Ok(Err(message))) => bail!("{method} が失敗: {message}"),
			Ok(Err(_)) => bail!("{method} の応答を受け取れなかった"),
			Err(_) => {
				self.shared.pending.lock().await.remove(&id);
				bail!("{method} がタイムアウトした")
			}
		}
	}

	/// Send a notification.
	///
	/// # Errors
	///
	/// Fails when the message cannot be written to the server.
	pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
		write_message(
			&self.stdin,
			&json!({"jsonrpc": "2.0", "method": method, "params": params}),
		)
		.await
	}

	/// ワークスペース全体の索引ができるまで待つ（上限あり）。
	pub async fn wait_ready(&self) {
		if self.shared.ready.load(Ordering::SeqCst) {
			return;
		}
		let begin = Instant::now();
		loop {
			if self.shared.index_done.load(Ordering::SeqCst) {
				self.shared.ready.store(true, Ordering::SeqCst);
				return;
			}
			let quiet_for = if self.shared.index_queued.load(Ordering::SeqCst) {
				READY_QUIET_QUEUED
			} else {
				READY_QUIET
			};
			let quiet = self.shared.last_activity.lock().await.elapsed() > quiet_for;
			if self.shared.index_started.load(Ordering::SeqCst) && quiet {
				self.shared.ready.store(true, Ordering::SeqCst);
				return;
			}
			if begin.elapsed() > READY_MAX_WAIT || self.shared.dead.load(Ordering::SeqCst) {
				return;
			}
			tokio::time::sleep(Duration::from_millis(500)).await;
		}
	}

	/// ファイルを開く（開いていなければ）。ファイルの URI を返す。
	///
	/// # Errors
	///
	/// Fails when the file cannot be read or the server cannot be notified.
	pub async fn ensure_open(&self, path: &Path) -> Result<String> {
		let absolute = if path.is_absolute() {
			path.to_path_buf()
		} else {
			self.root.join(path)
		};
		let uri = path_to_uri(&absolute);
		let mut opened = self.opened.lock().await;
		if !opened.contains_key(&uri) {
			let text = tokio::fs::read_to_string(&absolute)
				.await
				.with_context(|| format!("読めないファイル: {}", absolute.display()))?;
			self
				.notify(
					"textDocument/didOpen",
					json!({"textDocument": {"uri": uri, "languageId": "php", "version": 1, "text": text}}),
				)
				.await?;
			opened.insert(uri.clone(), 1);
		}
		drop(opened);
		Ok(uri)
	}

	/// 診断を返す。開いた直後は、届くまで少し待つ。
	pub async fn diagnostics(&self, uri: &str) -> Value {
		let wait = async {
			loop {
				let notified = self.shared.diag_notify.notified();
				if let Some(found) = self.shared.diagnostics.lock().await.get(uri) {
					return found.clone();
				}
				notified.await;
			}
		};
		tokio::time::timeout(Duration::from_secs(20), wait)
			.await
			.unwrap_or(Value::Array(vec![]))
	}
}
