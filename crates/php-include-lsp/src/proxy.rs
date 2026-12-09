//! An LSP front-end for Intelephense (stdio) that understands include/require. Runs two Intelephense versions in parallel.
//!
//! What it does
//! 1. Answers configuration requests: Claude Code does not answer the server's `workspace/configuration` requests, but
//!    Intelephense reads settings such as `files.associations` (index .tpl as PHP) through them, so the proxy intercepts the
//!    requests and answers with the `settings` of the plugin's `.lsp.json`.
//! 2. Runs two versions in parallel: Intelephense reports diagnostics for a single PHP version only, so two processes are
//!    started. The primary (settings from `.lsp.json`) answers every request and reports diagnostics for its PHP version. The
//!    secondary (`secondary` in `proxy.json`, e.g. phpVersion 7.2) receives only file open/close/change notifications and
//!    returns only diagnostics: those identical to the primary's (same range and code) are dropped, the rest get a label prefix
//!    and are merged into the primary's.
//! 3. Resolves constants in include expressions with a per-repository mapping file (go to definition on include statements),
//!    asks the resident daemon for the reverse include index (findReferences at line 1, column 1 of a file) and sorts
//!    "undefined variable" diagnostics by the include flow.
//! 4. Answers to references / definition / implementation requests are limited to the repository of the file asked about (the
//!    nearest directory above it with a mapping file; else its workspace folder, when there are several). Intelephense treats
//!    everything it has seen as one workspace, so that a symbol that exists in two products of one code base would list the
//!    places of both.
//!
//! Everything else passes through unchanged. stdout is reserved for the LSP protocol; logs go to stderr.
//! Config directory: `$CLAUDE_PLUGIN_ROOT` (set by Claude Code) or `~/.config/php-include-lsp`, with `.lsp.json` and `proxy.json`.
//! The Intelephense binary: `$INTELEPHENSE_BIN`, else `intelephense` on PATH. Node memory limit: `--max-old-space-size=4096` per
//! process unless `NODE_OPTIONS` is set.

use std::{
	collections::{HashMap, HashSet},
	path::{Path, PathBuf},
	process::Stdio,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use include_client::{Client, Reply};
use include_resolver::{CONFIG_NAME, find_config, include_paths};
use lsp_client::{path_to_uri, read_frame, uri_to_path, write_frame};
use serde_json::{Value, json};
use tokio::{
	io::BufReader,
	process::{Child, Command},
	sync::mpsc,
};

/// What goes to a process or to the client: a message body, or `None` to close the stream.
type Tx = mpsc::UnboundedSender<Option<Vec<u8>>>;

struct Config {
	intelephense: String,
	lsp_settings: Value,
	secondary: Option<Value>,
	/// scopeInheritance.enabled in proxy.json (on when absent): Intelephense runs with undefinedVariables "on" and the
	/// "undefined variable" diagnostics are sorted by whether the include flow defines the variable.
	inherit: bool,
}

fn config_dir() -> PathBuf {
	std::env::var_os("CLAUDE_PLUGIN_ROOT")
		.filter(|v| !v.is_empty())
		.map_or_else(
			|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config/php-include-lsp"),
			PathBuf::from,
		)
}

fn load_json(name: &str) -> Value {
	let path = config_dir().join(name);
	match std::fs::read_to_string(&path)
		.map_err(|e| e.to_string())
		.and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
	{
		Ok(v) => v,
		Err(e) => {
			eprintln!("php-include-lsp: cannot read {name}: {e}");
			json!({})
		}
	}
}

fn find_in_path(name: &str) -> Option<String> {
	std::env::split_paths(&std::env::var_os("PATH")?)
		.map(|d| d.join(name))
		.find(|p| p.is_file())
		.map(|p| p.to_string_lossy().into_owned())
}

impl Config {
	fn load() -> Self {
		let lsp = load_json(".lsp.json");
		let proxy = load_json("proxy.json");
		let lsp_settings = lsp
			.as_object()
			.and_then(|o| o.values().next())
			.cloned()
			.unwrap_or_else(|| json!({}));
		let secondary = proxy
			.get("secondary")
			.filter(|s| s["enabled"].as_bool().unwrap_or(false))
			.cloned();
		let inherit = proxy["scopeInheritance"]["enabled"]
			.as_bool()
			.unwrap_or(true);
		let intelephense = std::env::var("INTELEPHENSE_BIN")
			.ok()
			.filter(|v| !v.is_empty())
			.or_else(|| find_in_path("intelephense"))
			.unwrap_or_else(|| "intelephense".to_owned());
		Self {
			intelephense,
			lsp_settings,
			secondary,
			inherit,
		}
	}

	/// The `settings` of `.lsp.json` for a server (the `intelephense` ones).
	fn settings_for_server(&self) -> Value {
		let mut settings = self
			.lsp_settings
			.get("settings")
			.cloned()
			.unwrap_or_else(|| json!({}));
		if self.inherit {
			settings["intelephense"]["diagnostics"]["undefinedVariables"] = json!("on");
		}
		settings
	}
}

/// One Intelephense process. Configuration requests are answered with its own settings.
struct Server {
	tx: Tx,
	settings: Value,
}

impl Server {
	fn send_bytes(&self, body: &[u8]) {
		let _ = self.tx.send(Some(body.to_vec()));
	}

	fn send(&self, value: &Value) {
		self.send_bytes(value.to_string().as_bytes());
	}

	fn close(&self) {
		let _ = self.tx.send(None);
	}

	fn pick(&self, section: &str) -> Value {
		let mut current = &self.settings;
		for part in section.split('.').filter(|p| !p.is_empty()) {
			match current.get(part) {
				Some(next) => current = next,
				None => return Value::Null,
			}
		}
		current.clone()
	}

	fn answer_configuration(&self, message: &Value) {
		let result: Vec<Value> = message["params"]["items"]
			.as_array()
			.into_iter()
			.flatten()
			.map(|item| self.pick(item["section"].as_str().unwrap_or("")))
			.collect();
		self.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result": result}));
	}
}

fn spawn_server(
	config: &Config,
	settings: Value,
	args: &[String],
) -> std::io::Result<(Server, tokio::process::ChildStdout, Child)> {
	let mut command = Command::new(&config.intelephense);
	command
		.args(args)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.kill_on_drop(true);
	if std::env::var_os("NODE_OPTIONS").is_none() {
		command.env("NODE_OPTIONS", "--max-old-space-size=4096");
	}
	let mut child = command.spawn()?;
	let mut stdin = child.stdin.take().expect("piped");
	let stdout = child.stdout.take().expect("piped");
	let (tx, mut rx) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
	tokio::spawn(async move {
		while let Some(Some(body)) = rx.recv().await {
			if write_frame(&mut stdin, &body).await.is_err() {
				break;
			}
		}
	});
	Ok((Server { tx, settings }, stdout, child))
}

#[derive(Default)]
struct State {
	open_docs: HashMap<String, String>,
	/// uri -> number of publishes (so that a stale computation cannot overwrite a newer one)
	pub_seq: HashMap<String, u64>,
	/// repository roots whose readiness is being awaited
	waiting: HashSet<String>,
	diag_primary: HashMap<String, Vec<Value>>,
	diag_secondary: HashMap<String, Vec<Value>>,
	last_version: HashMap<String, Value>,
	/// the workspace folders of the client, as paths
	folders: Vec<String>,
	/// request id (as JSON text) -> the repository (or workspace folder) of the file the request is about; see `scope_locations`
	scoped: HashMap<String, String>,
}

struct Shared {
	config: Config,
	primary: Server,
	secondary: Option<Server>,
	to_client: Tx,
	client: Client,
	state: Mutex<State>,
	warned: AtomicBool,
}

type Sh = Arc<Shared>;

fn path_of(uri: &str) -> Option<String> {
	uri.starts_with("file://").then(|| uri_to_path(uri))
}

fn notify_client(sh: &Shared, value: &Value) {
	let _ = sh.to_client.send(Some(value.to_string().into_bytes()));
}

/// A request to the daemon; None when it cannot be reached.
async fn ask(sh: &Sh, method: &str, params: Value, seconds: u64) -> Option<Reply> {
	match sh
		.client
		.call(method, params, Duration::from_secs(seconds))
		.await
	{
		Ok(reply) => Some(reply),
		Err(e) => {
			if !sh.warned.swap(true, Ordering::SeqCst) {
				eprintln!("php-include-lsp: the daemon is not available: {e}");
			}
			None
		}
	}
}

/// The primary's diagnostics plus the secondary's that the primary does not have (same range and code), with a label prefix.
fn merged(sh: &Shared, st: &State, uri: &str) -> Vec<Value> {
	let mut out = st.diag_primary.get(uri).cloned().unwrap_or_default();
	let key = |d: &Value| {
		(
			d.get("range").map(Value::to_string).unwrap_or_default(),
			d.get("code").map(Value::to_string).unwrap_or_default(),
		)
	};
	let seen: HashSet<(String, String)> = out.iter().map(key).collect();
	let prefix = sh
		.config
		.secondary
		.as_ref()
		.and_then(|s| s["labelPrefix"].as_str())
		.unwrap_or("[PHP 7.2] ")
		.to_owned();
	for d in st.diag_secondary.get(uri).into_iter().flatten() {
		if seen.contains(&key(d)) {
			continue;
		}
		let mut d = d.clone();
		d["message"] = json!(format!("{prefix}{}", d["message"].as_str().unwrap_or("")));
		out.push(d);
	}
	out
}

fn drop_p1008(diags: Vec<Value>) -> Vec<Value> {
	diags
		.into_iter()
		.filter(|d| d["code"].as_str() != Some("P1008"))
		.collect()
}

fn send_diagnostics(sh: &Shared, uri: &str, version: Option<Value>, diags: &[Value]) {
	let mut params = json!({"uri": uri, "diagnostics": diags});
	if let Some(version) = version {
		params["version"] = version;
	}
	notify_client(
		sh,
		&json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": params}),
	);
}

/// Sort the "undefined variable" diagnostics (P1008) by the include flow, and add a hint listing the includers (the daemon does
/// the work). Without a daemon they cannot be told apart, so they are dropped like "local".
async fn refine(sh: &Sh, uri: &str, diags: Vec<Value>) -> Vec<Value> {
	let Some(path) = path_of(uri) else {
		return diags;
	};
	let Some(reply) = ask(
		sh,
		"refine",
		json!({"path": path, "diagnostics": diags}),
		60,
	)
	.await
	else {
		return drop_p1008(diags);
	};
	if reply.provisional()
		&& let Some(root) = reply.root()
	{
		await_ready(sh, root.to_owned()); // provisional now; re-published when the daemon has built the index
	}
	reply.result["diagnostics"]
		.as_array()
		.cloned()
		.unwrap_or_default()
}

/// Publish the diagnostics of `uri`. Called with the state locked (`st`).
fn publish(sh: &Sh, st: &mut State, uri: &str) {
	let diags = merged(sh, st, uri);
	let version = st.last_version.get(uri).cloned();
	if !sh.config.inherit {
		send_diagnostics(sh, uri, version, &diags);
		return;
	}
	// The computation can take a while: do it in another task instead of holding the state, then publish (unless a newer
	// publish has been started in the meantime).
	let seq = st.pub_seq.entry(uri.to_owned()).or_insert(0);
	*seq += 1;
	let n = *seq;
	let (sh, uri) = (Arc::clone(sh), uri.to_owned());
	tokio::spawn(async move {
		let refined = refine(&sh, &uri, diags).await;
		let st = sh.state.lock().unwrap();
		if st.pub_seq.get(&uri) == Some(&n) {
			send_diagnostics(&sh, &uri, version, &refined);
		}
	});
}

/// Wait in the background until the daemon has indexed the repository, then re-publish the open files' diagnostics.
fn await_ready(sh: &Sh, root: String) {
	if !sh.state.lock().unwrap().waiting.insert(root.clone()) {
		return;
	}
	let sh = Arc::clone(sh);
	tokio::spawn(async move {
		loop {
			match ask(&sh, "wait", json!({"root": root, "timeout": 60}), 90).await {
				Some(reply) if !reply.result["ready"].as_bool().unwrap_or(false) => {}
				_ => break,
			}
		}
		let mut st = sh.state.lock().unwrap();
		st.waiting.remove(&root);
		let docs: Vec<(String, String)> = st
			.open_docs
			.iter()
			.map(|(u, p)| (u.clone(), p.clone()))
			.collect();
		for (uri, path) in docs {
			if path.starts_with(&format!("{root}/")) && st.diag_primary.contains_key(&uri) {
				publish(&sh, &mut st, &uri);
			}
		}
	});
}

/// The workspace folders of an `initialize` request, as paths (the root first, no folder twice).
fn workspace_folders(params: &Value) -> Vec<String> {
	let mut folders: Vec<String> = params["workspaceFolders"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|f| path_of(f["uri"].as_str().unwrap_or("")))
		.collect();
	folders.extend(
		params["rootUri"]
			.as_str()
			.and_then(path_of)
			.or_else(|| params["rootPath"].as_str().map(str::to_owned)),
	);
	let mut seen = HashSet::new();
	folders.retain(|f| !f.is_empty() && seen.insert(f.clone()));
	folders
}

/// `workspace/didChangeWorkspaceFolders`: the folders that were removed and added.
fn apply_folder_change(folders: &mut Vec<String>, params: &Value) {
	let paths = |key: &str| -> Vec<String> {
		params["event"][key]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|f| path_of(f["uri"].as_str().unwrap_or("")))
			.collect()
	};
	let removed = paths("removed");
	folders.retain(|f| !removed.contains(f));
	for added in paths("added") {
		if !folders.contains(&added) {
			folders.push(added);
		}
	}
}

/// The workspace folder that holds `path`: the deepest one, when folders lie inside each other.
fn folder_of<'a>(folders: &'a [String], path: &str) -> Option<&'a str> {
	folders
		.iter()
		.filter(|folder| Path::new(path).starts_with(folder))
		.max_by_key(|folder| Path::new(folder).components().count())
		.map(String::as_str)
}

/// The requests whose answer lists places in the code.
const SCOPED_METHODS: [&str; 5] = [
	"textDocument/references",
	"textDocument/definition",
	"textDocument/declaration",
	"textDocument/implementation",
	"textDocument/typeDefinition",
];

/// The repository that the directory `dir` belongs to: `dir` itself or the nearest directory above it that holds a mapping file.
/// `cache` remembers the answers, since the places of one answer lie in few directories.
fn repository_root(dir: &Path, cache: &mut HashMap<PathBuf, Option<PathBuf>>) -> Option<PathBuf> {
	if let Some(known) = cache.get(dir) {
		return known.clone();
	}
	let found = if dir.join(CONFIG_NAME).is_file() {
		Some(dir.to_path_buf())
	} else {
		dir
			.parent()
			.and_then(|parent| repository_root(parent, cache))
	};
	cache.insert(dir.to_path_buf(), found.clone());
	found
}

/// What the answers about a file are limited to: its repository, else its workspace folder when there are several. Two products
/// of one code base are two repositories, whatever the client calls its workspace folders (Claude Code passes only the folder
/// it was started in).
fn scope_of(
	path: &str,
	folders: &[String],
	cache: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> Option<String> {
	let repository = Path::new(path)
		.parent()
		.and_then(|dir| repository_root(dir, cache));
	repository
		.map(|root| root.to_string_lossy().into_owned())
		.or_else(|| {
			if folders.len() >= 2 {
				folder_of(folders, path).map(str::to_owned)
			} else {
				None
			}
		})
}

/// Drop from the answer to a request about a file of `scope` the places that lie in another repository (or workspace folder). A
/// place that lies in none (a stub of Intelephense, say) stays.
fn scope_locations(result: &mut Value, scope: &str, folders: &[String]) {
	let Some(list) = result.as_array_mut() else {
		return;
	};
	let mut cache = HashMap::new();
	list.retain(|item| {
		let uri = item["uri"].as_str().or_else(|| item["targetUri"].as_str());
		let Some(path) = uri.and_then(path_of) else {
			return true;
		};
		scope_of(&path, folders, &mut cache).is_none_or(|holder| holder == scope)
	});
}

/// Remember what the answer to a request is to be limited to: the repository of the file it is about.
fn scope_request(sh: &Sh, message: &Value) {
	let Some(path) = message["params"]["textDocument"]["uri"]
		.as_str()
		.and_then(path_of)
	else {
		return;
	};
	let folders = sh.state.lock().unwrap().folders.clone();
	if let Some(scope) = scope_of(&path, &folders, &mut HashMap::new()) {
		sh.state
			.lock()
			.unwrap()
			.scoped
			.insert(message["id"].to_string(), scope);
	}
}

/// At `initialize`: have the daemon start indexing the workspace folders, before any file is opened.
fn open_workspace(sh: &Sh, params: &Value) {
	let folders = workspace_folders(params);
	let sh = Arc::clone(sh);
	tokio::spawn(async move {
		for folder in folders {
			let roots: Vec<String> = ask(&sh, "open", json!({"folder": folder}), 30)
				.await
				.and_then(|r| r.result["roots"].as_array().cloned())
				.unwrap_or_default()
				.iter()
				.filter_map(|r| r.as_str().map(str::to_owned))
				.collect();
			for root in roots {
				await_ready(&sh, root);
			}
		}
	});
}

fn location(path: &str, start: (u64, u64), end: (u64, u64)) -> Value {
	json!({"uri": path_to_uri(Path::new(path)), "range": {"start": {"line": start.0, "character": start.1}, "end": {"line": end.0, "character": end.1}}})
}

/// findReferences at line 1, column 1 of a file returns the files that include it (the reverse index). Returns whether it took
/// the request.
fn self_includers_reply(sh: &Sh, message: &Value) -> bool {
	let position = &message["params"]["position"];
	if position["line"].as_u64() != Some(0) || position["character"].as_u64() != Some(0) {
		return false;
	}
	let Some(path) = message["params"]["textDocument"]["uri"]
		.as_str()
		.and_then(path_of)
	else {
		return false;
	};
	if find_config(&path).is_none() {
		return false;
	}
	let (sh, message) = (Arc::clone(sh), message.clone());
	tokio::spawn(async move {
		let ready = ask(&sh, "wait", json!({"path": path, "timeout": 120}), 130)
			.await
			.is_some_and(|r| r.result["ready"].as_bool().unwrap_or(false));
		let refs: Vec<Value> = if ready {
			ask(&sh, "includers", json!({"path": path}), 30)
				.await
				.and_then(|r| r.result["includers"].as_array().cloned())
				.unwrap_or_default()
		} else {
			Vec::new()
		};
		// An LSP location has no label: return the sure includers (exact / candidate); the fuzzy ones (dynamic includes) only
		// when there is nothing else. The hint diagnostic on line 1 always tells them apart.
		let sure: Vec<&Value> = refs
			.iter()
			.filter(|x| x["label"].as_str() != Some("fuzzy"))
			.collect();
		let chosen: Vec<&Value> = if sure.is_empty() {
			refs.iter().collect()
		} else {
			sure
		};
		let locations: Vec<Value> = chosen
			.iter()
			.map(|x| {
				let (line, col, end) = (
					x["line"].as_u64().unwrap_or(0),
					x["col"].as_u64().unwrap_or(0),
					x["end"].as_u64().unwrap_or(0),
				);
				location(x["src"].as_str().unwrap_or(""), (line, col), (line, end))
			})
			.collect();
		if locations.is_empty() {
			sh.primary.send(&message); // no includers: fall back to the normal reference search
		} else {
			notify_client(
				&sh,
				&json!({"jsonrpc": "2.0", "id": message["id"], "result": locations}),
			);
		}
	});
	true
}

/// Reflect opened, changed and saved files in the reverse index.
fn track_document(sh: &Sh, method: &str, params: &Value) {
	let Some(uri) = params["textDocument"]["uri"].as_str() else {
		return;
	};
	if method == "textDocument/didClose" {
		sh.state.lock().unwrap().open_docs.remove(uri);
		return;
	}
	let Some(path) = path_of(uri) else { return };
	if method == "textDocument/didOpen" {
		sh.state
			.lock()
			.unwrap()
			.open_docs
			.insert(uri.to_owned(), path.clone());
	}
	let sh = Arc::clone(sh);
	tokio::spawn(async move {
		ask(&sh, "track", json!({"path": path}), 30).await;
	});
}

/// When the cursor is on an include/require expression (`ROOT_PATH . 'x.php'` and so on), resolve it with the mapping file and
/// answer. Returns whether it answered.
fn self_include_definition(sh: &Sh, message: &Value) -> bool {
	let params = &message["params"];
	let Some(path) = params["textDocument"]["uri"].as_str().and_then(path_of) else {
		return false;
	};
	let (Some(line), Some(character)) = (
		params["position"]["line"].as_u64(),
		params["position"]["character"].as_u64(),
	) else {
		return false;
	};
	let Ok(bytes) = std::fs::read(&path) else {
		return false;
	};
	let text = String::from_utf8_lossy(&bytes);
	let Some(source) = text
		.split('\n')
		.nth(usize::try_from(line).unwrap_or(usize::MAX))
	else {
		return false;
	};
	let targets = include_paths(
		&path,
		source.trim_end_matches('\r'),
		usize::try_from(character).unwrap_or(usize::MAX),
		None,
	);
	if targets.is_empty() {
		return false;
	}
	let locations: Vec<Value> = targets
		.iter()
		.map(|t| location(t, (0, 0), (0, 0)))
		.collect();
	notify_client(
		sh,
		&json!({"jsonrpc": "2.0", "id": message["id"], "result": locations}),
	);
	true
}

/// One message from the client.
fn route(sh: &Sh, body: &[u8]) {
	let Ok(message) = serde_json::from_slice::<Value>(body) else {
		sh.primary.send_bytes(body);
		return;
	};
	let method = message["method"].as_str().unwrap_or("").to_owned();
	let has_id = message.get("id").is_some();
	let both = |body: &[u8]| {
		sh.primary.send_bytes(body);
		if let Some(secondary) = &sh.secondary {
			secondary.send_bytes(body);
		}
	};
	if method == "initialize" {
		sh.state.lock().unwrap().folders = workspace_folders(&message["params"]);
		sh.primary.send_bytes(body);
		if sh.config.inherit {
			open_workspace(sh, &message["params"]);
		}
		if let (Some(secondary), Some(settings)) = (&sh.secondary, &sh.config.secondary) {
			let mut copy = message;
			let mut options = copy["params"]
				.get("initializationOptions")
				.filter(|o| !o.is_null())
				.cloned()
				.unwrap_or_else(|| json!({}));
			if let Some(storage) = options["storagePath"].as_str().filter(|s| !s.is_empty()) {
				options["storagePath"] = json!(format!(
					"{storage}{}",
					settings["storageSuffix"].as_str().unwrap_or("-php72")
				));
			}
			copy["params"]["initializationOptions"] = options;
			secondary.send(&copy);
		}
	} else if method == "textDocument/definition" && has_id && self_include_definition(sh, &message) {
		// on an include statement: resolved with the mapping file and answered here
	} else if method == "textDocument/references"
		&& has_id
		&& sh.config.inherit
		&& self_includers_reply(sh, &message)
	{
		// line 1, column 1 of a file: answered with the includers
	} else if method == "shutdown" {
		both(body);
	} else if !method.is_empty() && !has_id {
		if method == "workspace/didChangeWorkspaceFolders" {
			apply_folder_change(&mut sh.state.lock().unwrap().folders, &message["params"]);
		}
		if sh.config.inherit
			&& matches!(
				method.as_str(),
				"textDocument/didOpen"
					| "textDocument/didChange"
					| "textDocument/didSave"
					| "textDocument/didClose"
			) {
			track_document(sh, &method, &message["params"]);
		}
		// Notifications: everything except pushed configuration and cancellation goes to both
		if matches!(
			method.as_str(),
			"workspace/didChangeConfiguration" | "$/cancelRequest"
		) {
			sh.primary.send_bytes(body);
		} else {
			both(body);
		}
	} else {
		if has_id && SCOPED_METHODS.contains(&method.as_str()) {
			scope_request(sh, &message);
		}
		sh.primary.send_bytes(body); // requests, and replies to the server's requests, go to the primary only
	}
}

/// Start the secondary server (an older PHP version, for its diagnostics only) when the configuration asks for one.
fn spawn_secondary(
	config: &Config,
	args: &[String],
) -> (
	Option<Server>,
	Option<tokio::process::ChildStdout>,
	Option<Child>,
) {
	let mut secondary_parts = None;
	if let Some(settings) = &config.secondary {
		let mut second = config.settings_for_server();
		second["intelephense"]["environment"]["phpVersion"] =
			json!(settings["phpVersion"].as_str().unwrap_or("7.2.0"));
		match spawn_server(config, second, args) {
			Ok(spawned) => secondary_parts = Some(spawned),
			Err(e) => eprintln!("php-include-lsp: cannot start the secondary: {e}"),
		}
	}
	match secondary_parts {
		Some((server, out, child)) => (Some(server), Some(out), Some(child)),
		None => (None, None, None),
	}
}

/// Read the secondary server's output: only its diagnostics are used.
fn spawn_secondary_reader(sh: &Sh, secondary_out: tokio::process::ChildStdout) {
	let reading = Arc::clone(sh);
	tokio::spawn(async move {
		let mut out = BufReader::new(secondary_out);
		let secondary = reading.secondary.as_ref().expect("the secondary exists");
		while let Ok(Some(body)) = read_frame(&mut out).await {
			let Ok(message) = serde_json::from_slice::<Value>(&body) else {
				continue;
			};
			let method = message["method"].as_str().unwrap_or("");
			if method == "workspace/configuration" && message.get("id").is_some() {
				secondary.answer_configuration(&message);
			} else if method == "textDocument/publishDiagnostics" {
				let uri = message["params"]["uri"].as_str().unwrap_or("").to_owned();
				let mut st = reading.state.lock().unwrap();
				st.diag_secondary.insert(
					uri.clone(),
					message["params"]["diagnostics"]
						.as_array()
						.cloned()
						.unwrap_or_default(),
				);
				if st.diag_primary.contains_key(&uri) {
					publish(&reading, &mut st, &uri); // wait for the primary's diagnostics so that duplicates do not flash
				}
			} else if !method.is_empty() && message.get("id").is_some() {
				// accept the secondary's requests (progress creation, capability registration, ...) without doing anything
				secondary.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result": null}));
			}
			// the secondary's responses and progress notifications are dropped
		}
	});
}

/// Everything the primary server says: the diagnostics are merged with the secondary's, the rest goes to the client as it is.
async fn forward_primary(sh: &Sh, primary_out: tokio::process::ChildStdout) {
	let mut out = BufReader::new(primary_out);
	while let Ok(Some(body)) = read_frame(&mut out).await {
		let Ok(message) = serde_json::from_slice::<Value>(&body) else {
			let _ = sh.to_client.send(Some(body));
			continue;
		};
		let method = message["method"].as_str().unwrap_or("");
		if method == "workspace/configuration" && message.get("id").is_some() {
			sh.primary.answer_configuration(&message);
			continue;
		}
		if method == "textDocument/publishDiagnostics" {
			let uri = message["params"]["uri"].as_str().unwrap_or("").to_owned();
			let mut st = sh.state.lock().unwrap();
			st.diag_primary.insert(
				uri.clone(),
				message["params"]["diagnostics"]
					.as_array()
					.cloned()
					.unwrap_or_default(),
			);
			if let Some(version) = message["params"].get("version") {
				st.last_version.insert(uri.clone(), version.clone());
			}
			publish(sh, &mut st, &uri);
			drop(st);
			continue;
		}
		if message.get("method").is_none()
			&& let Some(id) = message.get("id")
		{
			let scoped = {
				let mut st = sh.state.lock().unwrap();
				st.scoped
					.remove(&id.to_string())
					.map(|scope| (scope, st.folders.clone()))
			};
			if let Some((scope, folders)) = scoped {
				let mut message = message;
				if let Some(result) = message.get_mut("result") {
					scope_locations(result, &scope, &folders);
				}
				notify_client(sh, &message);
				continue;
			}
		}
		let _ = sh.to_client.send(Some(body));
	}
}

pub async fn run(args: Vec<String>) -> i32 {
	let config = Config::load();
	let (primary, primary_out, mut primary_child) =
		match spawn_server(&config, config.settings_for_server(), &args) {
			Ok(spawned) => spawned,
			Err(e) => {
				eprintln!("php-include-lsp: cannot start {}: {e}", config.intelephense);
				return 1;
			}
		};
	let (secondary, secondary_out, mut secondary_child) = spawn_secondary(&config, &args);

	// Everything for the client goes through one task, in order.
	let (to_client, mut client_rx) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
	tokio::spawn(async move {
		let mut out = tokio::io::stdout();
		while let Some(Some(body)) = client_rx.recv().await {
			if write_frame(&mut out, &body).await.is_err() {
				break;
			}
		}
	});

	let inherit = config.inherit;
	let sh: Sh = Arc::new(Shared {
		config,
		primary,
		secondary,
		to_client,
		client: Client::new(Client::default_binary()),
		state: Mutex::default(),
		warned: AtomicBool::new(false),
	});

	// client -> servers
	let routing = Arc::clone(&sh);
	tokio::spawn(async move {
		let mut stdin = BufReader::new(tokio::io::stdin());
		while let Ok(Some(body)) = read_frame(&mut stdin).await {
			route(&routing, &body);
		}
		routing.primary.close();
		if let Some(secondary) = &routing.secondary {
			secondary.close();
		}
	});

	// Keep the daemon from exiting as idle while this proxy is alive.
	if inherit {
		let heartbeat = Arc::clone(&sh);
		tokio::spawn(async move {
			loop {
				tokio::time::sleep(Duration::from_secs(300)).await;
				ask(&heartbeat, "ping", json!({}), 10).await;
			}
		});
	}

	// secondary -> (diagnostics only)
	if let Some(secondary_out) = secondary_out {
		spawn_secondary_reader(&sh, secondary_out);
	}

	// primary -> client
	forward_primary(&sh, primary_out).await;
	let code = primary_child
		.wait()
		.await
		.ok()
		.and_then(|s| s.code())
		.unwrap_or(1);
	if let Some(child) = secondary_child.as_mut() {
		let _ = child.start_kill();
	}
	// let the writer task flush what is left
	tokio::time::sleep(Duration::from_millis(100)).await;
	code
}

#[cfg(test)]
mod tests {
	use super::*;

	fn folders(paths: &[&str]) -> Vec<String> {
		paths.iter().map(|p| (*p).to_owned()).collect()
	}

	#[test]
	fn reads_the_folders_of_initialize() {
		let params = json!({
			"rootUri": "file:///work/chuko",
			"workspaceFolders": [{"uri": "file:///work/shinchiku", "name": "s"}, {"uri": "file:///work/chuko", "name": "c"}]
		});
		// the folders first, the root last, nothing twice
		assert_eq!(
			workspace_folders(&params),
			["/work/shinchiku", "/work/chuko"]
		);
		assert_eq!(
			workspace_folders(&json!({"rootPath": "/old/root"})),
			["/old/root"]
		);
		assert_eq!(workspace_folders(&json!({})), Vec::<String>::new());
	}

	#[test]
	fn follows_the_changes_of_the_folders() {
		let mut list = folders(&["/a", "/b"]);
		apply_folder_change(
			&mut list,
			&json!({"event": {"removed": [{"uri": "file:///b"}], "added": [{"uri": "file:///c"}, {"uri": "file:///a"}]}}),
		);
		assert_eq!(list, ["/a", "/c"]);
	}

	#[test]
	fn finds_the_folder_that_holds_a_file() {
		let list = folders(&["/work/app", "/work/app/vendor/lib", "/work/other"]);
		assert_eq!(folder_of(&list, "/work/app/src/a.php"), Some("/work/app"));
		// the deepest folder
		assert_eq!(
			folder_of(&list, "/work/app/vendor/lib/x.php"),
			Some("/work/app/vendor/lib")
		);
		// a folder is not a prefix of the text of a path
		assert_eq!(folder_of(&list, "/work/application/a.php"), None);
		assert_eq!(folder_of(&list, "/elsewhere/a.php"), None);
	}

	#[test]
	fn tells_the_repositories_apart_by_their_mapping_files() {
		let base = std::env::temp_dir().join(format!("php-include-proxy-scope-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&base);
		let (a, b, stubs) = (base.join("a"), base.join("b"), base.join("stubs"));
		for dir in [&a, &b] {
			std::fs::create_dir_all(dir.join("src/deep")).unwrap();
			std::fs::write(dir.join(CONFIG_NAME), "{}").unwrap();
		}
		std::fs::create_dir_all(&stubs).unwrap();
		let place = |path: &Path| json!({"uri": format!("file://{}", path.display()), "range": {}});
		let answer = || {
			json!([
				place(&a.join("src/deep/x.php")),
				place(&b.join("src/y.php")),
				place(&stubs.join("core.php"))
			])
		};
		// one workspace folder only, as Claude Code passes it: the mapping files tell the repositories apart all the same
		let one = folders(&[a.to_str().unwrap()]);
		let mut result = answer();
		scope_locations(&mut result, a.to_str().unwrap(), &one);
		assert_eq!(
			result,
			json!([
				place(&a.join("src/deep/x.php")),
				place(&stubs.join("core.php"))
			])
		);
		let mut result = answer();
		scope_locations(&mut result, b.to_str().unwrap(), &one);
		assert_eq!(
			result,
			json!([place(&b.join("src/y.php")), place(&stubs.join("core.php"))])
		);
		// what a file is limited to: the repository, else the workspace folder when there are several, else nothing
		let mut cache = HashMap::new();
		let file = |dir: &Path, name: &str| dir.join(name).to_string_lossy().into_owned();
		assert_eq!(
			scope_of(&file(&a, "src/deep/x.php"), &one, &mut cache),
			Some(a.to_string_lossy().into_owned())
		);
		assert_eq!(scope_of(&file(&stubs, "core.php"), &one, &mut cache), None);
		let two = folders(&[stubs.to_str().unwrap(), "/elsewhere"]);
		assert_eq!(
			scope_of(&file(&stubs, "core.php"), &two, &mut cache),
			Some(stubs.to_string_lossy().into_owned())
		);
		let _ = std::fs::remove_dir_all(&base);
	}

	#[test]
	fn drops_the_places_of_the_other_folders() {
		let list = folders(&["/work/chuko", "/work/shinchiku"]);
		let place = |path: &str| json!({"uri": format!("file://{path}"), "range": {}});
		let link = |path: &str| json!({"targetUri": format!("file://{path}"), "targetRange": {}});
		let mut result = json!([
			place("/work/chuko/a.php"),
			place("/work/shinchiku/a.php"),
			link("/work/shinchiku/b.php"),
			link("/work/chuko/b.php"),
			place("/opt/intelephense/stubs/core.php"),
			{"uri": "untitled:1"}
		]);
		scope_locations(&mut result, "/work/chuko", &list);
		assert_eq!(
			result,
			json!([
				place("/work/chuko/a.php"),
				link("/work/chuko/b.php"),
				place("/opt/intelephense/stubs/core.php"),
				{"uri": "untitled:1"}
			])
		);
		// the other way round
		let mut result = json!([place("/work/chuko/a.php"), place("/work/shinchiku/a.php")]);
		scope_locations(&mut result, "/work/shinchiku", &list);
		assert_eq!(result, json!([place("/work/shinchiku/a.php")]));
		// not a list (one place, or nothing): left as it is
		let mut single = place("/work/shinchiku/a.php");
		scope_locations(&mut single, "/work/chuko", &list);
		assert_eq!(single, place("/work/shinchiku/a.php"));
		let mut nothing = Value::Null;
		scope_locations(&mut nothing, "/work/chuko", &list);
		assert_eq!(nothing, Value::Null);
	}
}
