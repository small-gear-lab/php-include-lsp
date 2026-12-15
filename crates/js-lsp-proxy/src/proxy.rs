//! The messages between the client and the language server, as pure functions.
//!
//! `from_client` and `from_server` take one message and return what is to be sent on, so the proxy can be tested without a language server.
//!
//! Only the standard protocol is used (see docs/js-lsp-proxy.md): the language server is a JavaScript server that is told
//! the documents of the repository as JavaScript files of a mirror workspace.

use std::{
	collections::HashSet,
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

/// What the proxy sends on after one message.
#[derive(Debug, Default)]
pub struct Out {
	pub to_server: Vec<Value>,
	pub to_client: Vec<Value>,
}

pub struct Proxy {
	mirror_root: PathBuf,
	/// directories (or files) of JavaScript that are shown to the server at the start, so that it knows the globals
	preload: Vec<PathBuf>,
	mirror: Option<Mirror>,
	initialize_id: Option<Value>,
	/// mirror URIs of the documents the client opened; diagnostics are reported for these only
	client_open: HashSet<String>,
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

impl Proxy {
	#[must_use]
	pub fn new(mirror_root: PathBuf, preload: Vec<PathBuf>) -> Self {
		Self {
			mirror_root,
			preload,
			mirror: None,
			initialize_id: None,
			client_open: HashSet::new(),
		}
	}

	/// What the server is shown for a document of the repository.
	fn shown_text(path: &Path, text: &str) -> String {
		if is_template(path) {
			virtual_text(text, &inline_scripts(text))
		} else {
			text.to_owned()
		}
	}

	fn did_open_message(mirror_uri: &str, version: &Value, text: &str) -> Value {
		json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
			"uri": mirror_uri, "languageId": "javascript", "version": version, "text": text,
		}}})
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
		let _ = fs::write(self.mirror_root.join("tsconfig.json"), TSCONFIG);
		let root_uri = path_to_uri(&self.mirror_root);
		let params = &mut message["params"];
		params["rootUri"] = json!(root_uri);
		params["rootPath"] = json!(self.mirror_root.to_string_lossy());
		params["workspaceFolders"] = json!([{"uri": root_uri, "name": "js-lsp-proxy"}]);
		// the server reports diagnostics when it is asked (LSP 3.17), but only for a client that says it can ask
		params["capabilities"]["textDocument"]["diagnostic"] = json!({"dynamicRegistration": false});
		self.mirror = Some(Mirror {
			repo,
			root: self.mirror_root.clone(),
		});
	}

	fn preload_messages(&self) -> Vec<Value> {
		let Some(mirror) = &self.mirror else {
			return Vec::new();
		};
		let mut files = Vec::new();
		for entry in &self.preload {
			let path = if entry.is_absolute() {
				entry.clone()
			} else {
				mirror.repo.join(entry)
			};
			javascript_files(&path, &mut files);
		}
		files
			.iter()
			.filter_map(|path| {
				let text = fs::read_to_string(path).ok()?;
				let uri = path_to_uri(&mirror.mirror_path(path)?);
				Some(Self::did_open_message(&uri, &json!(1), &text))
			})
			.collect()
	}

	/// A message of the client; the result is what goes to the server (and, rarely, back to the client).
	pub fn from_client(&mut self, mut message: Value) -> Out {
		let method = message["method"].as_str().unwrap_or("").to_owned();
		if method == "initialize" {
			self.initialize_id = message.get("id").cloned();
			self.start(&mut message);
			return Out {
				to_server: vec![message],
				..Out::default()
			};
		}
		let Some(mirror) = self.mirror.clone() else {
			return Out {
				to_server: vec![message],
				..Out::default()
			};
		};
		let mut out = Out::default();
		match method.as_str() {
			"initialized" => {
				out.to_server.push(message);
				out.to_server.extend(self.preload_messages());
			}
			// the client's view of the workspace and of the settings does not apply to the mirror
			"workspace/didChangeWorkspaceFolders"
			| "workspace/didChangeConfiguration"
			| "textDocument/didSave" => {}
			"textDocument/didOpen" => {
				let doc = &message["params"]["textDocument"];
				let uri = doc["uri"].as_str().unwrap_or("").to_owned();
				let text = doc["text"].as_str().unwrap_or("");
				let path = PathBuf::from(uri_to_path(&uri));
				let mirror_uri = mirror.to_mirror_uri(&uri);
				self.client_open.insert(mirror_uri.clone());
				out.to_server.push(Self::did_open_message(
					&mirror_uri,
					&doc["version"],
					&Self::shown_text(&path, text),
				));
			}
			"textDocument/didChange" => {
				// the server is told the text is synchronized in full (see `from_server`): the last change is the whole text
				let uri = text_document_uri(&message["params"])
					.unwrap_or("")
					.to_owned();
				let text = message["params"]["contentChanges"]
					.as_array()
					.and_then(|changes| changes.last())
					.and_then(|change| change["text"].as_str())
					.unwrap_or("")
					.to_owned();
				let path = PathBuf::from(uri_to_path(&uri));
				message["params"]["textDocument"]["uri"] = json!(mirror.to_mirror_uri(&uri));
				message["params"]["contentChanges"] = json!([{"text": Self::shown_text(&path, &text)}]);
				out.to_server.push(message);
			}
			"textDocument/didClose" => {
				let uri = text_document_uri(&message["params"])
					.unwrap_or("")
					.to_owned();
				let mirror_uri = mirror.to_mirror_uri(&uri);
				self.client_open.remove(&mirror_uri);
				message["params"]["textDocument"]["uri"] = json!(mirror_uri);
				out.to_server.push(message);
			}
			_ => {
				if let Some(uri) = text_document_uri(&message["params"]).map(str::to_owned) {
					message["params"]["textDocument"]["uri"] = json!(mirror.to_mirror_uri(&uri));
				}
				out.to_server.push(message);
			}
		}
		out
	}

	/// A message of the server; the result is what goes to the client (and the answers to the server's own requests).
	pub fn from_server(&mut self, mut message: Value) -> Out {
		let mut out = Out::default();
		let has_method = message.get("method").is_some();
		let has_id = message.get("id").is_some();
		if has_method && has_id {
			// a request of the server: the proxy answers it, the client does not know about the mirror
			let id = message["id"].clone();
			let reply = match message["method"].as_str().unwrap_or("") {
				"workspace/configuration" => {
					let count = message["params"]["items"].as_array().map_or(0, Vec::len);
					json!({"jsonrpc": "2.0", "id": id, "result": vec![Value::Null; count]})
				}
				"client/registerCapability"
				| "client/unregisterCapability"
				| "window/workDoneProgress/create" => {
					json!({"jsonrpc": "2.0", "id": id, "result": null})
				}
				_ => {
					json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "not supported by js-lsp-proxy"}})
				}
			};
			out.to_server.push(reply);
			return out;
		}
		if has_method && message["method"] == "textDocument/publishDiagnostics" {
			let uri = message["params"]["uri"].as_str().unwrap_or("");
			if !self.client_open.contains(uri) {
				return out; // the files that were only preloaded are not the client's business
			}
		}
		if let Some(mirror) = &self.mirror {
			mirror.rewrite_to_real(&mut message);
		}
		if !has_method
			&& message.get("id") == self.initialize_id.as_ref()
			&& message.get("result").is_some()
		{
			// the client sends the whole text with every change: the virtual document is made from the whole text
			message["result"]["capabilities"]["textDocumentSync"] =
				json!({"openClose": true, "change": 1});
		}
		out.to_client.push(message);
		out
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn started() -> Proxy {
		let mut proxy = Proxy::new(PathBuf::from("/mirror"), Vec::new());
		proxy.from_client(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": "file:///repo", "capabilities": {}}}));
		proxy
	}

	#[test]
	fn initialize_points_the_server_to_the_mirror() {
		let mut proxy = Proxy::new(PathBuf::from("/mirror"), Vec::new());
		let out = proxy.from_client(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": "file:///repo", "capabilities": {}}}));
		let params = &out.to_server[0]["params"];
		assert_eq!(params["rootUri"], "file:///mirror");
		assert_eq!(params["workspaceFolders"][0]["uri"], "file:///mirror");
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
		let doc = &out.to_server[0]["params"]["textDocument"];
		assert_eq!(doc["uri"], "file:///mirror/tpl/a.tpl.js");
		assert_eq!(doc["languageId"], "javascript");
		assert_eq!(doc["version"], 3);
		assert!(doc["text"].as_str().unwrap().contains("foo(0"));
		assert!(!doc["text"].as_str().unwrap().contains("<p>"));
	}

	#[test]
	fn a_change_is_sent_as_the_whole_virtual_document() {
		let mut proxy = started();
		let out = proxy.from_client(
			json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
			"textDocument": {"uri": "file:///repo/js/a.js", "version": 2},
			"contentChanges": [{"text": "var a = 1;"}]}}),
		);
		assert_eq!(
			out.to_server[0]["params"]["textDocument"]["uri"],
			"file:///mirror/js/a.js"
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
		assert_eq!(
			out.to_server[0]["params"]["textDocument"]["uri"],
			"file:///mirror/tpl/a.tpl.js"
		);
		assert_eq!(out.to_server[0]["params"]["position"]["line"], 2); // the same position: nothing is mapped
		let back = proxy.from_server(json!({"jsonrpc": "2.0", "id": 7, "result": [{"uri": "file:///mirror/js/main.js", "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}}}]}));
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
		let own = proxy.from_server(json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": "file:///mirror/js/a.js", "diagnostics": []}}));
		assert_eq!(own.to_client[0]["params"]["uri"], "file:///repo/js/a.js");
		let other = proxy.from_server(json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": "file:///mirror/js/b.js", "diagnostics": []}}));
		assert_eq!(other.to_client, Vec::<Value>::new());
	}

	#[test]
	fn the_server_is_told_the_text_is_synchronized_in_full() {
		let mut proxy = started();
		let back = proxy.from_server(
			json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {"textDocumentSync": 2}}}),
		);
		assert_eq!(
			back.to_client[0]["result"]["capabilities"]["textDocumentSync"],
			json!({"openClose": true, "change": 1})
		);
	}
}
