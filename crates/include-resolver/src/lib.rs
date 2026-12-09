//! Resolve constants inside include/require expressions with a per-repository mapping file.
//!
//! A port of `bin/inject.py`; the behaviour (including quirks) is kept the same, and `inject-scan` plus
//! `test/inject_parity.py` compare the two on a real repository.
//!
//! Paths are handled as Python's `os.path` does (lexical `normpath`, `join` that lets an absolute second argument win),
//! as strings, so that the results match byte for byte. Columns are counted in characters of the line, like the Python code.

use std::{collections::HashMap, fs, path::Path, sync::LazyLock};

use fancy_regex::{Captures, Regex};
use serde_json::Value;

pub const CONFIG_NAME: &str = ".intelephense-inject.json";
/// When a variable turns into a glob and matches more files than this, the target is too vague to return.
pub const MAX_CANDIDATES: usize = 30;

// What follows `include`. Anything wrapped in Class::method( or ->method( (nested wrappers and call chains included)
// is skipped, and the expression inside is read.
const WRAP: &str = r"[A-Za-z_]\w*(?:(?:::|->)[A-Za-z_]\w*\(\s*\)\s*)*(?:::|->)[A-Za-z_]\w*\(\s*";
static STMT: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(&format!(
		r"\b(?:include|require)(?:_once)?\b\s*\(?\s*(?:{WRAP})*"
	))
	.unwrap()
});
const DIRNAME: &str = r"((?:dirname\s*\(\s*)*(?:__DIR__|__FILE__)(?:\s*,\s*\d+)?(?:\s*\))*)";
static PART: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(&format!(
		r#"\s*(?:([A-Z][A-Z0-9_]*)(?![\w(:])|'((?:[^'\\]|\\.)*)'|"((?:[^"\\]|\\.)*)"|(\$[A-Za-z_]\w*(?:\[[^\]]*\]|->\w+)*)|{DIRNAME})\s*"#
	))
	.unwrap()
});
static INTERP: LazyLock<Regex> =
	LazyLock::new(|| Regex::new(r"\{\$[^}]*\}|\$[A-Za-z_]\w*(?:\[[^\]]*\]|->\w+)*").unwrap());
static LEVELS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r",\s*(\d+)").unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrapper {
	pub matcher: String,
	pub alternates: Vec<(String, String)>,
}

/// The mapping for one file: the repository root (if there is a mapping file), the constants and the wrappers.
#[derive(Debug, Clone, Default)]
pub struct Mapping {
	pub root: Option<String>,
	pub constants: HashMap<String, String>,
	pub wrappers: Vec<Wrapper>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Label {
	Exact,
	Candidate,
	Fuzzy,
}

impl Label {
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Exact => "exact",
			Self::Candidate => "candidate",
			Self::Fuzzy => "fuzzy",
		}
	}
}

/// One include statement of a line (see `scan_line`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
	pub start: usize,
	pub end: usize,
	pub exact: Vec<(String, Label)>,
	pub patterns: Vec<(String, Label)>,
}

// ---- os.path ----

#[must_use]
pub fn normpath(path: &str) -> String {
	if path.is_empty() {
		return ".".to_owned();
	}
	let initial = if path.starts_with("//") && !path.starts_with("///") {
		2
	} else {
		usize::from(path.starts_with('/'))
	};
	let mut comps: Vec<&str> = Vec::new();
	for comp in path.split('/') {
		if comp.is_empty() || comp == "." {
			continue;
		}
		if comp != ".." || (initial == 0 && comps.is_empty()) || comps.last() == Some(&"..") {
			comps.push(comp);
		} else if !comps.is_empty() {
			comps.pop();
		}
	}
	let joined = format!("{}{}", "/".repeat(initial), comps.join("/"));
	if joined.is_empty() {
		".".to_owned()
	} else {
		joined
	}
}

fn abspath(path: &str) -> String {
	if path.starts_with('/') {
		return normpath(path);
	}
	let cwd = std::env::current_dir()
		.map(|p| p.to_string_lossy().into_owned())
		.unwrap_or_default();
	normpath(&py_join(&cwd, path))
}

fn py_join(a: &str, b: &str) -> String {
	if b.starts_with('/') {
		b.to_owned()
	} else if a.is_empty() || a.ends_with('/') {
		format!("{a}{b}")
	} else {
		format!("{a}/{b}")
	}
}

fn dirname(path: &str) -> String {
	let head = &path[..path.rfind('/').map_or(0, |i| i + 1)];
	if !head.is_empty() && head.chars().any(|c| c != '/') {
		head.trim_end_matches('/').to_owned()
	} else {
		head.to_owned()
	}
}

pub fn relpath(path: &str, start: &str) -> String {
	let start_list: Vec<String> = abspath(start)
		.split('/')
		.filter(|c| !c.is_empty())
		.map(str::to_owned)
		.collect();
	let path_list: Vec<String> = abspath(path)
		.split('/')
		.filter(|c| !c.is_empty())
		.map(str::to_owned)
		.collect();
	let common = start_list
		.iter()
		.zip(&path_list)
		.take_while(|(a, b)| a == b)
		.count();
	let mut rel: Vec<String> = vec!["..".to_owned(); start_list.len() - common];
	rel.extend(path_list[common..].iter().cloned());
	if rel.is_empty() {
		".".to_owned()
	} else {
		rel.join("/")
	}
}

fn is_file(path: &str) -> bool {
	Path::new(path).is_file()
}

fn is_abs(path: &str) -> bool {
	path.starts_with('/')
}

// ---- mapping file ----

/// Walk up from `file_path` to find the mapping file. Returns (repository root, parsed JSON), or None.
#[must_use]
pub fn find_config(file_path: &str) -> Option<(String, Value)> {
	let mut dir = dirname(&abspath(file_path));
	loop {
		let candidate = py_join(&dir, CONFIG_NAME);
		if is_file(&candidate) {
			let text = fs::read_to_string(&candidate).ok()?;
			return serde_json::from_str(&text).ok().map(|cfg| (dir, cfg));
		}
		let parent = dirname(&dir);
		if parent == dir {
			return None;
		}
		dir = parent;
	}
}

fn string_map(value: Option<&Value>) -> HashMap<String, String> {
	value
		.and_then(Value::as_object)
		.map(|o| {
			o.iter()
				.filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
				.collect()
		})
		.unwrap_or_default()
}

/// The constants for `file_path`: the global ones, overridden by the longest matching `scopes` entry.
pub fn constants_for(root: &str, cfg: &Value, file_path: &str) -> HashMap<String, String> {
	let mut consts = string_map(cfg.get("constants"));
	let rel = relpath(&abspath(file_path), root);
	let mut best: Option<(String, &Value)> = None;
	for scope in cfg
		.get("scopes")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
	{
		let prefix = format!(
			"{}/",
			scope
				.get("path")
				.and_then(Value::as_str)
				.unwrap_or("")
				.trim_end_matches('/')
		);
		if rel.starts_with(&prefix) && best.as_ref().is_none_or(|(p, _)| prefix.len() > p.len()) {
			best = Some((prefix, scope));
		}
	}
	if let Some((_, scope)) = best {
		consts.extend(string_map(scope.get("constants")));
	}
	consts
}

pub fn wrappers_of(cfg: &Value) -> Vec<Wrapper> {
	cfg
		.get("wrappers")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.map(|w| Wrapper {
			matcher: w
				.get("match")
				.and_then(Value::as_str)
				.unwrap_or("")
				.to_owned(),
			alternates: w
				.get("alternates")
				.and_then(Value::as_array)
				.into_iter()
				.flatten()
				.filter_map(|pair| {
					Some((
						pair.get(0)?.as_str()?.to_owned(),
						pair.get(1)?.as_str()?.to_owned(),
					))
				})
				.collect(),
		})
		.collect()
}

impl Mapping {
	/// The mapping for `file_path`. Empty (no root) when there is no mapping file.
	#[must_use]
	pub fn for_file(file_path: &str) -> Self {
		match find_config(file_path) {
			Some((root, cfg)) => Self {
				constants: constants_for(&root, &cfg, file_path),
				wrappers: wrappers_of(&cfg),
				root: Some(root),
			},
			None => Self::default(),
		}
	}
}

// ---- include expressions ----

fn char_index(line: &str, byte: usize) -> usize {
	line[..byte].chars().count()
}

/// The path that a __DIR__ / __FILE__ / dirname(...) expression stands for.
fn dir_of(expr: &str, file_path: &str) -> String {
	let mut path = abspath(file_path);
	let nested = expr.matches("dirname").count();
	let levels = nested
		+ LEVELS
			.captures(expr)
			.ok()
			.flatten()
			.and_then(|c| c.get(1)?.as_str().parse::<usize>().ok())
			.map_or(0, |n| n.saturating_sub(1));
	if expr.contains("__DIR__") {
		path = dirname(&path);
	}
	for _ in 0..levels {
		path = dirname(&path);
	}
	path
}

enum Parsed {
	/// (end byte, joined path, whether a variable became '*')
	Expr(usize, String, bool),
	/// The expression cannot be read.
	Unreadable,
	/// A constant in the expression is not in the mapping.
	Unresolved,
}

fn part_at(line: &str, pos: usize) -> Option<Captures<'_, str>> {
	let caps = PART.captures_from_pos(line, pos).ok().flatten()?;
	(caps.get(0)?.start() == pos).then_some(caps)
}

fn parse(line: &str, stmt_end: usize, mapping: &Mapping, file_path: &str) -> Parsed {
	let mut pos = stmt_end;
	let mut parts: Vec<String> = Vec::new();
	let mut dynamic = false;
	while let Some(caps) = part_at(line, pos) {
		if let Some(constant) = caps.get(1) {
			match (
				mapping.constants.get(constant.as_str()),
				mapping.root.as_deref(),
			) {
				(Some(value), Some(root)) => parts.push(py_join(root, value)),
				_ => return Parsed::Unresolved,
			}
		} else if let Some(dirx) = caps.get(5) {
			parts.push(dir_of(dirx.as_str(), file_path));
		} else if caps.get(4).is_some() {
			parts.push("*".to_owned());
			dynamic = true;
		} else if let Some(s1) = caps.get(2) {
			parts.push(s1.as_str().to_owned());
		} else if let Some(s2) = caps.get(3) {
			let s2 = s2.as_str();
			if INTERP.is_match(s2).unwrap_or(false) {
				parts.push(INTERP.replace_all(s2, "*").into_owned());
				dynamic = true;
			} else {
				parts.push(s2.to_owned());
			}
		}
		pos = caps.get(0).map_or(pos, |m| m.end());
		if line[pos..].starts_with('.') {
			pos += 1;
		} else {
			break;
		}
	}
	if parts.is_empty() {
		return Parsed::Unreadable;
	}
	Parsed::Expr(pos, parts.concat(), dynamic) // joined as-is, like PHP's `.` (constant values usually end with a slash)
}

fn only_wildcards(path: &str) -> bool {
	path.chars().all(|c| matches!(c, '*' | '/' | '.'))
}

/// Add same-named files found by replacing the first `from` with `to` in each path (the original path comes first).
fn with_alternates(root: &str, paths: Vec<String>, alternates: &[(String, String)]) -> Vec<String> {
	let mut out: Vec<String> = Vec::new();
	for p in paths {
		if !out.contains(&p) {
			out.push(p.clone());
		}
		let rel = format!("/{}", relpath(&p, root));
		if rel.starts_with("/../") {
			continue;
		}
		for (from, to) in alternates {
			if rel.contains(from.as_str()) {
				let v = py_join(
					root,
					rel.replacen(from.as_str(), to, 1).trim_start_matches('/'),
				);
				if is_file(&v) && !out.contains(&v) {
					out.push(v);
				}
			}
		}
	}
	out
}

/// Candidate absolute paths for a joined path: relative to the including file's directory, then to the repository root.
fn bases(file_path: &str, path: &str, root: Option<&str>) -> Vec<String> {
	if is_abs(path) {
		return vec![normpath(path)];
	}
	let mut out = vec![normpath(&py_join(&dirname(file_path), path))];
	if let Some(root) = root {
		out.push(normpath(&py_join(root, path)));
	}
	out
}

#[must_use]
pub fn glob_files(pattern: &str) -> Vec<String> {
	let options = glob::MatchOptions {
		case_sensitive: true,
		require_literal_separator: true,
		require_literal_leading_dot: true,
	};
	let mut hits: Vec<String> = glob::glob_with(pattern, options)
		.map(|paths| {
			paths
				.filter_map(Result::ok)
				.map(|p| p.to_string_lossy().into_owned())
				.filter(|p| is_file(p))
				.collect()
		})
		.unwrap_or_default();
	hits.sort();
	hits
}

fn targets(
	file_path: &str,
	stmt_text: &str,
	path: &str,
	dynamic: bool,
	mapping: &Mapping,
) -> Vec<String> {
	if dynamic && only_wildcards(path) {
		return Vec::new(); // only variables: nothing to go on
	}
	let mut out: Vec<String> = Vec::new();
	for base in bases(file_path, path, mapping.root.as_deref()) {
		let hits = if dynamic {
			glob_files(&base)
		} else if is_file(&base) {
			vec![base]
		} else {
			vec![]
		};
		for hit in hits {
			if !out.contains(&hit) {
				out.push(hit);
			}
		}
		if !out.is_empty() {
			break; // prefer the first base that finds something (the directory of the file itself)
		}
	}
	if let Some(root) = mapping.root.as_deref() {
		for w in &mapping.wrappers {
			if !w.matcher.is_empty() && stmt_text.contains(w.matcher.as_str()) {
				out = with_alternates(root, out, &w.alternates);
			}
		}
	}
	if out.len() <= MAX_CANDIDATES {
		out
	} else {
		Vec::new()
	}
}

/// Absolute paths of the existing files the include statement at `col` (0-based, in characters) of `line` points to
/// (empty if it cannot be resolved).
///
/// A variable in the expression becomes `*` and matching files are listed (empty if there are more than
/// `MAX_CANDIDATES`). Literal relative paths resolve even without a mapping file.
#[must_use]
pub fn include_paths(
	file_path: &str,
	line: &str,
	col: usize,
	mapping: Option<&Mapping>,
) -> Vec<String> {
	mapping.map_or_else(
		|| include_paths_with(file_path, line, col, &Mapping::for_file(file_path)),
		|mapping| include_paths_with(file_path, line, col, mapping),
	)
}

fn include_paths_with(file_path: &str, line: &str, col: usize, mapping: &Mapping) -> Vec<String> {
	for m in STMT.find_iter(line).filter_map(Result::ok) {
		match parse(line, m.end(), mapping, file_path) {
			Parsed::Unresolved => return Vec::new(),
			Parsed::Unreadable => {}
			Parsed::Expr(end, path, dynamic) => {
				// only when the cursor is inside this statement (from the keyword to the end of the expression)
				if !(char_index(line, m.start()) <= col && col <= char_index(line, end)) {
					continue;
				}
				return targets(file_path, m.as_str(), &path, dynamic, mapping);
			}
		}
	}
	Vec::new()
}

/// Every include statement in `line`, for the reverse index.
///
/// `exact`: existing files for an include without variables (label Exact, or Candidate for a file found through a wrapper's
/// `alternates`). `patterns`: absolute glob patterns for an include with variables (label Fuzzy); nothing is expanded here.
/// A statement that cannot be resolved comes back with both lists empty, so that callers can tell there is an include whose
/// target is unknown.
pub fn scan_line(file_path: &str, line: &str, mapping: &Mapping) -> Vec<Statement> {
	let root = mapping.root.as_deref();
	let mut out = Vec::new();
	for m in STMT.find_iter(line).filter_map(Result::ok) {
		let (start, stmt_end) = (char_index(line, m.start()), char_index(line, m.end()));
		let Parsed::Expr(end_byte, path, dynamic) = parse(line, m.end(), mapping, file_path) else {
			out.push(Statement {
				start,
				end: stmt_end,
				exact: vec![],
				patterns: vec![],
			});
			continue;
		};
		let end = char_index(line, end_byte);
		let mut alts: Vec<(String, String)> = Vec::new();
		if root.is_some() {
			for w in &mapping.wrappers {
				if !w.matcher.is_empty() && m.as_str().contains(w.matcher.as_str()) {
					alts.extend(w.alternates.iter().cloned());
				}
			}
		}
		if dynamic {
			if only_wildcards(&path) {
				out.push(Statement {
					start,
					end,
					exact: vec![],
					patterns: vec![],
				}); // only variables: nothing to go on
				continue;
			}
			let mut patterns: Vec<String> = Vec::new();
			for base in bases(file_path, &path, root) {
				let mut candidates = vec![base.clone()];
				candidates.extend(
					alts
						.iter()
						.filter(|(from, _)| base.contains(from.as_str()))
						.map(|(from, to)| base.replacen(from.as_str(), to, 1)),
				);
				for candidate in candidates {
					if !patterns.contains(&candidate) {
						patterns.push(candidate);
					}
				}
			}
			out.push(Statement {
				start,
				end,
				exact: vec![],
				patterns: patterns.into_iter().map(|p| (p, Label::Fuzzy)).collect(),
			});
			continue;
		}
		let mut exact: Vec<(String, Label)> = Vec::new();
		for base in bases(file_path, &path, root) {
			if is_file(&base) {
				exact.push((base.clone(), Label::Exact));
				if let Some(root) = root {
					for (from, to) in &alts {
						let rel = format!("/{}", relpath(&base, root));
						if rel.contains(from.as_str()) {
							let v = py_join(
								root,
								rel.replacen(from.as_str(), to, 1).trim_start_matches('/'),
							);
							if is_file(&v) && !exact.contains(&(v.clone(), Label::Candidate)) {
								exact.push((v, Label::Candidate));
							}
						}
					}
				}
				break; // prefer the first base that finds something
			}
		}
		out.push(Statement {
			start,
			end,
			exact,
			patterns: vec![],
		});
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn os_path_functions_match_python() {
		assert_eq!(normpath("/a/b/../c/./d//e"), "/a/c/d/e");
		assert_eq!(normpath("a/../../b"), "../b");
		assert_eq!(normpath("/../a"), "/a");
		assert_eq!(normpath(""), ".");
		assert_eq!(dirname("/a/b/c.php"), "/a/b");
		assert_eq!(dirname("/c.php"), "/");
		assert_eq!(dirname("c.php"), "");
		assert_eq!(py_join("/a", "b"), "/a/b");
		assert_eq!(py_join("/a/", "b"), "/a/b");
		assert_eq!(py_join("/a", "/b"), "/b");
		assert_eq!(relpath("/a/b/c", "/a"), "b/c");
		assert_eq!(relpath("/a/x", "/a/b/c"), "../../x");
		assert_eq!(relpath("/a", "/a"), ".");
	}

	/// The cases of `test/inject_test.py`, on a temporary repository.
	#[test]
	fn dirname_forms() {
		let root = std::env::temp_dir().join(format!("include-resolver-test-{}", std::process::id()));
		let _ = fs::remove_dir_all(&root);
		for f in [
			"batch/sub/job.php",
			"batch/x.php",
			"batch/sub/y.php",
			"batch/lib/z.php",
			"a.php",
			"batch/b/1.php",
		] {
			let p = root.join(f);
			fs::create_dir_all(p.parent().unwrap()).unwrap();
			fs::write(p, "<?php\n").unwrap();
		}
		let root_s = root.to_string_lossy().into_owned();
		let job = format!("{root_s}/batch/sub/job.php");
		let mapping = Mapping {
			root: Some(root_s.clone()),
			..Mapping::default()
		};
		let scan = |line: &str| {
			let statements = scan_line(&job, line, &mapping);
			assert_eq!(statements.len(), 1, "{line}");
			let rel = |p: &str| relpath(p, &root_s);
			let mut exact: Vec<String> = statements[0].exact.iter().map(|(p, _)| rel(p)).collect();
			let mut patterns: Vec<String> = statements[0].patterns.iter().map(|(p, _)| rel(p)).collect();
			exact.sort();
			patterns.sort();
			(exact, patterns)
		};
		let cases: Vec<(&str, Vec<&str>, Vec<&str>)> = vec![
			(
				"require_once dirname(__FILE__) . '/../x.php';",
				vec!["batch/x.php"],
				vec![],
			),
			(
				"include(__DIR__.'/y.php');",
				vec!["batch/sub/y.php"],
				vec![],
			),
			(
				"require dirname(dirname(__FILE__)).'/lib/z.php';",
				vec!["batch/lib/z.php"],
				vec![],
			),
			(
				"require dirname(__DIR__, 2) . '/a.php';",
				vec!["a.php"],
				vec![],
			),
			(
				"require dirname(__FILE__, 3) . '/a.php';",
				vec!["a.php"],
				vec![],
			),
			(
				"include dirname(__FILE__, 2) . \"/b/$n.php\";",
				vec![],
				vec!["batch/b/*.php"],
			),
			("require __DIR__ . '/../nothing.php';", vec![], vec![]),
		];
		for (line, exact, patterns) in cases {
			let (got_exact, got_patterns) = scan(line);
			assert_eq!(
				(got_exact, got_patterns),
				(
					exact
						.iter()
						.map(std::string::ToString::to_string)
						.collect::<Vec<_>>(),
					patterns
						.iter()
						.map(std::string::ToString::to_string)
						.collect::<Vec<_>>()
				),
				"{line}"
			);
		}
		assert_eq!(
			include_paths(
				&job,
				"require_once dirname(__FILE__) . '/../x.php';",
				3,
				Some(&mapping)
			),
			vec![format!("{root_s}/batch/x.php")]
		);
		let _ = fs::remove_dir_all(&root);
	}
}
