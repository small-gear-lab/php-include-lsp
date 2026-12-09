//! The client of the resident daemon (`php-include-daemon`): finds it, starts it on demand, replaces an outdated one, and sends
//! it requests over the Unix socket. One JSON object per line; a reply is `{id, ok: true, result, meta}` or
//! `{id, ok: false, error: {code, message}}`. `meta` says which index the result comes from: while it is being built,
//! `meta.provisional` is true and `meta.progress` is `{done, total}`.

use std::{
	fmt,
	os::unix::{fs::PermissionsExt, process::CommandExt},
	path::{Path, PathBuf},
	process::{Command, Stdio},
	time::{Duration, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::{
	io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
	net::UnixStream,
	sync::Mutex,
	time::{sleep, timeout},
};

/// The shape of the requests and replies. The daemon reports its own in `ping`; a client replaces a daemon that has another.
pub const PROTOCOL: u32 = 1;

/// `$XDG_RUNTIME_DIR/php-include-lsp` (or `/tmp/php-include-lsp-<uid>-run/php-include-lsp`), created with mode 0700.
#[must_use]
pub fn runtime_dir() -> PathBuf {
	let base = std::env::var("XDG_RUNTIME_DIR")
		.ok()
		.filter(|v| !v.is_empty())
		.unwrap_or_else(|| format!("/tmp/php-include-lsp-{}-run", unsafe { libc::getuid() }));
	let dir = PathBuf::from(base).join("php-include-lsp");
	let _ = std::fs::create_dir_all(&dir);
	let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
	dir
}

#[derive(Debug)]
pub enum Error {
	/// The daemon cannot be reached or started.
	Io(String),
	/// The daemon answered with an error (`no_mapping_file`, `bad_request`, ...).
	Daemon { code: String, message: String },
	/// The reply is not in the shape of this protocol (an older daemon).
	Protocol(String),
}

impl fmt::Display for Error {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(m) | Self::Protocol(m) => write!(f, "{m}"),
			Self::Daemon { code, message } => write!(f, "{code}: {message}"),
		}
	}
}

impl std::error::Error for Error {}

fn io_error(context: &str, e: impl fmt::Display) -> Error {
	Error::Io(format!("{context}: {e}"))
}

/// A successful reply: the result and the `meta` of the index it comes from.
#[derive(Debug, Clone)]
pub struct Reply {
	pub result: Value,
	pub meta: Option<Value>,
}

impl Reply {
	#[must_use]
	pub fn root(&self) -> Option<&str> {
		self.meta.as_ref()?.get("root")?.as_str()
	}

	/// True while the index is still being built: the answer is made of the files read so far.
	pub fn provisional(&self) -> bool {
		self
			.meta
			.as_ref()
			.and_then(|m| m.get("provisional"))
			.and_then(Value::as_bool)
			.unwrap_or(false)
	}

	/// `(files read, files in all)` of the index that is being built.
	#[must_use]
	pub fn progress(&self) -> (u64, u64) {
		let progress = self.meta.as_ref().and_then(|m| m.get("progress"));
		let number = |key: &str| {
			progress
				.and_then(|p| p.get(key))
				.and_then(Value::as_u64)
				.unwrap_or(0)
		};
		(number("done"), number("total"))
	}
}

pub struct Client {
	binary: PathBuf,
	checked: Mutex<bool>,
}

impl Client {
	#[must_use]
	pub fn new(binary: PathBuf) -> Self {
		Self {
			binary,
			checked: Mutex::new(false),
		}
	}

	/// `$PHP_INCLUDE_DAEMON_BIN`, else `php-include-daemon` next to the running executable.
	#[must_use]
	pub fn default_binary() -> PathBuf {
		if let Some(path) = std::env::var_os("PHP_INCLUDE_DAEMON_BIN") {
			return PathBuf::from(path);
		}
		std::env::current_exe()
			.ok()
			.and_then(|exe| exe.parent().map(|dir| dir.join("php-include-daemon")))
			.unwrap_or_else(|| PathBuf::from("php-include-daemon"))
	}

	fn socket() -> PathBuf {
		runtime_dir().join("daemon.sock")
	}

	async fn request(&self, method: &str, params: &Value, limit: Duration) -> Result<Reply, Error> {
		let exchange = async {
			let stream = UnixStream::connect(Self::socket())
				.await
				.map_err(|e| io_error("cannot connect to the daemon", e))?;
			let (reader, mut writer) = stream.into_split();
			let line = format!("{}\n", json!({"id": 1, "method": method, "params": params}));
			writer
				.write_all(line.as_bytes())
				.await
				.map_err(|e| io_error("cannot send to the daemon", e))?;
			let mut reply = String::new();
			BufReader::new(reader)
				.read_line(&mut reply)
				.await
				.map_err(|e| io_error("cannot read from the daemon", e))?;
			Ok::<String, Error>(reply)
		};
		let reply = timeout(limit, exchange)
			.await
			.map_err(|_| Error::Io(format!("the daemon did not answer {method} in time")))??;
		let value: Value = serde_json::from_str(&reply)
			.map_err(|e| Error::Protocol(format!("bad reply from the daemon: {e}")))?;
		match value.get("ok").and_then(Value::as_bool) {
			None => Err(Error::Protocol(
				"the daemon speaks an older protocol".into(),
			)),
			Some(false) => {
				let text = |key: &str| value["error"][key].as_str().unwrap_or("").to_owned();
				Err(Error::Daemon {
					code: text("code"),
					message: text("message"),
				})
			}
			Some(true) => Ok(Reply {
				result: value.get("result").cloned().unwrap_or(Value::Null),
				meta: value.get("meta").filter(|m| !m.is_null()).cloned(),
			}),
		}
	}

	fn binary_mtime(&self) -> Option<String> {
		let modified = std::fs::metadata(&self.binary).ok()?.modified().ok()?;
		Some(
			modified
				.duration_since(UNIX_EPOCH)
				.ok()?
				.as_nanos()
				.to_string(),
		)
	}

	fn up_to_date(&self, info: &Value) -> bool {
		info["protocol"].as_u64() == Some(u64::from(PROTOCOL))
			&& info["binary"]["mtime_ns"].as_str().map(str::to_owned) == self.binary_mtime()
	}

	async fn spawn(&self) -> Result<Value, Error> {
		if !is_executable(&self.binary) {
			return Err(Error::Io(format!(
				"{} is missing; run `cargo build --release`",
				self.binary.display()
			)));
		}
		let log = std::fs::OpenOptions::new()
			.create(true)
			.append(true)
			.open(runtime_dir().join("daemon.log"))
			.map_err(|e| io_error("cannot open daemon.log", e))?;
		let mut command = Command::new(&self.binary);
		command
			.stdin(Stdio::null())
			.stdout(log.try_clone().map_err(|e| io_error("daemon.log", e))?)
			.stderr(log);
		unsafe {
			command.pre_exec(|| {
				libc::setsid(); // the daemon must outlive this process
				Ok(())
			});
		}
		command
			.spawn()
			.map_err(|e| io_error("cannot start the daemon", e))?;
		for _ in 0..100 {
			sleep(Duration::from_millis(50)).await;
			if let Ok(reply) = self
				.request("ping", &json!({}), Duration::from_secs(2))
				.await
			{
				return Ok(reply.result);
			}
		}
		Err(Error::Io(format!(
			"the daemon did not start; see {}",
			runtime_dir().join("daemon.log").display()
		)))
	}

	/// Make sure an up-to-date daemon is running.
	///
	/// # Errors
	///
	/// Fails when the daemon cannot be started or does not answer.
	pub async fn ensure(&self) -> Result<(), Error> {
		let mut checked = self.checked.lock().await;
		if *checked {
			return Ok(());
		}
		let info = match self
			.request("ping", &json!({}), Duration::from_secs(2))
			.await
		{
			Ok(reply) => reply.result,
			Err(Error::Protocol(_)) => json!({}), // the Python daemon of an older version: replaced below
			Err(_) => self.spawn().await?,
		};
		if !self.up_to_date(&info) {
			let _ = self
				.request("shutdown", &json!({}), Duration::from_secs(2))
				.await;
			for _ in 0..100 {
				if !Self::socket().exists() {
					break;
				}
				sleep(Duration::from_millis(50)).await;
			}
			self.spawn().await?;
		}
		*checked = true;
		drop(checked);
		Ok(())
	}

	/// Send a request (starting the daemon first if need be). If the daemon has exited in the meantime (it exits when idle),
	/// it is started again and the request is sent once more.
	///
	/// # Errors
	///
	/// Fails when the daemon cannot be started or does not answer; an error the daemon itself answers with is `Error::Daemon`.
	pub async fn call(&self, method: &str, params: Value, limit: Duration) -> Result<Reply, Error> {
		self.ensure().await?;
		match self.request(method, &params, limit).await {
			Err(Error::Io(_)) => {
				*self.checked.lock().await = false;
				self.ensure().await?;
				self.request(method, &params, limit).await
			}
			other => other,
		}
	}
}

fn is_executable(path: &Path) -> bool {
	std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
