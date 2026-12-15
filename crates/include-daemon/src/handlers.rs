//! The methods of the daemon. A reply is `{id, ok: true, result, meta}` or `{id, ok: false, error: {code, message}}`;
//! `meta` says which index the result comes from (see `Repo::meta`): while it is being built, `meta.provisional` is true.

use std::{
	collections::HashMap,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use include_client::PROTOCOL;
use include_index::{Coverage, Flow, Node, Outcome, Reason, Route};
use include_resolver::{CONFIG_NAME, find_config};
use serde_json::{Value, json};

use crate::{refine, repo::Repo};

const MAX_CHILD_ROOTS: usize = 10;

pub struct Failure {
	pub code: &'static str,
	pub message: String,
}

fn fail<T>(code: &'static str, message: impl Into<String>) -> Result<T, Failure> {
	Err(Failure {
		code,
		message: message.into(),
	})
}

type Reply = Result<(Value, Option<Value>), Failure>;

pub struct Daemon {
	repos: Mutex<HashMap<String, Arc<Repo>>>,
	last_request: AtomicU64,
	pub stop: AtomicBool,
	binary: Value,
}

fn now_secs() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |d| d.as_secs())
}

impl Daemon {
	pub fn new() -> Self {
		let exe = std::env::current_exe().ok();
		let mtime = exe
			.as_ref()
			.and_then(|p| std::fs::metadata(p).ok())
			.and_then(|m| m.modified().ok())
			.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
			.map_or(0, |d| d.as_nanos());
		let binary =
			json!({"path": exe.map(|p| p.to_string_lossy().into_owned()), "mtime_ns": mtime.to_string()});
		Self {
			repos: Mutex::default(),
			last_request: AtomicU64::new(now_secs()),
			stop: AtomicBool::new(false),
			binary,
		}
	}

	pub fn idle_for(&self) -> Duration {
		Duration::from_secs(now_secs().saturating_sub(self.last_request.load(Ordering::Relaxed)))
	}

	pub fn repos(&self) -> Vec<Arc<Repo>> {
		self.repos.lock().unwrap().values().cloned().collect()
	}

	fn ensure(&self, root: &str) -> Arc<Repo> {
		let mut repos = self.repos.lock().unwrap();
		Arc::clone(
			repos
				.entry(root.to_owned())
				.or_insert_with(|| Repo::open(root)),
		)
	}

	/// The repository of the file `path` (the directory that holds the mapping file at or above it).
	fn repo_for(&self, path: &str) -> Option<Arc<Repo>> {
		find_config(path).map(|(root, _)| self.ensure(&root))
	}

	/// The mapping-file repository at or above `folder`; else the ones directly below it.
	fn roots_for(folder: &str) -> Vec<String> {
		if let Some((root, _)) = find_config(&format!("{folder}/x")) {
			return vec![root];
		}
		let Ok(entries) = std::fs::read_dir(folder) else {
			return Vec::new();
		};
		let mut names: Vec<String> = entries
			.flatten()
			.filter(|e| e.path().join(CONFIG_NAME).is_file())
			.map(|e| e.path().to_string_lossy().into_owned())
			.collect();
		names.sort();
		names.truncate(MAX_CHILD_ROOTS);
		names
	}

	/// Answer one request line (a JSON object); returns the reply line.
	pub fn respond(&self, line: &str) -> String {
		self.last_request.store(now_secs(), Ordering::Relaxed);
		let request: Value = match serde_json::from_str(line) {
			Ok(v) => v,
			Err(e) => return json!({"id": null, "ok": false, "error": {"code": "bad_request", "message": e.to_string()}}).to_string(),
		};
		let id = request.get("id").cloned().unwrap_or(Value::Null);
		let method = request.get("method").and_then(Value::as_str).unwrap_or("");
		let empty = json!({});
		let params = request.get("params").unwrap_or(&empty);
		match self.handle(method, params) {
			Ok((result, meta)) => json!({"id": id, "ok": true, "result": result, "meta": meta}),
			Err(f) => {
				eprintln!("daemon: request {method} failed: {}: {}", f.code, f.message);
				json!({"id": id, "ok": false, "error": {"code": f.code, "message": f.message}})
			}
		}
		.to_string()
	}

	fn handle(&self, method: &str, p: &Value) -> Reply {
		let text = |key: &str| p.get(key).and_then(Value::as_str);
		match method {
			"ping" => {
				let repos: Vec<Value> = self
					.repos()
					.iter()
					.map(|r| json!({"root": r.root, "state": r.meta()["state"], "warm": r.is_warm(), "files": r.file_count(), "progress": r.progress()}))
					.collect();
				return Ok((
					json!({"pid": std::process::id(), "protocol": PROTOCOL, "binary": self.binary, "repos": repos}),
					None,
				));
			}
			"shutdown" => {
				self.stop.store(true, Ordering::SeqCst);
				return Ok((json!({}), None));
			}
			"open" => {
				let folder = text("folder").ok_or_else(|| Failure {
					code: "bad_request",
					message: "folder is required".into(),
				})?;
				let roots: Vec<String> = Self::roots_for(folder)
					.iter()
					.map(|r| self.ensure(r).root.clone())
					.collect();
				return Ok((json!({"roots": roots}), None));
			}
			_ => {}
		}
		// the methods about a file (or a repository root)
		let path = match (text("path"), text("root")) {
			(Some(path), _) => path.to_owned(),
			(None, Some(root)) => format!("{root}/x"),
			(None, None) => return fail("bad_request", "path is required"),
		};
		let repo = self.repo_for(&path);
		if method == "refine" {
			return Ok(Self::refine_reply(p, repo.as_deref(), &path));
		}
		let Some(repo) = repo else {
			return fail(
				"no_mapping_file",
				format!("no {CONFIG_NAME} at or above {path}"),
			);
		};
		if method == "wait" {
			let ready = repo.wait_ready(Duration::from_secs_f64(
				p.get("timeout").and_then(Value::as_f64).unwrap_or(60.0),
			));
			return Ok((json!({"ready": ready}), Some(repo.meta())));
		}
		if method == "track" {
			if repo.is_ready() {
				let mut index = repo.index.write().unwrap();
				index.update(&path);
				if repo.is_warm() {
					index.get_parse(&path);
				}
			}
			return Ok((json!({}), Some(repo.meta())));
		}
		Self::lookup(method, p, &repo, &path)
	}

	/// The answer to `refine`: it works before the index is ready, and without a mapping file.
	fn refine_reply(p: &Value, repo: Option<&Repo>, path: &str) -> (Value, Option<Value>) {
		let diagnostics: Vec<Value> = p
			.get("diagnostics")
			.and_then(Value::as_array)
			.cloned()
			.unwrap_or_default();
		let hint = p.get("hint").and_then(Value::as_bool).unwrap_or(true);
		repo.map_or_else(
			|| {
				(
					json!({"diagnostics": refine::refine(None, false, path, &diagnostics, hint)}),
					Some(json!({"root": null, "state": "no_mapping_file", "provisional": false})),
				)
			},
			|repo| {
				let index = repo.index.read().unwrap();
				(
					json!({"diagnostics": refine::refine(Some(&index), repo.is_ready(), path, &diagnostics, hint)}),
					Some(repo.meta()),
				)
			},
		)
	}

	/// The lookups in the index of a repository: the includers of a file, what an include points to, where a variable
	/// comes from, the include tree.
	fn lookup(method: &str, p: &Value, repo: &Repo, path: &str) -> Reply {
		let text = |key: &str| p.get(key).and_then(Value::as_str);
		let number = |key: &str| p.get(key).and_then(Value::as_u64);
		repo.ensure_scanned(path); // while the index is being built: this file's own edges are there at once
		if method == "who_loads_js"
			|| method == "find_js_tags"
			|| method == "js_tags"
			|| method == "page_scripts"
			|| (method == "js_entries"
				&& std::path::Path::new(&path)
					.extension()
					.is_some_and(|e| e.eq_ignore_ascii_case("js")))
		{
			repo.warm_js(); // every file is needed (not under the lock of the index: the warm-up takes it too)
		}
		let rel = path
			.strip_prefix(&format!("{}/", repo.root))
			.unwrap_or(path)
			.to_owned();
		let index = repo.index.read().unwrap();
		let result = match method {
			"includers" => {
				json!({"includers": index.includers_of(path).iter().map(|r| json!({"src": r.src, "line": r.inc.line, "col": r.inc.col, "end": r.inc.end, "label": r.label.as_str(), "scope": r.inc.scope})).collect::<Vec<_>>()})
			}
			"classify" | "variable_origin" => {
				let line = to_usize(number("line").ok_or_else(|| Failure {
					code: "bad_request",
					message: "line is required".into(),
				})?);
				let name = text("name").ok_or_else(|| Failure {
					code: "bad_request",
					message: "name is required".into(),
				})?;
				let flow = if method == "classify" {
					index.classify(path, line, name)
				} else {
					index.origin(path, line, name)
				};
				let (kind, info) = flow_json(&flow);
				json!({"kind": kind, "info": info})
			}
			"variable_coverage" => {
				let line = to_usize(number("line").ok_or_else(|| Failure {
					code: "bad_request",
					message: "line is required".into(),
				})?);
				let name = text("name").ok_or_else(|| Failure {
					code: "bad_request",
					message: "name is required".into(),
				})?;
				coverage_json(&index.coverage(path, line, name, true))
			}
			"resolve_include" => {
				let line = to_usize(number("line").ok_or_else(|| Failure {
					code: "bad_request",
					message: "line is required".into(),
				})?);
				json!({"includes": index.resolve(path, line).iter().map(|r| json!({"col": r.col, "scope": r.scope, "known": r.known, "vague": r.vague, "targets": r.targets.iter().map(|(f, l)| json!({"file": f, "label": l.as_str()})).collect::<Vec<_>>()})).collect::<Vec<_>>()})
			}
			"include_tree" => {
				let depth = to_usize(number("depth").unwrap_or(2));
				let (down, up) = index.tree(path, depth, 30, 300);
				json!({"tree": {"includes": node_json(&down), "included_by": node_json(&up)}})
			}
			"js_tags" => js_tags::file_tags(&repo.js, &index, &rel),
			"who_loads_js" => {
				let files = Repo::js_files(&index, &repo.root);
				js_tags::who_loads(&repo.js, &index, &files, &rel)
			}
			"page_scripts" => js_tags::page_scripts(&repo.js, &index, &rel),
			"find_js_tags" => js_tags::find_tags(
				&repo.js,
				&index,
				&js_tags::Find {
					query: text("query").unwrap_or("").to_owned(),
					scope: text("scope").map(str::to_owned),
					class: text("class").map(str::to_owned),
					limit: number("limit").map_or(100, |n| usize::try_from(n).unwrap_or(100)),
				},
			),
			"pages_of" => js_tags::pages_of(
				&index,
				&rel,
				&js_tags::PagesOf {
					contains: text("contains").map(str::to_owned),
					prefix: text("prefix").map(str::to_owned),
					cursor: text("cursor").map(str::to_owned),
					limit: number("limit").map_or(200, |n| usize::try_from(n).unwrap_or(200)),
					fuzzy: p.get("fuzzy").and_then(Value::as_bool).unwrap_or(false),
				},
			),
			"js_entries" => {
				let files = Repo::js_files(&index, &repo.root);
				json!({"entries": js_tags::entries_of(&repo.js, &index, &files, &rel)})
			}
			other => return fail("unknown_method", format!("unknown method {other}")),
		};
		let meta = repo.meta();
		drop(index);
		Ok((result, Some(meta)))
	}
}

/// A number of a request as an index (the largest index when it does not fit: only on a 32-bit target).
fn to_usize(n: u64) -> usize {
	usize::try_from(n).unwrap_or(usize::MAX)
}

fn flow_json(flow: &Flow) -> (&'static str, Value) {
	let at = |file: &String, line: &usize| json!({"file": file, "line": line});
	match flow {
		Flow::Own(f, l) => ("own", at(f, l)),
		Flow::Inherited(f, l) => ("inherited", at(f, l)),
		Flow::Maybe(f, l) => ("maybe", at(f, l)),
		Flow::Missing(n) => ("missing", json!(n)),
		Flow::Drop => ("drop", Value::Null),
		Flow::Unknown => ("unknown", Value::Null),
		Flow::Keep => ("keep", Value::Null),
		Flow::Undefined => ("undefined", Value::Null),
	}
}

fn route_json(route: &Route) -> Value {
	let hops: Vec<Value> = route
		.hops
		.iter()
		.map(|h| json!({"file": h.file, "line": h.line, "col": h.col, "scope": h.scope, "label": h.label.as_str()}))
		.collect();
	let (kind, detail) = match &route.outcome {
		Outcome::Defined { file, line } => ("defined", json!({"file": file, "line": line})),
		Outcome::Undefined => ("undefined", Value::Null),
		Outcome::Unknown(reason) => (
			"unknown",
			match reason {
				Reason::UnresolvedInclude { file, line } => {
					json!({"reason": reason.as_str(), "file": file, "line": line})
				}
				Reason::TooManyIncluders(n) => json!({"reason": reason.as_str(), "includers": n}),
				Reason::Cycle | Reason::Depth | Reason::Budget => json!({"reason": reason.as_str()}),
			},
		),
	};
	json!({"hops": hops, "label": route.label.as_str(), "outcome": kind, "detail": detail})
}

/// The result of `variable_coverage`: the state, the counts (always complete) and the first routes of each kind.
fn coverage_json(c: &Coverage) -> Value {
	let routes = |list: &[Route]| list.iter().map(route_json).collect::<Vec<_>>();
	json!({
		"state": c.state.as_str(),
		"complete": c.complete,
		"truncated": c.truncated,
		"contexts": {"total": c.total(), "defined": c.defined, "defined_possible": c.defined_possible, "undefined": c.undefined, "undefined_confirmed": c.undefined_confirmed, "unknown": c.unknown},
		"defined": routes(&c.defined_routes),
		"undefined": routes(&c.undefined_routes),
		"unknown": routes(&c.unknown_routes),
	})
}

fn node_json(node: &Node) -> Value {
	json!({"file": node.file, "label": node.label.map(include_resolver::Label::as_str), "line": node.line, "more": node.more, "children": node.children.iter().map(node_json).collect::<Vec<_>>()})
}
