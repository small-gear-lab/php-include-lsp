//! Sort "undefined variable" diagnostics (Intelephense P1008) by the include flow, and add a hint listing the includers.

use std::{
	collections::HashMap,
	fmt::Write as _,
	fs,
	os::unix::fs::MetadataExt,
	sync::{Arc, LazyLock, Mutex},
};

use include_index::{Coverage, Flow, Index, Outcome, Route, State};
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

/// `file:line` of the include statement where a route ends, with the statements it came through (1-based lines).
fn route_text(route: &Route, rel: &dyn Fn(&str) -> String) -> String {
	let at = |hop: &include_index::Hop| format!("{}:{}", rel(&hop.file), hop.line + 1);
	let Some(last) = route.hops.last() else {
		return "(the file itself)".to_owned();
	};
	let mut text = at(last);
	if last.scope != 0 {
		text.push_str(" (inside a function)");
	}
	if route.hops.len() > 1 {
		let via: Vec<String> = route.hops[..route.hops.len() - 1].iter().map(at).collect();
		let _ = write!(text, " via {}", via.join(", "));
	}
	if route.label != Label::Exact {
		let _ = write!(text, " [{}]", route.label.as_str());
	}
	text
}

/// What the include contexts add to the note of a demoted P1008: a list of the includers that may leave the variable
/// undefined (shown only for routes of exact edges when some other context defines it), and what could not be analysed.
/// Empty when every context defines it.
fn coverage_note(c: &Coverage, name: &str, rel: &dyn Fn(&str) -> String) -> String {
	const SHOWN: usize = 5;
	let list = |routes: &[&Route], count: usize| {
		let mut lines: Vec<String> = routes
			.iter()
			.take(SHOWN)
			.map(|r| format!("\n    {}", route_text(r, rel)))
			.collect();
		if count > lines.len() {
			lines.push(format!("\n    ... and {} more", count - lines.len()));
		}
		lines.concat()
	};
	let mut note = String::new();
	if c.has_confirmed_gap() {
		let confirmed: Vec<&Route> = c
			.undefined_routes
			.iter()
			.filter(|r| r.label == Label::Exact)
			.collect();
		let _ = write!(
			note,
			"\n  ${name} is defined in {} of {} include contexts.\n  Possibly undefined when included from:{}",
			c.defined,
			c.total(),
			list(&confirmed, c.undefined_confirmed)
		);
	}
	let possible = c.undefined - c.undefined_confirmed;
	if possible > 0 && c.defined > 0 {
		let weak: Vec<&Route> = c
			.undefined_routes
			.iter()
			.filter(|r| r.label != Label::Exact)
			.collect();
		let _ = write!(
			note,
			"\n  [possibly undefined through a candidate or dynamic include from:{}]",
			list(&weak, possible)
		);
	}
	if !c.complete && !matches!(c.state, State::NotApplicable) {
		let why: Vec<&str> = c
			.unknown_routes
			.iter()
			.filter_map(|r| match &r.outcome {
				Outcome::Unknown(reason) => Some(reason.as_str()),
				_ => None,
			})
			.collect();
		let mut kinds: Vec<&str> = Vec::new();
		for k in why {
			if !kinds.contains(&k) {
				kinds.push(k);
			}
		}
		let _ = write!(
			note,
			"\n  [{} of {} include contexts could not be analysed: {}]",
			c.unknown,
			c.total(),
			kinds.join(", ")
		);
	}
	note
}

/// What the include flow says about "undefined variable `name`" at `line`: the text to add to the message (empty for none),
/// and the severity of `d` when it changes. `None`: the diagnostic is dropped.
///
/// A flow that finds a definition demotes the diagnostic to a hint, which is the end of it for `classify` (one path is
/// enough). The include contexts are then looked at one by one (`Index::coverage`): when some of them define the variable
/// and others, reached through exact edges only, leave it undefined, the diagnostic becomes a warning that names them.
fn flow_note(
	ix: &Index,
	path: &str,
	line: usize,
	name: &str,
	d: &mut Value,
	rel: &dyn Fn(&str) -> String,
) -> Option<String> {
	let mut note = match ix.classify(path, line, name) {
		Flow::Drop => return None,
		Flow::Inherited(file, l) => {
			d["severity"] = json!(4);
			format!("  [defined via include flow: {}:{}]", rel(&file), l + 1)
		}
		Flow::Maybe(file, l) => {
			d["severity"] = json!(4);
			format!(
				"  [possibly defined by a candidate includer (dynamic include or wrapper alternate): {}:{}]",
				rel(&file),
				l + 1
			)
		}
		Flow::Missing(n) => return Some(format!("  [not defined in any of the {n} includers]")),
		_ => return Some(String::new()),
	};
	let coverage = ix.coverage(path, line, name, false);
	if coverage.has_confirmed_gap() {
		d["severity"] = json!(2);
	}
	note.push_str(&coverage_note(&coverage, name, rel));
	Some(note)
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
					let Some(note) = flow_note(ix, path, line, &m[1], &mut d, &rel) else {
						continue;
					};
					if !note.is_empty() {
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
