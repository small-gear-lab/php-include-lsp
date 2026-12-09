//! Sort "undefined variable" diagnostics (Intelephense P1008) by the include flow, and add a hint listing the includers.

use std::{
	collections::HashMap,
	fs,
	os::unix::fs::MetadataExt,
	sync::{Arc, LazyLock, Mutex},
};

use include_index::{Flow, Index};
use include_resolver::{Label, relpath};
use php_scope::Parsed;
use regex::Regex;
use serde_json::{Value, json};

static VARIABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$([A-Za-z_]\w*)").unwrap());
type PlainCache = Mutex<HashMap<String, (i128, Arc<Parsed>)>>;
static PLAIN: LazyLock<PlainCache> = LazyLock::new(Mutex::default);

/// Whether `line` of `path` is at the file level (not inside a function); true when the file cannot be read.
/// Works without an index: it is how the diagnostics are sorted before the index is ready, and without a mapping file.
fn in_global_scope(path: &str, line: usize) -> bool {
	let Ok(meta) = fs::metadata(path) else {
		return true;
	};
	let mtime = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
	let cached = PLAIN
		.lock()
		.unwrap()
		.get(path)
		.filter(|(mt, _)| *mt == mtime)
		.map(|(_, p)| Arc::clone(p));
	let parsed = if let Some(parsed) = cached {
		parsed
	} else {
		let Ok(bytes) = fs::read(path) else {
			return true;
		};
		let parsed = Arc::new(php_scope::parse(String::from_utf8_lossy(&bytes).as_bytes()));
		PLAIN
			.lock()
			.unwrap()
			.insert(path.to_owned(), (mtime, Arc::clone(&parsed)));
		parsed
	};
	php_scope::scope_at(&parsed.scopes, line) == 0
}

/// The new diagnostics (LSP objects). `index` is the index of the file's repository and `ready` whether its edges are all in
/// (both absent without a mapping file). Until then the global-scope P1008 are dropped, like Intelephense's "local" setting.
pub fn refine(
	index: Option<&Index>,
	ready: bool,
	path: &str,
	diagnostics: &[Value],
	hint: bool,
) -> Vec<Value> {
	let root = index.map_or("", |ix| ix.root.as_str());
	let rel = |p: &str| relpath(p, root);
	let mut out: Vec<Value> = Vec::new();
	for d in diagnostics {
		let mut d = d.clone();
		if d.get("code").and_then(Value::as_str) == Some("P1008") {
			let message = d
				.get("message")
				.and_then(Value::as_str)
				.unwrap_or("")
				.to_owned();
			let line =
				usize::try_from(d["range"]["start"]["line"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
			match (index.filter(|_| ready), VARIABLE.captures(&message)) {
				(None, _) => {
					if in_global_scope(path, line) {
						continue;
					}
				}
				(Some(ix), Some(m)) => {
					let note = match ix.classify(path, line, &m[1]) {
						Flow::Drop => continue,
						Flow::Inherited(file, l) => {
							d["severity"] = json!(4);
							Some(format!(
								"  [defined via include flow: {}:{}]",
								rel(&file),
								l + 1
							))
						}
						Flow::Maybe(file, l) => {
							d["severity"] = json!(4);
							Some(format!(
								"  [possibly defined by a candidate includer (dynamic include or wrapper alternate): {}:{}]",
								rel(&file),
								l + 1
							))
						}
						Flow::Missing(n) => Some(format!("  [not defined in any of the {n} includers]")),
						_ => None,
					};
					if let Some(note) = note {
						d["message"] = json!(format!("{message}{note}"));
					}
				}
				(Some(_), None) => {}
			}
		}
		out.push(d);
	}
	if let (Some(ix), true, true) = (index, ready, hint) {
		let refs = ix.includers_of(path);
		if !refs.is_empty() {
			let fmt = |list: &[&include_index::Ref]| {
				let shown: Vec<String> = list
					.iter()
					.take(5)
					.map(|r| format!("{}:{}", rel(&r.src), r.inc.line + 1))
					.collect();
				let more = if list.len() > 5 {
					format!(" and {} more", list.len() - 5)
				} else {
					String::new()
				};
				format!("{}{more}", shown.join(", "))
			};
			let sure: Vec<&include_index::Ref> =
				refs.iter().filter(|r| r.label != Label::Fuzzy).collect();
			let maybe: Vec<&include_index::Ref> =
				refs.iter().filter(|r| r.label == Label::Fuzzy).collect();
			let mut parts: Vec<String> = Vec::new();
			if !sure.is_empty() {
				parts.push(format!(
					"Included by {} file(s): {}",
					sure.len(),
					fmt(&sure)
				));
			}
			if !maybe.is_empty() {
				parts.push(format!(
					"possibly by {} more through dynamic includes: {}",
					maybe.len(),
					fmt(&maybe)
				));
			}
			let zero = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}});
			out.push(json!({"range": zero, "severity": 4, "source": "include-index", "code": "include-index", "message": parts.join("; ")}));
		}
	}
	out
}
