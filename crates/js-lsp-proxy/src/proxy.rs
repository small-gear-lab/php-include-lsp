//! The messages between the client and the language server, as pure functions.
//!
//! `from_client` and `from_server` take one message and return what is to be sent on, so the proxy can be tested without a
//! language server.
//!
//! Only the standard protocol is used with the server (see docs/js-lsp-proxy.md): it is a JavaScript server that is told the
//! documents of the repository as JavaScript files of a mirror workspace. The workspace has one project for each page (the
//! scripts and the inline code of the files of one page, which is the scope of a legacy page), or one project for all the
//! files of `--preload`.

use std::{
	collections::{HashMap, HashSet},
	fs,
	path::{Path, PathBuf},
};

use js_tags::inline_scripts;
use lsp_client::{path_to_uri, uri_to_path};
use serde_json::{Value, json};

use crate::{
	mirror::{Mirror, is_template},
	vdoc::virtual_text,
};

/// The commands the client can run with `workspace/executeCommand`.
/// The ids of the requests that the proxy makes itself (the answers of the client are not for the server).
const OWN_ID: &str = "js-lsp-proxy-";

pub const SET_PAGE: &str = "js-lsp-proxy.setPage";
pub const PAGES: &str = "js-lsp-proxy.pages";

/// What the proxy sends on after one message.
#[derive(Debug, Default)]
pub struct Out {
	pub to_server: Vec<Value>,
	pub to_client: Vec<Value>,
	/// the answers were made from an include index that is still being built: call `Proxy::index_ready` when it is ready
	pub wait_ready: bool,
}

/// One page: an entry point and the files whose scripts and inline code its browser runs. Paths are repository-relative.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
	pub entry: String,
	pub scripts: Vec<String>,
	pub templates: Vec<String>,
}

/// Where the pages come from (the include graph of the repository).
pub trait Pages: Send {
	/// The repository the client works on (called when the client starts).
	fn start(&mut self, _repo: &Path) {}
	/// The page a file is shown in when the client has not chosen one.
	fn page_for(&mut self, rel: &str) -> Option<Page>;
	/// The page of an entry point.
	fn page_of(&mut self, entry: &str) -> Option<Page>;
	/// The entry points a file belongs to.
	fn entries_of(&mut self, rel: &str) -> Vec<String>;
	/// `(done, total)` of the include index when the last answers came from one that is still being built.
	fn provisional(&mut self) -> Option<(u64, u64)> {
		None
	}
}

/// One project of the mirror: a directory, what it is for, and the files that are open in it.
struct Project {
	dir: PathBuf,
	/// the entry point of the page; empty for the project of `--preload`
	entry: String,
	files: HashSet<String>,
	/// the page was made from an include index that was still being built: it may lack files
	provisional: bool,
}

pub struct Proxy {
	mirror_root: PathBuf,
	/// directories (or files) of JavaScript that are shown at the start when there are no pages
	preload: Vec<PathBuf>,
	pages: Option<Box<dyn Pages>>,
	mirror: Option<Mirror>,
	initialize_id: Option<Value>,
	projects: Vec<Project>,
	/// the text of the documents the client has open, by repository-relative path
	buffers: HashMap<String, String>,
	/// the project a document of the client is shown in
	active: HashMap<String, usize>,
	/// the entry point the client chose with `SET_PAGE`
	context: Option<String>,
	versions: HashMap<String, i64>,
	/// `(done, total)` of the include index while the pages are made from one that is being built
	provisional: Option<(u64, u64)>,
	/// the requests for diagnostics that have not been answered: the id (as text) and the project
	pulls: HashMap<String, usize>,
	refreshes: u64,
}

const TSCONFIG: &str = r#"{ "compilerOptions": { "allowJs": true, "checkJs": true, "noEmit": true, "target": "es2015" }, "include": ["**/*.js"] }
"#;

fn text_document_uri(params: &Value) -> Option<&str> {
	params.get("textDocument")?.get("uri")?.as_str()
}

fn javascript_files(path: &Path, out: &mut Vec<PathBuf>) {
	if path.is_file() {
		if path.extension().is_some_and(|e| e == "js") {
			out.push(path.to_owned());
		}
		return;
	}
	let Ok(entries) = fs::read_dir(path) else {
		return;
	};
	let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
	entries.sort();
	for entry in entries {
		javascript_files(&entry, out);
	}
}

fn reply(id: &Value, result: &Value) -> Value {
	json!({"jsonrpc": "2.0", "id": id, "result": result})
}

impl Proxy {
	/// A proxy with the files of `preload` as its only project, or with pages when `pages` is given.
	#[must_use]
	pub fn new(mirror_root: PathBuf, preload: Vec<PathBuf>, pages: Option<Box<dyn Pages>>) -> Self {
		Self {
			mirror_root,
			preload,
			pages,
			mirror: None,
			initialize_id: None,
			projects: Vec::new(),
			buffers: HashMap::new(),
			active: HashMap::new(),
			context: None,
			versions: HashMap::new(),
			provisional: None,
			pulls: HashMap::new(),
			refreshes: 0,
		}
	}

	fn shown_text(rel: &str, text: &str) -> String {
		if is_template(Path::new(rel)) {
			virtual_text(text, &inline_scripts(text))
		} else {
			text.to_owned()
		}
	}

	fn rel_of(&self, uri: &str) -> Option<String> {
		let mirror = self.mirror.as_ref()?;
		let path = PathBuf::from(uri_to_path(uri));
		path
			.strip_prefix(&mirror.repo)
			.ok()
			.map(|p| p.to_string_lossy().into_owned())
	}

	fn mirror_uri(&self, project: usize, rel: &str) -> Option<String> {
		let mirror = self.mirror.as_ref()?;
		let path = mirror.mirror_path(&self.projects[project].dir, &mirror.repo.join(rel))?;
		Some(path_to_uri(&path))
	}

	/// The text a document has now: what the client has open, or the file.
	fn current_text(&self, rel: &str) -> Option<String> {
		if let Some(text) = self.buffers.get(rel) {
			return Some(text.clone());
		}
		let mirror = self.mirror.as_ref()?;
		fs::read(mirror.repo.join(rel))
			.ok()
			.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
	}

	fn open_in_project(&mut self, project: usize, rel: &str, out: &mut Out) {
		let (Some(text), Some(uri)) = (self.current_text(rel), self.mirror_uri(project, rel)) else {
			return;
		};
		self.projects[project].files.insert(rel.to_owned());
		self.versions.insert(uri.clone(), 1);
		out.to_server.push(
			json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
				"uri": uri, "languageId": "javascript", "version": 1, "text": Self::shown_text(rel, &text),
			}}}),
		);
	}

	fn change_in_project(&mut self, project: usize, rel: &str, out: &mut Out) {
		let (Some(text), Some(uri)) = (self.current_text(rel), self.mirror_uri(project, rel)) else {
			return;
		};
		let version = self.versions.entry(uri.clone()).or_insert(1);
		*version += 1;
		out.to_server.push(
			json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
				"textDocument": {"uri": uri, "version": *version},
				"contentChanges": [{"text": Self::shown_text(rel, &text)}],
			}}),
		);
	}

	fn new_project(&mut self, dir: PathBuf, entry: &str) -> usize {
		let _ = fs::create_dir_all(&dir);
		let _ = fs::write(dir.join("tsconfig.json"), TSCONFIG);
		if let Some(mirror) = &mut self.mirror {
			mirror.add_project(dir.clone());
		}
		self.projects.push(Project {
			dir,
			entry: entry.to_owned(),
			files: HashSet::new(),
			provisional: false,
		});
		self.projects.len() - 1
	}

	/// The project of a page, opened with all its files when it is not yet.
	fn page_project(&mut self, entry: &str, out: &mut Out) -> Option<usize> {
		if let Some(n) = self.projects.iter().position(|p| p.entry == entry) {
			return Some(n);
		}
		let page = self.pages.as_mut()?.page_of(entry)?;
		let provisional = self.note_provisional(out);
		let n = self.new_project(
			self.mirror_root.join(format!("p{}", self.projects.len())),
			entry,
		);
		self.projects[n].provisional = provisional;
		for rel in page.scripts.iter().chain(&page.templates) {
			self.open_in_project(n, rel, out);
		}
		Some(n)
	}

	/// The project a file is shown in; the file is opened there when it is not yet.
	fn project_for(&mut self, rel: &str, out: &mut Out) -> Option<usize> {
		let n = if self.pages.is_some() {
			let entry = match &self.context {
				Some(entry) => entry.clone(),
				None => self.pages.as_mut()?.page_for(rel)?.entry,
			};
			self.page_project(&entry, out)?
		} else {
			0
		};
		if !self.projects.get(n)?.files.contains(rel) {
			self.open_in_project(n, rel, out);
		}
		Some(n)
	}

	fn start(&mut self, message: &mut Value) {
		let params = &message["params"];
		let root = params["rootUri"].as_str().or_else(|| {
			params["workspaceFolders"]
				.get(0)
				.and_then(|f| f["uri"].as_str())
		});
		let Some(repo) = root.map(|u| PathBuf::from(uri_to_path(u))) else {
			return;
		};
		let _ = fs::create_dir_all(&self.mirror_root);
		let root_uri = path_to_uri(&self.mirror_root);
		let params = &mut message["params"];
		params["rootUri"] = json!(root_uri);
		params["rootPath"] = json!(self.mirror_root.to_string_lossy());
		params["workspaceFolders"] = json!([{"uri": root_uri, "name": "js-lsp-proxy"}]);
		// the server reports diagnostics when it is asked (LSP 3.17), but only for a client that says it can ask
		params["capabilities"]["textDocument"]["diagnostic"] = json!({"dynamicRegistration": false});
		if let Some(pages) = self.pages.as_mut() {
			pages.start(&repo);
		}
		self.mirror = Some(Mirror::new(repo, self.mirror_root.clone()));
		if self.pages.is_none() {
			self.new_project(self.mirror_root.clone(), "");
		}
	}

	fn preload(&mut self, out: &mut Out) {
		let Some(mirror) = self.mirror.as_ref() else {
			return;
		};
		let repo = mirror.repo.clone();
		let mut files = Vec::new();
		for entry in &self.preload {
			javascript_files(&repo.join(entry), &mut files);
		}
		for path in files {
			if let Ok(rel) = path.strip_prefix(&repo) {
				self.open_in_project(0, &rel.to_string_lossy(), out);
			}
		}
	}

	/// The project of every open document may change when the page does.
	fn refresh_active(&mut self, out: &mut Out) {
		let open: Vec<String> = self.buffers.keys().cloned().collect();
		for rel in open {
			if let Some(n) = self.project_for(&rel, out) {
				self.active.insert(rel, n);
			}
		}
	}

	fn execute_command(&mut self, message: &Value, out: &mut Out) {
		let id = message["id"].clone();
		let argument = message["params"]["arguments"]
			.get(0)
			.and_then(Value::as_str)
			.map(str::to_owned);
		let as_rel = |uri_or_path: &str| {
			self
				.rel_of(uri_or_path)
				.unwrap_or_else(|| uri_or_path.to_owned())
		};
		match message["params"]["command"].as_str().unwrap_or("") {
			SET_PAGE => {
				self.context = argument.filter(|a| !a.is_empty()).map(|a| as_rel(&a));
				let chosen = self.context.clone();
				self.refresh_active(out);
				out.to_client.push(reply(&id, &json!({"page": chosen})));
			}
			PAGES => {
				let rel = argument.map(|a| as_rel(&a)).unwrap_or_default();
				let entries = self
					.pages
					.as_mut()
					.map_or_else(Vec::new, |pages| pages.entries_of(&rel));
				let shown = self
					.active
					.get(&rel)
					.and_then(|&n| self.projects.get(n))
					.map(|p| p.entry.clone());
				out.to_client.push(reply(
					&id,
					&json!({"entries": entries, "shown": shown, "chosen": self.context}),
				));
			}
			other => out
				.to_client
				.push(json!({"jsonrpc": "2.0", "id": id, "error": {
					"code": -32601, "message": format!("js-lsp-proxy does not know the command {other}"),
				}})),
		}
	}

	/// The repository of the client (known after `initialize`).
	#[must_use]
	pub fn repo(&self) -> Option<&Path> {
		self.mirror.as_ref().map(|m| m.repo.as_path())
	}

	/// Whether the pages are being made from an include index that is still being built; asks to be told when it is ready.
	fn note_provisional(&mut self, out: &mut Out) -> bool {
		let progress = self.pages.as_mut().and_then(|pages| pages.provisional());
		if progress.is_some() {
			self.provisional = progress;
			out.wait_ready = true;
		}
		progress.is_some()
	}

	/// The hint that is added to the diagnostics of a document that is shown in a provisional project (the PHP proxy does the same
	/// for its answers that are made while the include index is built).
	fn provisional_hint(&self) -> Value {
		let read = self.provisional.map_or_else(String::new, |(done, total)| {
			format!(" ({done} of {total} files read)")
		});
		json!({
			"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
			"severity": 4,
			"source": "js-lsp-proxy",
			"message": format!("[provisional: the include index is still being built{read}, so the scripts of this page may be incomplete; this is made again when it is ready]"),
		})
	}

	/// The include index is ready: the pages that were made while it was built are made again with all their files, and the client
	/// is asked to ask for the diagnostics again (now without the hint).
	pub fn index_ready(&mut self) -> Out {
		let mut out = Out::default();
		self.provisional = None;
		let stale: Vec<usize> = (0..self.projects.len())
			.filter(|&n| self.projects[n].provisional)
			.collect();
		if stale.is_empty() {
			return out;
		}
		for n in stale {
			self.projects[n].provisional = false;
			let entry = self.projects[n].entry.clone();
			let page = self.pages.as_mut().and_then(|pages| pages.page_of(&entry));
			if let Some(page) = page {
				for rel in page.scripts.iter().chain(&page.templates) {
					if !self.projects[n].files.contains(rel) {
						self.open_in_project(n, rel, &mut out);
					}
				}
			}
			self.projects[n].provisional = self.note_provisional(&mut out);
		}
		// the page of a file may be another one now that the whole include graph is known
		self.refresh_active(&mut out);
		self.refreshes += 1;
		out.to_client.push(json!({
			"jsonrpc": "2.0",
			"id": format!("{OWN_ID}{}", self.refreshes),
			"method": "workspace/diagnostic/refresh",
		}));
		out
	}

	/// A message of the client; the result is what goes to the server (and what the proxy answers to the client itself).
	pub fn from_client(&mut self, mut message: Value) -> Out {
		let method = message["method"].as_str().unwrap_or("").to_owned();
		let mut out = Out::default();
		if method.is_empty()
			&& message["id"]
				.as_str()
				.is_some_and(|id| id.starts_with(OWN_ID))
		{
			return out; // the answer of the client to a request of the proxy
		}
		if method == "initialize" {
			self.initialize_id = message.get("id").cloned();
			self.start(&mut message);
			out.to_server.push(message);
			return out;
		}
		if self.mirror.is_none() {
			out.to_server.push(message);
			return out;
		}
		match method.as_str() {
			"initialized" => {
				out.to_server.push(message);
				self.preload(&mut out);
			}
			// the client's view of the workspace and of the settings does not apply to the mirror
			"workspace/didChangeWorkspaceFolders"
			| "workspace/didChangeConfiguration"
			| "textDocument/didSave" => {}
			"workspace/executeCommand" => self.execute_command(&message, &mut out),
			"textDocument/didOpen" => {
				let doc = &message["params"]["textDocument"];
				let uri = doc["uri"].as_str().unwrap_or("").to_owned();
				let text = doc["text"].as_str().unwrap_or("").to_owned();
				if let Some(rel) = self.rel_of(&uri) {
					self.buffers.insert(rel.clone(), text);
					if let Some(n) = self.project_for(&rel, &mut out) {
						self.active.insert(rel.clone(), n);
					}
					// the file may have been opened from the disk before the client had it
					self.send_changes(&rel, &mut out);
				} else {
					out.to_server.push(message);
				}
			}
			"textDocument/didChange" => {
				let uri = text_document_uri(&message["params"])
					.unwrap_or("")
					.to_owned();
				// the server is told the text is synchronized in full (see `from_server`): the last change is the whole text
				let text = message["params"]["contentChanges"]
					.as_array()
					.and_then(|changes| changes.last())
					.and_then(|change| change["text"].as_str())
					.map(str::to_owned);
				match (self.rel_of(&uri), text) {
					(Some(rel), Some(text)) => {
						self.buffers.insert(rel.clone(), text);
						self.send_changes(&rel, &mut out);
					}
					_ => out.to_server.push(message),
				}
			}
			"textDocument/didClose" => {
				let uri = text_document_uri(&message["params"])
					.unwrap_or("")
					.to_owned();
				if let Some(rel) = self.rel_of(&uri) {
					// the files of the pages go on as they are on disk
					self.buffers.remove(&rel);
					self.active.remove(&rel);
					self.send_changes(&rel, &mut out);
				} else {
					out.to_server.push(message);
				}
			}
			_ => {
				if let Some(uri) = text_document_uri(&message["params"]).map(str::to_owned)
					&& let Some(rel) = self.rel_of(&uri)
					&& let Some(n) = self.project_for(&rel, &mut out)
				{
					self.active.insert(rel.clone(), n);
					if method == "textDocument/diagnostic"
						&& let Some(id) = message.get("id")
					{
						self.pulls.insert(id.to_string(), n);
					}
					if let Some(mirror_uri) = self.mirror_uri(n, &rel) {
						message["params"]["textDocument"]["uri"] = json!(mirror_uri);
					}
				}
				out.to_server.push(message);
			}
		}
		out
	}

	/// Tell the server the current text of a file in every project that has it.
	fn send_changes(&mut self, rel: &str, out: &mut Out) {
		let projects: Vec<usize> = (0..self.projects.len())
			.filter(|&n| self.projects[n].files.contains(rel))
			.collect();
		for n in projects {
			self.change_in_project(n, rel, out);
		}
	}

	/// A message of the server; the result is what goes to the client (and the answers to the server's own requests).
	pub fn from_server(&mut self, mut message: Value) -> Out {
		let mut out = Out::default();
		let has_method = message.get("method").is_some();
		let has_id = message.get("id").is_some();
		if has_method && has_id {
			// a request of the server: the proxy answers it, the client does not know about the mirror
			let id = message["id"].clone();
			let answer = match message["method"].as_str().unwrap_or("") {
				"workspace/configuration" => {
					let count = message["params"]["items"].as_array().map_or(0, Vec::len);
					reply(&id, &json!(vec![Value::Null; count]))
				}
				"client/registerCapability"
				| "client/unregisterCapability"
				| "window/workDoneProgress/create" => reply(&id, &Value::Null),
				_ => {
					json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "not supported by js-lsp-proxy"}})
				}
			};
			out.to_server.push(answer);
			return out;
		}
		if has_method && message["method"] == "textDocument/publishDiagnostics" {
			// only for the documents of the client, and only from the project they are shown in
			let uri = message["params"]["uri"].as_str().unwrap_or("");
			let path = PathBuf::from(uri_to_path(uri));
			let known = self.mirror.as_ref().and_then(|m| {
				let (n, _) = m.project_of(&path)?;
				let rel = m
					.real_path(&path)?
					.strip_prefix(&m.repo)
					.ok()?
					.to_string_lossy()
					.into_owned();
				Some((n, rel))
			});
			match known {
				Some((n, rel)) if self.active.get(&rel) == Some(&n) => {
					if self.projects[n].provisional
						&& let Some(items) = message["params"]["diagnostics"].as_array_mut()
					{
						items.push(self.provisional_hint());
					}
				}
				_ => return out,
			}
		}
		if !has_method
			&& has_id
			&& let Some(n) = self.pulls.remove(&message["id"].to_string())
			&& self.projects.get(n).is_some_and(|p| p.provisional)
			&& let Some(items) = message["result"]["items"].as_array_mut()
		{
			items.push(self.provisional_hint());
		}
		if let Some(mirror) = &self.mirror {
			mirror.rewrite_to_real(&mut message);
		}
		if !has_method
			&& message.get("id") == self.initialize_id.as_ref()
			&& message.get("result").is_some()
		{
			let capabilities = &mut message["result"]["capabilities"];
			// the client sends the whole text with every change: the virtual document is made from the whole text
			capabilities["textDocumentSync"] = json!({"openClose": true, "change": 1});
			capabilities["executeCommandProvider"] = json!({"commands": [SET_PAGE, PAGES]});
		}
		out.to_client.push(message);
		out
	}
}

#[cfg(test)]
mod tests {
	use std::sync::{Arc, Mutex};

	use super::*;

	/// Pages made of a list: the page a file is in is the first page that lists it.
	struct FakePages {
		pages: Arc<Mutex<Vec<Page>>>,
		/// `(done, total)` while the include index is being built
		provisional: Arc<Mutex<Option<(u64, u64)>>>,
		asked: Arc<Mutex<Vec<String>>>,
	}

	impl Pages for FakePages {
		fn page_for(&mut self, rel: &str) -> Option<Page> {
			self.asked.lock().unwrap().push(rel.to_owned());
			self
				.pages
				.lock()
				.unwrap()
				.iter()
				.find(|p| p.entry == rel || p.scripts.iter().chain(&p.templates).any(|f| f == rel))
				.cloned()
		}
		fn page_of(&mut self, entry: &str) -> Option<Page> {
			self
				.pages
				.lock()
				.unwrap()
				.iter()
				.find(|p| p.entry == entry)
				.cloned()
		}
		fn entries_of(&mut self, rel: &str) -> Vec<String> {
			self
				.pages
				.lock()
				.unwrap()
				.iter()
				.filter(|p| p.scripts.iter().chain(&p.templates).any(|f| f == rel))
				.map(|p| p.entry.clone())
				.collect()
		}
		fn provisional(&mut self) -> Option<(u64, u64)> {
			*self.provisional.lock().unwrap()
		}
	}

	fn initialize(proxy: &mut Proxy) -> Out {
		proxy.from_client(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": "file:///repo", "capabilities": {}}}))
	}

	fn started() -> Proxy {
		let mut proxy = Proxy::new(PathBuf::from("/nonexistent-mirror"), Vec::new(), None);
		initialize(&mut proxy);
		proxy
	}

	fn page(entry: &str, scripts: &[&str], templates: &[&str]) -> Page {
		Page {
			entry: entry.to_owned(),
			scripts: scripts.iter().map(|s| (*s).to_owned()).collect(),
			templates: templates.iter().map(|s| (*s).to_owned()).collect(),
		}
	}

	/// What a test changes in the pages while the proxy runs.
	struct Control {
		pages: Arc<Mutex<Vec<Page>>>,
		provisional: Arc<Mutex<Option<(u64, u64)>>>,
	}

	/// A repository on disk with two pages that define the same global in different scripts.
	fn paged(name: &str) -> (Proxy, PathBuf) {
		let (proxy, repo, _) = paged_with_control(name);
		(proxy, repo)
	}

	fn paged_with_control(name: &str) -> (Proxy, PathBuf, Control) {
		let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("../../target/js-lsp-proxy-tests")
			.join(name);
		let _ = fs::remove_dir_all(&dir);
		let repo = dir.join("repo");
		fs::create_dir_all(repo.join("js")).unwrap();
		fs::create_dir_all(repo.join("tpl")).unwrap();
		fs::write(repo.join("js/a.js"), "function chart() {}\n").unwrap();
		fs::write(repo.join("js/b.js"), "function chart() {}\n").unwrap();
		fs::write(repo.join("tpl/a.tpl"), "<script>\nchart();\n</script>\n").unwrap();
		fs::write(repo.join("tpl/b.tpl"), "<a onclick=\"chart()\">x</a>\n").unwrap();
		let repo = repo.canonicalize().unwrap();
		let control = Control {
			pages: Arc::new(Mutex::new(vec![
				page("a.php", &["js/a.js"], &["tpl/a.tpl"]),
				page("b.php", &["js/b.js"], &["tpl/b.tpl"]),
			])),
			provisional: Arc::default(),
		};
		let pages = FakePages {
			pages: Arc::clone(&control.pages),
			provisional: Arc::clone(&control.provisional),
			asked: Arc::default(),
		};
		let mut proxy = Proxy::new(dir.join("mirror"), Vec::new(), Some(Box::new(pages)));
		proxy.from_client(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&repo), "capabilities": {}}}));
		(proxy, repo, control)
	}

	#[test]
	fn initialize_points_the_server_to_the_mirror() {
		let mut proxy = Proxy::new(PathBuf::from("/nonexistent-mirror"), Vec::new(), None);
		let out = initialize(&mut proxy);
		let params = &out.to_server[0]["params"];
		assert_eq!(params["rootUri"], "file:///nonexistent-mirror");
		assert_eq!(
			params["workspaceFolders"][0]["uri"],
			"file:///nonexistent-mirror"
		);
		assert_eq!(
			params["capabilities"]["textDocument"]["diagnostic"]["dynamicRegistration"],
			false
		);
	}

	#[test]
	fn a_template_is_opened_as_its_virtual_document() {
		let mut proxy = started();
		let text = "<p>x</p>\n<script>\nfoo(<?= $a ?>);\n</script>\n";
		let out = proxy.from_client(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": "file:///repo/tpl/a.tpl", "languageId": "php", "version": 3, "text": text}}}));
		let opened = out
			.to_server
			.iter()
			.find(|m| m["params"]["textDocument"]["uri"] == "file:///nonexistent-mirror/tpl/a.tpl.js")
			.expect("the template is opened in the mirror");
		let doc = &opened["params"]["textDocument"];
		assert_eq!(doc["languageId"], "javascript");
		assert!(doc["text"].as_str().unwrap().contains("foo(0"));
		assert!(!doc["text"].as_str().unwrap().contains("<p>"));
	}

	#[test]
	fn a_change_is_sent_as_the_whole_virtual_document() {
		let mut proxy = started();
		proxy.from_client(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": "file:///repo/js/a.js", "languageId": "javascript", "version": 1, "text": ""}}}));
		let out = proxy.from_client(
			json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
			"textDocument": {"uri": "file:///repo/js/a.js", "version": 2},
			"contentChanges": [{"text": "var a = 1;"}]}}),
		);
		assert_eq!(
			out.to_server[0]["params"]["textDocument"]["uri"],
			"file:///nonexistent-mirror/js/a.js"
		);
		assert_eq!(
			out.to_server[0]["params"]["contentChanges"][0]["text"],
			"var a = 1;"
		);
	}

	#[test]
	fn a_request_goes_to_the_mirror_and_the_answer_comes_back_with_repository_paths() {
		let mut proxy = started();
		let out = proxy.from_client(
			json!({"jsonrpc": "2.0", "id": 7, "method": "textDocument/definition", "params": {
			"textDocument": {"uri": "file:///repo/tpl/a.tpl"}, "position": {"line": 2, "character": 4}}}),
		);
		let request = out.to_server.last().unwrap();
		assert_eq!(
			request["params"]["textDocument"]["uri"],
			"file:///nonexistent-mirror/tpl/a.tpl.js"
		);
		assert_eq!(request["params"]["position"]["line"], 2); // the same position: nothing is mapped
		let back = proxy.from_server(json!({"jsonrpc": "2.0", "id": 7, "result": [{"uri": "file:///nonexistent-mirror/js/main.js", "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}}}]}));
		assert_eq!(
			back.to_client[0]["result"][0]["uri"],
			"file:///repo/js/main.js"
		);
	}

	#[test]
	fn the_proxy_answers_the_requests_of_the_server_itself() {
		let mut proxy = started();
		let out = proxy.from_server(json!({"jsonrpc": "2.0", "id": 5, "method": "workspace/configuration", "params": {"items": [{}, {}]}}));
		assert_eq!(out.to_client, Vec::<Value>::new());
		assert_eq!(out.to_server[0]["result"], json!([null, null]));
	}

	#[test]
	fn only_the_documents_of_the_client_get_diagnostics() {
		let mut proxy = started();
		proxy.from_client(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": "file:///repo/js/a.js", "languageId": "javascript", "version": 1, "text": ""}}}));
		let own = proxy.from_server(json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": "file:///nonexistent-mirror/js/a.js", "diagnostics": []}}));
		assert_eq!(own.to_client[0]["params"]["uri"], "file:///repo/js/a.js");
		let other = proxy.from_server(json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": "file:///nonexistent-mirror/js/b.js", "diagnostics": []}}));
		assert_eq!(other.to_client, Vec::<Value>::new());
	}

	#[test]
	fn the_client_is_told_about_the_text_sync_and_the_commands() {
		let mut proxy = started();
		let back = proxy.from_server(
			json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {"textDocumentSync": 2}}}),
		);
		let capabilities = &back.to_client[0]["result"]["capabilities"];
		assert_eq!(
			capabilities["textDocumentSync"],
			json!({"openClose": true, "change": 1})
		);
		assert_eq!(
			capabilities["executeCommandProvider"]["commands"],
			json!([SET_PAGE, PAGES])
		);
	}

	fn definition_request(id: i64, rel: &str, repo: &Path) -> Value {
		json!({"jsonrpc": "2.0", "id": id, "method": "textDocument/definition", "params": {
			"textDocument": {"uri": path_to_uri(&repo.join(rel))}, "position": {"line": 1, "character": 0}}})
	}

	#[test]
	fn a_file_is_shown_in_the_project_of_its_page_with_all_the_files_of_the_page() {
		let (mut proxy, repo) = paged("shown");
		let out = proxy.from_client(definition_request(2, "tpl/b.tpl", &repo));
		let opened: Vec<&str> = out
			.to_server
			.iter()
			.filter(|m| m["method"] == "textDocument/didOpen")
			.filter_map(|m| m["params"]["textDocument"]["uri"].as_str())
			.collect();
		assert!(opened.iter().all(|u| u.contains("/p0/")), "{opened:?}");
		assert!(
			opened.iter().any(|u| u.ends_with("/p0/js/b.js")),
			"{opened:?}"
		);
		assert!(
			opened.iter().any(|u| u.ends_with("/p0/tpl/b.tpl.js")),
			"{opened:?}"
		);
		assert!(!opened.iter().any(|u| u.ends_with("js/a.js")), "{opened:?}");
		let request = out.to_server.last().unwrap();
		assert!(
			request["params"]["textDocument"]["uri"]
				.as_str()
				.unwrap()
				.ends_with("/p0/tpl/b.tpl.js")
		);
	}

	#[test]
	fn the_same_file_of_another_page_is_a_project_of_its_own() {
		let (mut proxy, repo) = paged("own");
		proxy.from_client(definition_request(2, "tpl/b.tpl", &repo));
		let out = proxy.from_client(definition_request(3, "tpl/a.tpl", &repo));
		let request = out.to_server.last().unwrap();
		assert!(
			request["params"]["textDocument"]["uri"]
				.as_str()
				.unwrap()
				.ends_with("/p1/tpl/a.tpl.js")
		);
		// the answer is written back with the path of the repository, whichever project it comes from
		let back = proxy.from_server(json!({"jsonrpc": "2.0", "id": 3, "result": [{"uri": format!("{}/p1/js/a.js", path_to_uri(&proxy.mirror_root)), "range": {"start": {"line": 0, "character": 9}, "end": {"line": 0, "character": 14}}}]}));
		assert_eq!(
			back.to_client[0]["result"][0]["uri"],
			path_to_uri(&repo.join("js/a.js"))
		);
	}

	#[test]
	fn the_client_can_choose_the_page() {
		let (mut proxy, repo) = paged("choose");
		let out = proxy.from_client(json!({"jsonrpc": "2.0", "id": 9, "method": "workspace/executeCommand", "params": {"command": SET_PAGE, "arguments": ["b.php"]}}));
		assert_eq!(out.to_client[0]["result"]["page"], "b.php");
		// a file that the chosen page does not list is opened in it, so that it can be asked about from there
		let out = proxy.from_client(definition_request(10, "tpl/a.tpl", &repo));
		let request = out.to_server.last().unwrap();
		assert!(
			request["params"]["textDocument"]["uri"]
				.as_str()
				.unwrap()
				.ends_with("/p0/tpl/a.tpl.js")
		);
		let out = proxy.from_client(json!({"jsonrpc": "2.0", "id": 11, "method": "workspace/executeCommand", "params": {"command": PAGES, "arguments": [path_to_uri(&repo.join("js/a.js"))]}}));
		assert_eq!(out.to_client[0]["result"]["entries"], json!(["a.php"]));
		assert_eq!(out.to_client[0]["result"]["chosen"], "b.php");
	}

	#[test]
	fn a_change_reaches_every_project_that_has_the_file() {
		let (mut proxy, repo) = paged("change");
		proxy.from_client(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&repo.join("js/a.js")), "languageId": "javascript", "version": 1, "text": "function chart() {}\n"}}}));
		proxy.from_client(json!({"jsonrpc": "2.0", "id": 4, "method": "workspace/executeCommand", "params": {"command": SET_PAGE, "arguments": ["b.php"]}}));
		let out = proxy.from_client(json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&repo.join("js/a.js")), "version": 2}, "contentChanges": [{"text": "var changed;\n"}]}}));
		let changed: Vec<&str> = out
			.to_server
			.iter()
			.filter(|m| m["method"] == "textDocument/didChange")
			.filter_map(|m| m["params"]["textDocument"]["uri"].as_str())
			.collect();
		assert!(
			changed.iter().any(|u| u.ends_with("/p0/js/a.js"))
				|| changed.iter().any(|u| u.ends_with("/p1/js/a.js")),
			"{changed:?}"
		);
	}

	#[test]
	fn diagnostics_come_from_the_project_a_document_is_shown_in() {
		let (mut proxy, repo) = paged("diag");
		proxy.from_client(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&repo.join("js/a.js")), "languageId": "javascript", "version": 1, "text": ""}}}));
		let mirror = path_to_uri(&proxy.mirror_root);
		let shown = proxy.from_server(json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": format!("{mirror}/p0/js/a.js"), "diagnostics": []}}));
		assert_eq!(shown.to_client.len(), 1);
		assert_eq!(
			shown.to_client[0]["params"]["uri"],
			path_to_uri(&repo.join("js/a.js"))
		);
		let other = proxy.from_server(json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": format!("{mirror}/p1/js/a.js"), "diagnostics": []}}));
		assert_eq!(other.to_client, Vec::<Value>::new());
	}

	fn pull_request(id: i64, rel: &str, repo: &Path) -> Value {
		json!({"jsonrpc": "2.0", "id": id, "method": "textDocument/diagnostic", "params": {
			"textDocument": {"uri": path_to_uri(&repo.join(rel))}}})
	}

	fn pull_answer(id: i64) -> Value {
		json!({"jsonrpc": "2.0", "id": id, "result": {"kind": "full", "items": [{"message": "from the server"}]}})
	}

	#[test]
	fn the_diagnostics_of_a_document_say_when_its_page_is_provisional() {
		let (mut proxy, repo, control) = paged_with_control("provisional");
		*control.provisional.lock().unwrap() = Some((30, 100));
		let out = proxy.from_client(pull_request(5, "tpl/b.tpl", &repo));
		assert!(
			out.wait_ready,
			"the proxy asks to be told when the index is ready"
		);
		let back = proxy.from_server(pull_answer(5));
		let items = back.to_client[0]["result"]["items"].as_array().unwrap();
		assert_eq!(items.len(), 2);
		assert_eq!(items[0]["message"], "from the server");
		assert_eq!(items[1]["source"], "js-lsp-proxy");
		assert_eq!(items[1]["severity"], 4);
		assert!(
			items[1]["message"]
				.as_str()
				.unwrap()
				.contains("provisional")
		);
		assert!(items[1]["message"].as_str().unwrap().contains("30 of 100"));
	}

	#[test]
	fn pushed_diagnostics_get_the_hint_too() {
		let (mut proxy, repo, control) = paged_with_control("provisional-push");
		*control.provisional.lock().unwrap() = Some((1, 4));
		proxy.from_client(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&repo.join("js/b.js")), "languageId": "javascript", "version": 1, "text": ""}}}));
		let mirror = path_to_uri(&proxy.mirror_root);
		let back = proxy.from_server(json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": format!("{mirror}/p0/js/b.js"), "diagnostics": []}}));
		assert_eq!(
			back.to_client[0]["params"]["diagnostics"]
				.as_array()
				.unwrap()
				.len(),
			1
		);
	}

	#[test]
	fn nothing_is_provisional_when_the_index_is_ready() {
		let (mut proxy, repo) = paged("not-provisional");
		let out = proxy.from_client(pull_request(5, "tpl/b.tpl", &repo));
		assert!(!out.wait_ready);
		let back = proxy.from_server(pull_answer(5));
		assert_eq!(
			back.to_client[0]["result"]["items"]
				.as_array()
				.unwrap()
				.len(),
			1
		);
	}

	#[test]
	fn when_the_index_is_ready_the_page_is_made_again_and_the_client_asks_again() {
		let (mut proxy, repo, control) = paged_with_control("ready");
		// provisional: the page of b.php is only what was read so far
		*control.provisional.lock().unwrap() = Some((10, 100));
		control.pages.lock().unwrap()[1] = page("b.php", &[], &["tpl/b.tpl"]);
		proxy.from_client(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&repo.join("tpl/b.tpl")), "languageId": "php", "version": 1, "text": "<a onclick=\"chart()\">x</a>\n"}}}));
		// the index is ready, and the page has its script
		*control.provisional.lock().unwrap() = None;
		control.pages.lock().unwrap()[1] = page("b.php", &["js/b.js"], &["tpl/b.tpl"]);
		let out = proxy.index_ready();
		let opened: Vec<&str> = out
			.to_server
			.iter()
			.filter(|m| m["method"] == "textDocument/didOpen")
			.filter_map(|m| m["params"]["textDocument"]["uri"].as_str())
			.collect();
		assert!(
			opened.iter().any(|u| u.ends_with("/js/b.js")),
			"the script that was missing is opened: {opened:?}"
		);
		let refresh = &out.to_client[0];
		assert_eq!(refresh["method"], "workspace/diagnostic/refresh");
		assert!(refresh["id"].as_str().unwrap().starts_with("js-lsp-proxy-"));
		assert!(!out.wait_ready);
		// the hint is gone
		proxy.from_client(pull_request(6, "tpl/b.tpl", &repo));
		let back = proxy.from_server(pull_answer(6));
		assert_eq!(
			back.to_client[0]["result"]["items"]
				.as_array()
				.unwrap()
				.len(),
			1
		);
		// and the answer of the client to the refresh is not for the server
		let swallowed =
			proxy.from_client(json!({"jsonrpc": "2.0", "id": refresh["id"], "result": null}));
		assert_eq!(swallowed.to_server, Vec::<Value>::new());
	}

	#[test]
	fn an_index_that_is_still_being_built_is_waited_for_again() {
		let (mut proxy, repo, control) = paged_with_control("ready-twice");
		*control.provisional.lock().unwrap() = Some((10, 100));
		proxy.from_client(pull_request(5, "tpl/b.tpl", &repo));
		// not ready yet when it is asked again: the proxy asks to be told once more
		let out = proxy.index_ready();
		assert!(out.wait_ready);
	}
}
