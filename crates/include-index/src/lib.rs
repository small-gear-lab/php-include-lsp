//! A reverse include index and variable scope inheritance across include boundaries.
//!
//! A port of `bin/index.py`; see that file for the model. One `Index` per repository (the directory that holds
//! `.intelephense-inject.json`).
//!
//! * `out`: file -> its include edges (read with regexes; fast)
//! * `inc`: exact target file -> the set of files that include it
//! * `fz`:  including file -> its fuzzy edges (includes with variables, kept as glob patterns and matched lazily)
//!
//! `coverage` (see `coverage.rs`) asks the same question as `classify` / `origin` for every include context instead of the first
//! one that has an answer.
//!
//! Variable definitions and scopes are read with `php-scope` only for the files that need them (cached by mtime).
//! Lines and columns are 0-based; paths are absolute strings, as in the Python code.

use std::{
	collections::{BTreeSet, HashMap, HashSet},
	fs,
	os::unix::fs::MetadataExt,
	process::Command,
	sync::{
		Arc, LazyLock, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	thread,
};

use include_resolver::{
	Label, Mapping, constants_for, find_config, glob_files, scan_line, wrappers_of,
};
use indexmap::IndexMap;
use php_scope::Parsed;
use regex::Regex;
use serde_json::Value;

mod coverage;

pub use coverage::{
	Coverage, Hop, Limits, MAX_DEPTH, MAX_NODES, MAX_ROUTES, Outcome, Reason, Route, State,
};

pub const PATTERNS: [&str; 4] = ["*.php", "*.tpl", "*.inc", "*.phtml"];
/// When one include has more candidates than this, only the first ones are examined.
pub const MAX_TARGETS: usize = 5;
/// A pattern that matches more files than this is too vague to follow.
pub const MAX_MATCHES: usize = 30;
/// A file with more includers than this (a shared part) has an "unknown" inheritance flow.
pub const MAX_INCLUDERS: usize = 300;

static QUICK: LazyLock<Regex> =
	LazyLock::new(|| Regex::new(r"\b(?:include|require)(?:_once)?\b").unwrap());

const fn strength(label: Label) -> u8 {
	match label {
		Label::Exact => 2,
		Label::Candidate => 1,
		Label::Fuzzy => 0,
	}
}

/// An include statement as found by the regex scan (in any place of the file, comments included).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
	pub line: usize,
	pub col: usize,
	pub end: usize,
	pub exact: Vec<(String, Label)>,
	pub patterns: Vec<(String, Label)>,
}

/// What `scan_file` read from one file.
pub struct Scan {
	mtime: Option<i128>,
	edges: Option<Vec<Edge>>,
}

/// An include statement in PHP code (confirmed by the syntax tree), with its variable scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inc {
	pub line: usize,
	pub col: usize,
	pub end: usize,
	pub scope: u32,
	pub exact: Vec<(String, Label)>,
	pub patterns: Vec<(String, Label)>,
}

impl Inc {
	/// False when nothing is known about the target (unmapped constant, only variables, a file that does not exist).
	#[must_use]
	pub const fn known(&self) -> bool {
		!self.exact.is_empty() || !self.patterns.is_empty()
	}
}

/// An includer of a file: the including file, its include statement, and the edge label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
	pub src: String,
	pub inc: Inc,
	pub label: Label,
}

struct Fuzzy {
	glob: Glob,
	label: Label,
	line: usize,
	col: usize,
}

/// A glob pattern in which `*` stands for any run of bytes without a slash (`*` does not cross a slash), matched against
/// the whole path. It is the fixed pieces between the stars, compared one after another: the first against the beginning,
/// the last against the end, and the ones in between from the left, each after a gap without a slash. Taking the leftmost
/// place for a piece is always right: a later place only makes the gap longer, and the text between the two places has no
/// slash (the later place needed that too).
struct Glob {
	parts: Vec<Vec<u8>>,
}

impl Glob {
	fn new(pattern: &str) -> Self {
		Self {
			parts: pattern
				.split('*')
				.map(|part| part.as_bytes().to_vec())
				.collect(),
		}
	}

	fn is_match(&self, path: &[u8]) -> bool {
		let (first, last) = (&self.parts[0], &self.parts[self.parts.len() - 1]);
		if self.parts.len() == 1 {
			return path == first.as_slice();
		}
		if path.len() < first.len() + last.len() || !path.starts_with(first) || !path.ends_with(last) {
			return false;
		}
		let mut rest = &path[first.len()..path.len() - last.len()];
		for piece in &self.parts[1..self.parts.len() - 1] {
			let Some(at) = find(rest, piece) else {
				return false;
			};
			if rest[..at].contains(&b'/') {
				return false;
			}
			rest = &rest[at + piece.len()..];
		}
		!rest.contains(&b'/')
	}
}

/// The first place of `needle` in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
	if needle.is_empty() {
		return Some(0);
	}
	let first = needle[0];
	let last_start = haystack.len().checked_sub(needle.len())?;
	(0..=last_start).find(|&i| haystack[i] == first && haystack[i..].starts_with(needle))
}

static HALT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)__halt_compiler\s*\(").unwrap());

/// The part of a file that PHP reads: it stops at `__halt_compiler()`, and what follows is data (a phar archive is a few
/// megabytes of it, and reading it as code takes tens of seconds).
fn before_halt(text: &str) -> &str {
	HALT.find(text).map_or(text, |m| &text[..m.start()])
}

fn mtime_ns(path: &str) -> Option<i128> {
	let meta = fs::metadata(path).ok()?;
	Some(i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()))
}

fn read_lossy(path: &str) -> Option<String> {
	fs::read(path)
		.ok()
		.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Default)]
struct Caches {
	parsed: HashMap<String, (i128, Arc<Parsed>)>,
	incs: HashMap<String, (i128, Arc<Vec<Inc>>)>,
	globs: HashMap<String, Vec<String>>,
	/// Answers of the include contexts (`coverage`) that stay the same until the index changes; all of them are dropped by
	/// `apply`, like `globs`.
	flows: Flows,
}

/// How many entries a cache of `Flows` may hold before it is emptied (a sweep over a whole repository must not grow it forever).
const MAX_FLOW_ENTRIES: usize = 100_000;

#[derive(Default)]
struct Flows {
	/// (file, variable) -> where including the file defines the variable (as `included_defines` with nothing seen yet)
	defines: HashMap<(String, String), Found>,
	/// file -> the include statements that reach it
	includers: HashMap<String, Arc<Vec<Ref>>>,
	/// (file, scope, line) -> the line of the first include before the point whose target is unknown
	uncertain: HashMap<(String, u32, usize), Option<usize>>,
}

#[derive(Hash, PartialEq, Eq, Clone)]
enum Seen {
	Included(String),
	Target(String),
	Use(String, usize),
}

pub struct Index {
	pub root: String,
	cfg: Value,
	wrappers: Vec<include_resolver::Wrapper>,
	out: IndexMap<String, Vec<Edge>>,
	inc: HashMap<String, BTreeSet<String>>,
	fz: IndexMap<String, Vec<Fuzzy>>,
	mtimes: HashMap<String, i128>,
	caches: Mutex<Caches>,
	/// One lock per file being parsed: threads that want the same file wait for the first one instead of parsing it again.
	parsing: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// What `classify` / `origin` report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flow {
	/// defined earlier in the file itself (origin only)
	Own(String, usize),
	/// defined in another file, reached through exact edges only
	Inherited(String, usize),
	/// defined in another file, but only through a candidate or fuzzy edge
	Maybe(String, usize),
	/// the includers are known, but none of them defines it
	Missing(usize),
	/// the flow is unknown; stay silent (classify) / cannot be followed (origin: `Unknown`)
	Drop,
	Unknown,
	/// inside a function: Intelephense's verdict stays (classify: `Keep`; origin: `Undefined`)
	Keep,
	Undefined,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
	pub col: usize,
	pub scope: u32,
	pub known: bool,
	pub vague: bool,
	pub targets: Vec<(String, Label)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
	pub file: String,
	pub label: Option<Label>,
	pub line: Option<usize>,
	pub children: Vec<Self>,
	pub more: usize,
}

type Found = Option<(String, usize, u8)>;

impl Index {
	#[must_use]
	pub fn new(root: &str) -> Self {
		let cfg = find_config(&format!("{root}/x"))
			.map_or_else(|| Value::Object(serde_json::Map::new()), |(_, cfg)| cfg);
		let wrappers = wrappers_of(&cfg);
		Self {
			root: root.to_owned(),
			cfg,
			wrappers,
			out: IndexMap::new(),
			inc: HashMap::new(),
			fz: IndexMap::new(),
			mtimes: HashMap::new(),
			caches: Mutex::default(),
			parsing: Mutex::default(),
		}
	}

	// ---- build and update ----

	pub fn list_files(&self) -> Vec<String> {
		let mut command = Command::new("git");
		command
			.args([
				"-C",
				&self.root,
				"ls-files",
				"-z",
				"--cached",
				"--others",
				"--exclude-standard",
				"--",
			])
			.args(PATTERNS);
		if let Ok(output) = command.output()
			&& output.status.success()
		{
			return String::from_utf8_lossy(&output.stdout)
				.split('\0')
				.filter(|f| !f.is_empty())
				.map(|f| format!("{}/{f}", self.root))
				.collect();
		}
		let mut out = Vec::new();
		let mut stack = vec![self.root.clone()];
		while let Some(dir) = stack.pop() {
			if dir.contains("/.git") {
				continue;
			}
			let Ok(entries) = fs::read_dir(&dir) else {
				continue;
			};
			for entry in entries.flatten() {
				let path = entry.path().to_string_lossy().into_owned();
				if entry.file_type().is_ok_and(|t| t.is_dir()) {
					stack.push(path);
				} else if [".php", ".tpl", ".inc", ".phtml"]
					.iter()
					.any(|ext| path.ends_with(ext))
				{
					out.push(path);
				}
			}
		}
		out
	}

	pub fn build(&mut self) {
		for path in self.list_files() {
			self.update(&path);
		}
	}

	/// Read the syntax tree of every file of the index on `threads` threads (0: one per CPU), so that the first lookups do not
	/// pay for it. The parse of a file does not depend on the others; only the cache is shared.
	pub fn parse_all(&self, threads: usize) {
		let threads = if threads == 0 {
			thread::available_parallelism().map_or(1, usize::from)
		} else {
			threads
		};
		let files = self.files_by_size();
		let next = AtomicUsize::new(0);
		thread::scope(|scope| {
			for _ in 0..threads {
				scope.spawn(|| {
					loop {
						let i = next.fetch_add(1, Ordering::Relaxed);
						let Some(path) = files.get(i) else { break };
						self.get_parse(path);
					}
				});
			}
		});
	}

	/// Watcher step: re-read the files whose mtime changed or that are gone; with `relist`, also pick up new files.
	/// Returns the number of files touched.
	pub fn poll(&mut self, relist: bool) -> usize {
		let mut touched = 0;
		let known: Vec<(String, i128)> = self.mtimes.iter().map(|(p, m)| (p.clone(), *m)).collect();
		for (path, mtime) in known {
			if mtime_ns(&path) != Some(mtime) {
				self.update(&path);
				touched += 1;
			}
		}
		if relist {
			for path in self.list_files() {
				if !self.mtimes.contains_key(&path) {
					self.update(&path);
					touched += 1;
				}
			}
		}
		touched
	}

	fn scan(&self, path: &str) -> Option<Vec<Edge>> {
		let text = read_lossy(path)?;
		if !QUICK.is_match(&text) {
			return Some(Vec::new());
		}
		let mapping = Mapping {
			root: Some(self.root.clone()),
			constants: constants_for(&self.root, &self.cfg, path),
			wrappers: self.wrappers.clone(),
		};
		let mut out = Vec::new();
		let mut done: HashSet<usize> = HashSet::new();
		for m in QUICK.find_iter(&text) {
			let a = text[..m.start()].rfind('\n').map_or(0, |i| i + 1);
			if !done.insert(a) {
				continue;
			}
			let b = text[m.end()..].find('\n').map(|i| i + m.end());
			let line = text[a..b.unwrap_or(text.len())].trim_end_matches('\r');
			let ln = text[..a].matches('\n').count();
			for s in scan_line(path, line, &mapping) {
				out.push(Edge {
					line: ln,
					col: s.start,
					end: s.end,
					exact: s.exact,
					patterns: s.patterns,
				});
			}
		}
		Some(out)
	}

	/// Read one file for the index (its mtime and its include edges) without touching the index: it can run on several threads.
	pub fn scan_file(&self, path: &str) -> Scan {
		Scan {
			mtime: mtime_ns(path),
			edges: self.scan(path),
		}
	}

	/// Re-read `path` and replace its entries in the index (remove them if the file is gone).
	pub fn update(&mut self, path: &str) {
		let scan = self.scan_file(path);
		self.apply(path, scan);
	}

	/// Replace the entries of `path` with what `scan_file` read.
	///
	/// # Panics
	///
	/// Panics if a lock of the index was poisoned by a thread that panicked while holding it.
	pub fn apply(&mut self, path: &str, scan: Scan) {
		let Scan { mtime, edges: outs } = scan;
		match (mtime, &outs) {
			(Some(mt), Some(_)) => {
				self.mtimes.insert(path.to_owned(), mt);
			}
			_ => {
				self.mtimes.remove(path);
			}
		}
		for edge in self.out.get(path).into_iter().flatten() {
			for (target, _) in &edge.exact {
				if let Some(set) = self.inc.get_mut(target) {
					set.remove(path);
				}
			}
		}
		self.fz.shift_remove(path);
		let caches = self.caches.get_mut().unwrap();
		caches.parsed.remove(path);
		caches.incs.remove(path);
		caches.globs.clear();
		caches.flows = Flows::default();
		let Some(outs) = outs else {
			self.out.shift_remove(path);
			return;
		};
		for edge in &outs {
			for (target, _) in &edge.exact {
				self
					.inc
					.entry(target.clone())
					.or_default()
					.insert(path.to_owned());
			}
			for (pattern, label) in &edge.patterns {
				self.fz.entry(path.to_owned()).or_default().push(Fuzzy {
					glob: Glob::new(pattern),
					label: *label,
					line: edge.line,
					col: edge.col,
				});
			}
		}
		self.out.insert(path.to_owned(), outs);
	}

	/// Whether `path` has been read into the index.
	pub fn is_indexed(&self, path: &str) -> bool {
		self.out.contains_key(path)
	}

	/// How many files have been read into the index.
	pub fn file_count(&self) -> usize {
		self.mtimes.len()
	}

	/// The files of the index, the biggest first (the order in which to parse them on several threads).
	pub fn files_by_size(&self) -> Vec<String> {
		let mut sized: Vec<(u64, &String)> = self
			.mtimes
			.keys()
			.map(|path| (fs::metadata(path).map_or(0, |m| m.len()), path))
			.collect();
		sized.sort_by_key(|a| std::cmp::Reverse(a.0));
		sized.into_iter().map(|(_, path)| path.clone()).collect()
	}

	/// Reflect added, removed and modified files across the whole repository.
	pub fn sync(&mut self) {
		let files: HashSet<String> = self.list_files().into_iter().collect();
		let gone: Vec<String> = self
			.out
			.keys()
			.filter(|p| !files.contains(*p))
			.cloned()
			.collect();
		for path in gone {
			self.update(&path);
		}
		for path in files {
			if !self.out.contains_key(&path) {
				self.update(&path);
			}
		}
	}

	// ---- lookups ----

	/// The parse of the file at `path`, kept until its modification time changes.
	///
	/// # Panics
	///
	/// Panics if a lock of the index was poisoned by a thread that panicked while holding it.
	pub fn get_parse(&self, path: &str) -> Arc<Parsed> {
		let Some(mtime) = mtime_ns(path) else {
			return Arc::default();
		};
		if let Some(parsed) = self.cached_parse(path, mtime) {
			return parsed;
		}
		// Parse a file once even when several threads ask for it at the same time (a lookup while `parse_all` runs).
		let lock = Arc::clone(
			self
				.parsing
				.lock()
				.unwrap()
				.entry(path.to_owned())
				.or_default(),
		);
		let _guard = lock.lock().unwrap();
		if let Some(parsed) = self.cached_parse(path, mtime) {
			return parsed;
		}
		let Some(text) = read_lossy(path) else {
			return Arc::default();
		};
		let parsed = Arc::new(php_scope::parse(before_halt(&text).as_bytes()));
		self
			.caches
			.lock()
			.unwrap()
			.parsed
			.insert(path.to_owned(), (mtime, Arc::clone(&parsed)));
		parsed
	}

	fn cached_parse(&self, path: &str, mtime: i128) -> Option<Arc<Parsed>> {
		let caches = self.caches.lock().unwrap();
		caches
			.parsed
			.get(path)
			.filter(|(mt, _)| *mt == mtime)
			.map(|(_, parsed)| Arc::clone(parsed))
	}

	/// The include statements of `path` (only those in PHP code; the word in comments or HTML is ignored).
	///
	/// # Panics
	///
	/// Panics if a lock of the index was poisoned by a thread that panicked while holding it.
	pub fn includes_of(&self, path: &str) -> Arc<Vec<Inc>> {
		let Some(outs) = self.out.get(path) else {
			return Arc::default();
		};
		if outs.is_empty() {
			return Arc::default();
		}
		let Some(mtime) = mtime_ns(path) else {
			return Arc::default();
		};
		if let Some((mt, incs)) = self.caches.lock().unwrap().incs.get(path)
			&& *mt == mtime
		{
			return Arc::clone(incs);
		}
		let positions: HashMap<(usize, usize), u32> = self
			.get_parse(path)
			.includes
			.iter()
			.map(|&(l, c, s)| ((l, c), s))
			.collect();
		let result: Arc<Vec<Inc>> = Arc::new(
			outs
				.iter()
				.filter_map(|e| {
					positions.get(&(e.line, e.col)).map(|&scope| Inc {
						line: e.line,
						col: e.col,
						end: e.end,
						scope,
						exact: e.exact.clone(),
						patterns: e.patterns.clone(),
					})
				})
				.collect(),
		);
		self
			.caches
			.lock()
			.unwrap()
			.incs
			.insert(path.to_owned(), (mtime, Arc::clone(&result)));
		result
	}

	/// Every file that includes `path`: exact / candidate edges from the hash index, then fuzzy edges matched lazily against
	/// their patterns. Ordered by label strength, file name and line.
	pub fn includers_of(&self, path: &str) -> Vec<Ref> {
		let mut refs: IndexMap<(String, usize, usize), Ref> = IndexMap::new();
		if let Some(sources) = self.inc.get(path) {
			for src in sources {
				for inc in self.includes_of(src).iter() {
					for (target, label) in &inc.exact {
						if target == path {
							refs.insert(
								(src.clone(), inc.line, inc.col),
								Ref {
									src: src.clone(),
									inc: inc.clone(),
									label: *label,
								},
							);
						}
					}
				}
			}
		}
		for (src, items) in &self.fz {
			let hits: Vec<(usize, usize, Label)> = items
				.iter()
				.filter(|f| f.glob.is_match(path.as_bytes()))
				.map(|f| (f.line, f.col, f.label))
				.collect();
			if hits.is_empty() {
				continue;
			}
			let by_pos: HashMap<(usize, usize), Inc> = self
				.includes_of(src)
				.iter()
				.map(|i| ((i.line, i.col), i.clone()))
				.collect();
			for (line, col, label) in hits {
				if let Some(inc) = by_pos.get(&(line, col)) {
					refs.entry((src.clone(), line, col)).or_insert_with(|| Ref {
						src: src.clone(),
						inc: inc.clone(),
						label,
					});
				}
			}
		}
		let mut list: Vec<Ref> = refs.into_values().collect();
		list.sort_by(|a, b| {
			(std::cmp::Reverse(strength(a.label)), &a.src, a.inc.line).cmp(&(
				std::cmp::Reverse(strength(b.label)),
				&b.src,
				b.inc.line,
			))
		});
		list
	}

	/// The files an include may pull in (patterns are expanded lazily here), and whether a pattern matches more than
	/// `MAX_MATCHES` files (vague).
	///
	/// # Panics
	///
	/// Panics if a lock of the index was poisoned by a thread that panicked while holding it.
	pub fn targets_of(&self, inc: &Inc) -> (Vec<(String, Label)>, bool) {
		let mut out = inc.exact.clone();
		let mut vague = false;
		for (pattern, label) in &inc.patterns {
			let cached = self.caches.lock().unwrap().globs.get(pattern).cloned();
			let hits = cached.unwrap_or_else(|| {
				let hits = glob_files(pattern);
				self
					.caches
					.lock()
					.unwrap()
					.globs
					.insert(pattern.clone(), hits.clone());
				hits
			});
			if hits.len() > MAX_MATCHES {
				vague = true;
				continue;
			}
			for hit in hits {
				let item = (hit, *label);
				if !out.contains(&item) {
					out.push(item);
				}
			}
		}
		(out, vague)
	}

	// ---- variable scope inheritance ----

	/// Whether including `path` defines `name` in its global scope (includes inside it count too).
	fn included_defines(&self, path: &str, name: &str, seen: &mut HashSet<Seen>) -> Found {
		if !seen.insert(Seen::Included(path.to_owned())) {
			return None;
		}
		if let Some(&line) = self.get_parse(path).defs.get(&(0, name.to_owned())) {
			return Some((path.to_owned(), line, 2));
		}
		for inc in self.includes_of(path).iter() {
			if inc.scope == 0 {
				for (target, label) in self.targets_of(inc).0.into_iter().take(MAX_TARGETS) {
					if let Some((file, line, st)) = self.included_defines(&target, name, seen) {
						return Some((file, line, st.min(strength(label))));
					}
				}
			}
		}
		None
	}

	/// Whether `name` is already defined at `line` of scope `scope` of `path` -> (defining file, line, strength).
	/// With `own` false, definitions in `path` itself are skipped (Intelephense already looked at them).
	fn find_var(
		&self,
		path: &str,
		scope: u32,
		line: usize,
		name: &str,
		seen: &mut HashSet<Seen>,
		own: bool,
	) -> Found {
		if own
			&& let Some(&l) = self.get_parse(path).defs.get(&(scope, name.to_owned()))
			&& l <= line
		{
			return Some((path.to_owned(), l, 2));
		}
		for inc in self.includes_of(path).iter() {
			if inc.scope == scope && inc.line <= line {
				for (target, label) in self.targets_of(inc).0.into_iter().take(MAX_TARGETS) {
					if let Some((file, l, st)) = self.included_defines(&target, name, seen) {
						return Some((file, l, st.min(strength(label))));
					}
				}
			}
		}
		if scope == 0 {
			for r in self.includers_of(path).into_iter().take(MAX_INCLUDERS) {
				if !seen.insert(Seen::Use(r.src.clone(), r.inc.line)) {
					continue;
				}
				if let Some((file, l, st)) =
					self.find_var(&r.src, r.inc.scope, r.inc.line, name, seen, true)
				{
					return Some((file, l, st.min(strength(r.label))));
				}
			}
		}
		None
	}

	/// `included_defines` for `path` on its own (nothing seen yet), remembered until the index changes. Whether the include
	/// closure of a file defines a variable does not depend on how the walk got there, so the contexts that meet in a shared
	/// part share the answer.
	fn included_defines_cached(&self, path: &str, name: &str) -> Found {
		let key = (path.to_owned(), name.to_owned());
		if let Some(found) = self.caches.lock().unwrap().flows.defines.get(&key) {
			return found.clone();
		}
		let found = self.included_defines(path, name, &mut HashSet::new());
		let mut caches = self.caches.lock().unwrap();
		if caches.flows.defines.len() >= MAX_FLOW_ENTRIES {
			caches.flows.defines.clear();
		}
		caches.flows.defines.insert(key, found.clone());
		found
	}

	/// `includers_of`, remembered until the index changes (it does not depend on the variable asked about).
	fn includers_cached(&self, path: &str) -> Arc<Vec<Ref>> {
		if let Some(refs) = self.caches.lock().unwrap().flows.includers.get(path) {
			return Arc::clone(refs);
		}
		let refs = Arc::new(self.includers_of(path));
		let mut caches = self.caches.lock().unwrap();
		if caches.flows.includers.len() >= MAX_FLOW_ENTRIES {
			caches.flows.includers.clear();
		}
		caches
			.flows
			.includers
			.insert(path.to_owned(), Arc::clone(&refs));
		refs
	}

	/// The line of the first include of scope `scope` up to `line` of `path` whose target is unknown (see `uncertain`),
	/// remembered until the index changes.
	fn first_uncertain_include(&self, path: &str, scope: u32, line: usize) -> Option<usize> {
		let key = (path.to_owned(), scope, line);
		if let Some(found) = self.caches.lock().unwrap().flows.uncertain.get(&key) {
			return *found;
		}
		let mut seen = HashSet::new();
		let found = self
			.includes_of(path)
			.iter()
			.find(|inc| inc.scope == scope && inc.line <= line && self.include_uncertain(inc, &mut seen))
			.map(|inc| inc.line);
		let mut caches = self.caches.lock().unwrap();
		if caches.flows.uncertain.len() >= MAX_FLOW_ENTRIES {
			caches.flows.uncertain.clear();
		}
		caches.flows.uncertain.insert(key, found);
		found
	}

	fn target_uncertain(&self, path: &str, seen: &mut HashSet<Seen>) -> bool {
		if !seen.insert(Seen::Target(path.to_owned())) {
			return false;
		}
		self
			.includes_of(path)
			.iter()
			.any(|inc| inc.scope == 0 && self.include_uncertain(inc, seen))
	}

	fn include_uncertain(&self, inc: &Inc, seen: &mut HashSet<Seen>) -> bool {
		if !inc.known() {
			return true;
		}
		let (targets, vague) = self.targets_of(inc);
		if vague || targets.is_empty() {
			return true; // a vague pattern, or a pattern / path that matches no existing file
		}
		targets
			.iter()
			.take(MAX_TARGETS)
			.any(|(t, _)| self.target_uncertain(t, seen))
	}

	/// Whether the flow up to `line` of scope `scope` of `path` contains an include whose target is unknown.
	fn uncertain(&self, path: &str, scope: u32, line: usize, seen: &mut HashSet<Seen>) -> bool {
		for inc in self.includes_of(path).iter() {
			if inc.scope == scope && inc.line <= line && self.include_uncertain(inc, seen) {
				return true;
			}
		}
		if scope == 0 {
			let refs = self.includers_of(path);
			if refs.len() > MAX_INCLUDERS {
				return true;
			}
			for r in refs {
				if !seen.insert(Seen::Use(r.src.clone(), r.inc.line)) {
					continue;
				}
				if self.uncertain(&r.src, r.inc.scope, r.inc.line, seen) {
					return true;
				}
			}
		}
		false
	}

	/// When Intelephense says "$name is undefined" at `line` (0-based) of `path`, what the include flow says.
	pub fn classify(&self, path: &str, line: usize, name: &str) -> Flow {
		let scope = php_scope::scope_at(&self.get_parse(path).scopes, line);
		if let Some((file, l, st)) = self.find_var(path, scope, line, name, &mut HashSet::new(), false)
		{
			return if st == 2 {
				Flow::Inherited(file, l)
			} else {
				Flow::Maybe(file, l)
			};
		}
		if self.uncertain(path, scope, line, &mut HashSet::new()) {
			return Flow::Drop;
		}
		if scope == 0 {
			let n = self.includers_of(path).len();
			return if n > 0 { Flow::Missing(n) } else { Flow::Drop };
		}
		Flow::Keep
	}

	// ---- queries for explicit tools (MCP) ----

	/// The include statements on `line` (0-based) of `path` and what each points to.
	pub fn resolve(&self, path: &str, line: usize) -> Vec<Resolved> {
		self
			.includes_of(path)
			.iter()
			.filter(|inc| inc.line == line)
			.map(|inc| {
				let (targets, vague) = self.targets_of(inc);
				Resolved {
					col: inc.col,
					scope: inc.scope,
					known: inc.known(),
					vague,
					targets,
				}
			})
			.collect()
	}

	/// Where `name` comes from at `line` (0-based) of `path`.
	pub fn origin(&self, path: &str, line: usize, name: &str) -> Flow {
		let scope = php_scope::scope_at(&self.get_parse(path).scopes, line);
		if let Some((file, l, st)) = self.find_var(path, scope, line, name, &mut HashSet::new(), true) {
			return if file == path {
				Flow::Own(file, l)
			} else if st == 2 {
				Flow::Inherited(file, l)
			} else {
				Flow::Maybe(file, l)
			};
		}
		if self.uncertain(path, scope, line, &mut HashSet::new()) {
			return Flow::Unknown;
		}
		if scope == 0 {
			let n = self.includers_of(path).len();
			return if n > 0 {
				Flow::Missing(n)
			} else {
				Flow::Unknown
			};
		}
		Flow::Undefined
	}

	/// `(includes, included_by)`: node trees of the files `path` includes and of the files that include it. Cycles are cut.
	pub fn tree(&self, path: &str, depth: usize, breadth: usize, budget: usize) -> (Node, Node) {
		let mut limits = TreeBudget {
			breadth,
			left: budget, // one budget for both directions, as in the Python code
		};
		let down = self.down(path, None, None, depth, &HashSet::new(), &mut limits);
		let up = self.up(path, None, None, depth, &HashSet::new(), &mut limits);
		(down, up)
	}

	fn down(
		&self,
		path: &str,
		label: Option<Label>,
		line: Option<usize>,
		depth: usize,
		seen: &HashSet<String>,
		limits: &mut TreeBudget,
	) -> Node {
		let mut node = Node {
			file: path.to_owned(),
			label,
			line,
			children: Vec::new(),
			more: 0,
		};
		if depth == 0 || seen.contains(path) {
			return node;
		}
		let mut kids: Vec<(String, Label, usize)> = Vec::new();
		for inc in self.includes_of(path).iter() {
			for (target, lb) in self.targets_of(inc).0.into_iter().take(MAX_TARGETS) {
				kids.push((target, lb, inc.line));
			}
		}
		let mut inner = seen.clone();
		inner.insert(path.to_owned());
		for (target, lb, ln) in kids.iter().take(limits.breadth) {
			if limits.left == 0 {
				break;
			}
			limits.left -= 1;
			node
				.children
				.push(self.down(target, Some(*lb), Some(*ln), depth - 1, &inner, limits));
		}
		node.more = kids.len() - node.children.len();
		node
	}

	fn up(
		&self,
		path: &str,
		label: Option<Label>,
		line: Option<usize>,
		depth: usize,
		seen: &HashSet<String>,
		limits: &mut TreeBudget,
	) -> Node {
		let mut node = Node {
			file: path.to_owned(),
			label,
			line,
			children: Vec::new(),
			more: 0,
		};
		if depth == 0 || seen.contains(path) {
			return node;
		}
		let refs = self.includers_of(path);
		let mut inner = seen.clone();
		inner.insert(path.to_owned());
		for r in refs.iter().take(limits.breadth) {
			if limits.left == 0 {
				break;
			}
			limits.left -= 1;
			node.children.push(self.up(
				&r.src,
				Some(r.label),
				Some(r.inc.line),
				depth - 1,
				&inner,
				limits,
			));
		}
		node.more = refs.len() - node.children.len();
		node
	}
}

/// How much of an include tree is read: the number of children of a node, and what is left of the number of nodes.
struct TreeBudget {
	breadth: usize,
	left: usize,
}

#[cfg(test)]
mod tests {
	use super::*;
	use regex::bytes::RegexBuilder;

	/// The regex that the matcher replaced: `*` is `[^/]*`, anchored at both ends, bytes.
	fn reference(pattern: &str) -> regex::bytes::Regex {
		let body = pattern
			.split('*')
			.map(|part| {
				use std::fmt::Write as _;
				part.bytes().fold(String::new(), |mut hex, b| {
					let _ = write!(hex, "\\x{b:02X}");
					hex
				})
			})
			.collect::<Vec<_>>()
			.join("[^/]*");
		RegexBuilder::new(&format!("^{body}$"))
			.unicode(false)
			.dot_matches_new_line(true)
			.build()
			.unwrap()
	}

	#[test]
	fn code_stops_at_halt_compiler() {
		assert_eq!(
			before_halt("<?php\n$a = 1;\n__HALT_COMPILER(); junk"),
			"<?php\n$a = 1;\n"
		);
		assert_eq!(before_halt("<?php $a = 1;"), "<?php $a = 1;");
	}

	#[test]
	fn glob_cases() {
		let cases: [(&str, &str, bool); 12] = [
			("/a/b/*.php", "/a/b/x.php", true),
			("/a/b/*.php", "/a/b/c/x.php", false),
			("/a/*/c/*.tpl", "/a/b/c/x.tpl", true),
			("/a/*/c/*.tpl", "/a/b/d/c/x.tpl", false),
			("/a/b.php", "/a/b.php", true),
			("/a/b.php", "/a/b.phpx", false),
			("*", "abc", true),
			("*", "a/c", false),
			("a**b", "ab", true),
			("a*b*b", "abb", true),
			("a*b*b", "ab", false),
			("/x/*日本*.tpl", "/x/日本語日本.tpl", true),
		];
		for (pattern, path, want) in cases {
			assert_eq!(
				Glob::new(pattern).is_match(path.as_bytes()),
				want,
				"{pattern} {path}"
			);
			assert_eq!(
				reference(pattern).is_match(path.as_bytes()),
				want,
				"reference {pattern} {path}"
			);
		}
	}

	/// The matcher gives what the regex gave, on many small random patterns and paths.
	#[test]
	fn glob_matches_the_regex() {
		let alphabet = *b"ab/*.";
		let mut state = 0x2545_F491_4F6C_DD1D_u64;
		let mut next = || {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			state
		};
		for _ in 0..20000 {
			let pattern: String = (0..(next() % 7))
				.map(|_| alphabet[(next() % 5) as usize] as char)
				.collect();
			let path: String = (0..(next() % 9))
				.map(|_| alphabet[(next() % 4) as usize] as char)
				.collect();
			assert_eq!(
				Glob::new(&pattern).is_match(path.as_bytes()),
				reference(&pattern).is_match(path.as_bytes()),
				"{pattern:?} {path:?}"
			);
		}
	}
}
