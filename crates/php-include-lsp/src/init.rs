//! Generate `.intelephense-inject.json` (the constants mapping) from the `define()` calls of a repository.
//! A port of `php-include-lsp-init`; see its description: the main web root is the parent of the `src` directory of the shallowest
//! config file that defines a root constant, root constants map to it, `define('X_PATH', ROOT_PATH . 'rel/')` maps to that
//! relative path (chains are resolved over several passes), and definitions that differ from the main one go to `scopes`.

use std::{
	collections::{BTreeMap, HashMap},
	path::Path,
	process::Command,
	sync::LazyLock,
};

use include_resolver::normpath;
use regex::Regex;
use serde_json::{Value, value::RawValue};

const NAME: &str = ".intelephense-inject.json";
const CONST: &str = "[A-Z][A-Z0-9_]*";

static DEFINE: LazyLock<Regex> = LazyLock::new(|| {
	let part = format!(r#"(?:{CONST}|'[^']*'|"[^"$\\]*")"#);
	Regex::new(&format!(
		r#"define\(\s*['"]({CONST})['"]\s*,\s*({part}(?:\s*\.\s*{part})*)\s*\)"#
	))
	.unwrap()
});
static TOKEN: LazyLock<Regex> =
	LazyLock::new(|| Regex::new(&format!(r#"({CONST})|'([^']*)'|"([^"$\\]*)""#)).unwrap());

/// A map that keeps the order in which keys were first set (like a Python dict).
#[derive(Default, Clone)]
struct Ordered(Vec<(String, String)>);

impl Ordered {
	fn get(&self, key: &str) -> Option<&String> {
		self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
	}
	fn set(&mut self, key: &str, value: String) {
		match self.0.iter_mut().find(|(k, _)| k == key) {
			Some(slot) => slot.1 = value,
			None => self.0.push((key.to_owned(), value)),
		}
	}
}

fn git(root: &str, args: &[&str]) -> Result<String, String> {
	let output = Command::new("git")
		.arg("-C")
		.arg(root)
		.args(args)
		.output()
		.map_err(|e| format!("cannot run git: {e}"))?;
	if !output.status.success() {
		return Err(format!(
			"git {} failed: {}",
			args.join(" "),
			String::from_utf8_lossy(&output.stderr).trim()
		));
	}
	Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn dirname(path: &str) -> &str {
	path.rfind('/').map_or("", |i| &path[..i])
}

fn basename(path: &str) -> &str {
	path.rsplit('/').next().unwrap_or(path)
}

/// The path that a `define()`'s expression stands for, or None (no constant in it, an unknown constant, an absolute path).
fn value(expr: &str, table: &Ordered) -> Option<String> {
	let tokens: Vec<_> = TOKEN.captures_iter(expr).collect();
	if !tokens.iter().any(|c| c.get(1).is_some()) {
		return None; // no constant (literals only): not a path (keys, addresses, ...)
	}
	let mut out = String::new();
	for c in &tokens {
		if let Some(constant) = c.get(1) {
			out.push_str(table.get(constant.as_str())?);
		} else {
			out.push_str(
				c.get(2)
					.map(|m| m.as_str())
					.filter(|s| !s.is_empty())
					.or_else(|| c.get(3).map(|m| m.as_str()))
					.unwrap_or(""),
			);
		}
	}
	if out.starts_with('/') {
		return None;
	}
	let trailing = if out.ends_with('/') { "/" } else { "" };
	Some(format!(
		"{}{trailing}",
		normpath(&out).trim_end_matches('/')
	))
}

/// The JSON text `raw`, laid out like Python's `json.dump(indent=2)` (key order and values are kept as they are), as the value
/// of a key at depth 1 (continuation lines are indented by two more spaces).
fn reformat(raw: &str) -> String {
	let mut out = String::new();
	let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
	let mut chars = raw.chars().peekable();
	let newline = |out: &mut String, depth: usize| {
		out.push('\n');
		out.push_str(&"  ".repeat(depth + 1));
	};
	while let Some(c) = chars.next() {
		if in_string {
			out.push(c);
			if escaped {
				escaped = false;
			} else if c == '\\' {
				escaped = true;
			} else if c == '"' {
				in_string = false;
			}
			continue;
		}
		match c {
			c if c.is_whitespace() => {}
			'"' => {
				in_string = true;
				out.push(c);
			}
			'{' | '[' => {
				out.push(c);
				let closing = if c == '{' { '}' } else { ']' };
				while chars.peek().is_some_and(|n| n.is_whitespace()) {
					chars.next();
				}
				if chars.peek() == Some(&closing) {
					out.push(chars.next().unwrap()); // an empty container stays on one line
				} else {
					depth += 1;
					newline(&mut out, depth);
				}
			}
			'}' | ']' => {
				depth = depth.saturating_sub(1);
				newline(&mut out, depth);
				out.push(c);
			}
			',' => {
				out.push(c);
				newline(&mut out, depth);
			}
			':' => out.push_str(": "),
			_ => out.push(c),
		}
	}
	out
}

fn truthy(value: &Value) -> bool {
	match value {
		Value::Null | Value::Bool(false) => false,
		Value::Bool(true) => true,
		Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
		Value::String(s) => !s.is_empty(),
		Value::Array(a) => !a.is_empty(),
		Value::Object(o) => !o.is_empty(),
	}
}

fn quote(s: &str) -> String {
	serde_json::to_string(s).unwrap()
}

fn constants_json(map: &Ordered, indent: usize) -> String {
	let pad = " ".repeat(indent);
	let items: Vec<String> = map
		.0
		.iter()
		.map(|(k, v)| format!("{pad}  {}: {}", quote(k), quote(v)))
		.collect();
	format!("{{\n{}\n{pad}}}", items.join(",\n"))
}

pub fn run(args: Vec<String>) -> i32 {
	let (mut root_consts, mut pattern, mut repository) = (
		Vec::<String>::new(),
		r"(^|/)src/[^/]*config[^/]*\.php$".to_owned(),
		None::<String>,
	);
	let mut it = args.into_iter();
	while let Some(arg) = it.next() {
		match arg.as_str() {
			"--root-const" => root_consts.extend(it.next()),
			"--config-pattern" => pattern = it.next().unwrap_or(pattern),
			"-h" | "--help" => {
				println!(
					"usage: php-include-lsp init --root-const NAME [--root-const NAME ...] [--config-pattern REGEX] [repository]"
				);
				return 0;
			}
			other => repository = Some(other.to_owned()),
		}
	}
	if root_consts.is_empty() {
		eprintln!("php-include-lsp init: --root-const is required");
		return 2;
	}
	match generate(&root_consts, &pattern, repository) {
		Ok(()) => 0,
		Err(message) => {
			eprintln!("{message}");
			1
		}
	}
}

/// Resolve the chains of definitions (A = B . 'x', B = `ROOT_PATH` . 'y') over several passes: a definition that equals the main
/// one is dropped, one that differs goes to the `scopes` of its directory.
fn resolve_defs(
	defs: Vec<(String, String, String, u8)>,
	root_consts: &[String],
	consts: &mut Ordered,
	scopes: &mut BTreeMap<String, Ordered>,
) {
	let mut pending: Vec<_> = defs
		.into_iter()
		.filter(|d| !root_consts.contains(&d.0))
		.collect();
	for _ in 0..6 {
		// resolve chains (A = B . 'x', B = ROOT_PATH . 'y')
		let mut rest = Vec::new();
		for (name, expr, f, prio) in &pending {
			let Some(v) = value(expr, consts) else {
				rest.push((name.clone(), expr.clone(), f.clone(), *prio));
				continue;
			};
			if *prio == 0 || consts.get(name).is_none() {
				consts.set(name, v);
			} else if consts.get(name) != Some(&v) {
				let base = dirname(f);
				let scope = if basename(base) == "src" {
					dirname(base)
				} else {
					base
				};
				scopes.entry(scope.to_owned()).or_default().set(name, v);
			}
		}
		if rest.len() == pending.len() {
			break;
		}
		pending = rest;
	}
}

/// Keep the generated file out of `git status`: add it to `.git/info/exclude`.
fn update_exclude(root: &str) -> Result<(), String> {
	let exclude_rel = git(root, &["rev-parse", "--git-path", "info/exclude"])?
		.trim()
		.to_owned();
	let exclude = Path::new(root).join(exclude_rel);
	if let Some(dir) = exclude.parent() {
		let _ = std::fs::create_dir_all(dir);
	}
	let current = std::fs::read_to_string(&exclude).unwrap_or_default();
	if !current.split('\n').any(|l| l == format!("/{NAME}")) {
		let sep = if current.is_empty() || current.ends_with('\n') {
			""
		} else {
			"\n"
		};
		let _ = std::fs::write(&exclude, format!("{current}{sep}/{NAME}\n"));
	}
	Ok(())
}

/// The text of the file: the constants, the scopes, and the hand-written `wrappers` kept as they are.
fn render(
	consts: &Ordered,
	scopes: &BTreeMap<String, Ordered>,
	old: &HashMap<String, Box<RawValue>>,
) -> String {
	use std::fmt::Write as _;
	let mut body = format!("{{\n  \"constants\": {}", constants_json(consts, 2));
	if !scopes.is_empty() {
		let items: Vec<String> = scopes
			.iter()
			.map(|(p, c)| {
				format!(
					"    {{\n      \"path\": {},\n      \"constants\": {}\n    }}",
					quote(&format!("{p}/")),
					constants_json(c, 6)
				)
			})
			.collect();
		let _ = write!(body, ",\n  \"scopes\": [\n{}\n  ]", items.join(",\n"));
	}
	if let Some(wrappers) = old
		.get("wrappers")
		.filter(|w| serde_json::from_str::<Value>(w.get()).is_ok_and(|v| truthy(&v)))
	{
		let _ = write!(body, ",\n  \"wrappers\": {}", reformat(wrappers.get()));
	}
	body.push_str("\n}\n");
	body
}

fn generate(
	root_consts: &[String],
	pattern: &str,
	repository: Option<String>,
) -> Result<(), String> {
	let repository = repository.unwrap_or_else(|| {
		std::env::current_dir()
			.map(|p| p.to_string_lossy().into_owned())
			.unwrap_or_default()
	});
	let root = git(&repository, &["rev-parse", "--show-toplevel"])?
		.trim()
		.to_owned();
	let pattern_re = Regex::new(pattern).map_err(|e| format!("bad --config-pattern: {e}"))?;
	let root_def = Regex::new(&format!(
		r#"define\(\s*['"](?:{})['"]"#,
		root_consts
			.iter()
			.map(|c| regex::escape(c))
			.collect::<Vec<_>>()
			.join("|")
	))
	.unwrap();
	let read = |f: &str| {
		std::fs::read(Path::new(&root).join(f)).map(|b| String::from_utf8_lossy(&b).into_owned())
	};

	let listed = git(&root, &["ls-files", "-z"])?;
	let mut roots: Vec<String> = listed
		.split('\0')
		.filter(|f| pattern_re.is_match(f))
		.filter(|f| read(f).is_ok_and(|t| root_def.is_match(&t)))
		.map(|f| dirname(dirname(f)).to_owned())
		.collect();
	roots.sort_by(|a, b| (a.matches('/').count(), a).cmp(&(b.matches('/').count(), b)));
	roots.dedup();
	let Some(main_root) = roots.first().cloned() else {
		return Err(format!(
			"no config file defining {} was found (pattern: {pattern})",
			root_consts.join(" / ")
		));
	};
	let mut consts = Ordered::default();
	for c in root_consts {
		consts.set(c, format!("{main_root}/"));
	}
	let mut scopes: BTreeMap<String, Ordered> = BTreeMap::new();

	// Collect the defines of the whole repository that only join constants and strings with `.`. Definitions in the main web
	// root's config files come first; the rest follow.
	let mut defs: Vec<(String, String, String, u8)> = Vec::new();
	for f in git(&root, &["ls-files", "-z", "--", "*.php"])?.split('\0') {
		if f.is_empty() || f.contains("/vendor/") {
			continue;
		}
		let Ok(text) = read(f) else { continue };
		if !text.contains("define") {
			continue;
		}
		let main_src = format!("{main_root}/src/");
		let in_main_src = f.starts_with(&main_src)
			&& !f
				.chars()
				.skip(main_root.chars().count() + 5)
				.any(|c| c == '/')
			&& pattern_re.is_match(f);
		for c in DEFINE.captures_iter(&text) {
			defs.push((
				c[1].to_owned(),
				c[2].to_owned(),
				f.to_owned(),
				u8::from(!in_main_src),
			));
		}
	}
	defs.sort_by_key(|d| d.3); // stable: main configs first, file order kept

	resolve_defs(defs, root_consts, &mut consts, &mut scopes);

	let out = Path::new(&root).join(NAME);
	// The hand-written `wrappers` are kept as they are in the file (the order of their keys too).
	let old: HashMap<String, Box<RawValue>> = std::fs::read_to_string(&out)
		.ok()
		.and_then(|t| serde_json::from_str(&t).ok())
		.unwrap_or_default();
	let body = render(&consts, &scopes, &old);
	std::fs::write(&out, body).map_err(|e| format!("cannot write {}: {e}", out.display()))?;

	update_exclude(&root)?;
	println!(
		"{}: {} constants, {} scopes (main web root: {main_root})",
		out.display(),
		consts.0.len(),
		scopes.len()
	);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	/// What Python's `json.dumps(value, indent=2, ensure_ascii=False)` gives for the same JSON, as the value of a key at depth 1
	/// (continuation lines indented by two more spaces). The expected texts were produced by Python.
	#[test]
	fn reformat_matches_python_json_dump() {
		let cases: [(&str, &str); 5] = [
			(
				"[{\"match\":\"Finder::get_path\",\"alternates\":[[\"/tpl/\",\"/tpl_m/\"]]}]",
				"[\n    {\n      \"match\": \"Finder::get_path\",\n      \"alternates\": [\n        [\n          \"/tpl/\",\n          \"/tpl_m/\"\n        ]\n      ]\n    }\n  ]",
			),
			(
				"{\"a\":{\"b\":[1,2,{\"c\":null}],\"d\":[]},\"e\":{},\"f\":\"x\\\"y\\\\z\",\"g\":\"日本語\"}",
				"{\n    \"a\": {\n      \"b\": [\n        1,\n        2,\n        {\n          \"c\": null\n        }\n      ],\n      \"d\": []\n    },\n    \"e\": {},\n    \"f\": \"x\\\"y\\\\z\",\n    \"g\": \"日本語\"\n  }",
			),
			("[ ]", "[]"),
			(
				"{ \"k\" : [ true , false ] }",
				"{\n    \"k\": [\n      true,\n      false\n    ]\n  }",
			),
			(
				"{\n  \"z\": 1,\n  \"a\": [ \"x\" ]\n}",
				"{\n    \"z\": 1,\n    \"a\": [\n      \"x\"\n    ]\n  }",
			),
		];
		for (input, expected) in cases {
			assert_eq!(reformat(input), expected, "{input}");
		}
	}

	#[test]
	fn keeps_the_order_of_keys() {
		// the keys are not sorted: `match` stays before `alternates`
		assert!(
			reformat(r#"{"match":1,"alternates":2}"#)
				.find("match")
				.unwrap()
				< reformat(r#"{"match":1,"alternates":2}"#)
					.find("alternates")
					.unwrap()
		);
	}
}
