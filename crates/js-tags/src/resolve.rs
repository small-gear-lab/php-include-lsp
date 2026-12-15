//! Where a `src` / `href` points to, and which class (in-house, library, third-party) it belongs to.

use std::{collections::HashMap, path::Path};

use crate::{
	Config, canon,
	template::{CLOSE, OPEN, Template},
};

/// Why a URL is not resolved (or only partly): a short code and the detail that tells what to do about it.
///
/// Codes: `unknown_variable` (a PHP variable of the URL has no value in the mapping file; the detail names it),
/// `too_many_candidates`, `relative_url` (the file of a relative URL depends on the URL of the page), `ambiguous_relative`,
/// `some_candidates_missing`, `empty`, and `other` for what none of these fits: it carries the state of the URL, and a
/// repository that has many of them has a reason that is not named yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
	pub code: &'static str,
	pub detail: String,
}

impl Reason {
	fn new(code: &'static str, detail: impl Into<String>) -> Self {
		Self {
			code,
			detail: detail.into(),
		}
	}
}

#[derive(Debug, Clone, Default)]
pub struct Src {
	pub raw: String,
	pub resolved: Option<String>,
	/// repository-relative path of the file the tag loads
	pub local_path: Option<String>,
	pub host: Option<String>,
	pub search_keys: Vec<String>,
	pub confidence: &'static str,
	/// the path relative to the web root (what `jsClasses[].path` is matched against)
	pub web_path: Option<String>,
	/// the URL points to this site
	pub own: bool,
	/// a remark about how the target was found (for `route_note`)
	pub note: Option<String>,
	/// `exists`, `missing`, `external` or `unresolved` (see docs/js-tags.md)
	pub target: &'static str,
	/// why `target` is `unresolved` or `partial`
	pub reason: Option<Reason>,
	/// when a variable has several candidate values: every combination, with its own result
	pub candidates: Vec<Candidate>,
}

#[derive(Debug, Clone)]
pub struct Candidate {
	pub resolved: Option<String>,
	pub local_path: Option<String>,
	pub target: &'static str,
}

/// `a/b/../c` -> `a/c`
fn normalize(path: &str) -> String {
	let mut parts: Vec<&str> = Vec::new();
	for part in path.split('/') {
		match part {
			"" | "." => {}
			".." => {
				parts.pop();
			}
			other => parts.push(other),
		}
	}
	parts.join("/")
}

fn is_file(cfg: &Config, rel: &str) -> bool {
	Path::new(&cfg.root).join(rel).is_file()
}

/// The PHP file that may produce a missing JS file: `x.js.php`, `x.php`, `x.js.tpl`.
fn dynamic_target(cfg: &Config, repo_rel: &str) -> Option<String> {
	let stem = repo_rel.strip_suffix(".js")?;
	[
		format!("{repo_rel}.php"),
		format!("{stem}.php"),
		format!("{repo_rel}.tpl"),
	]
	.into_iter()
	.find(|p| is_file(cfg, p))
}

fn dirname(path: &str) -> &str {
	path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Lower case, without the port.
fn normalize_host(host: &str) -> String {
	let host = host.to_ascii_lowercase();
	match host.rsplit_once(':') {
		Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
			name.to_owned()
		}
		_ => host,
	}
}

fn is_own_host(cfg: &Config, host: &str) -> bool {
	cfg
		.own_hosts
		.iter()
		.any(|h| host == h || host.ends_with(&format!(".{h}")))
}

/// The fixed pieces of `text` (split at the unknown parts `*`) that are long enough to be searched for.
fn keys_of(text: &str) -> Vec<String> {
	text
		.split('*')
		.filter(|f| f.trim_matches('/').len() >= 3)
		.map(str::to_owned)
		.collect()
}

enum Part {
	Lit(String),
	/// a variable with several candidate values: (its canonical name, the values).
	/// The same variable written twice takes the same value in both places.
	Choices(String, Vec<String>),
	/// a variable that has no value in the mapping file (its name)
	Unknown(String),
}

/// The most combinations of candidate values that are tried; above it the variables count as unknown.
const MAX_COMBINATIONS: usize = 32;

/// The fixed parts of the text as it is written in the source (every placeholder is a gap), without the scheme and the query.
/// The values of the variables are not put in: these are the strings that exist in the file, for `git log -S`.
fn source_keys(value: &str) -> Vec<String> {
	let mut star = String::new();
	let mut chars = value.chars();
	while let Some(c) = chars.next() {
		if c == OPEN {
			chars.by_ref().find(|&d| d == CLOSE);
			star.push('*');
		} else {
			star.push(c);
		}
	}
	let end = star.find(['?', '#']).unwrap_or(star.len());
	let cut = &star[..end];
	let rest = ["https://", "http://", "//"]
		.iter()
		.find_map(|scheme| cut.strip_prefix(scheme))
		.unwrap_or(cut);
	// `js/a.js` also finds the places where it was written `/js/a.js`
	keys_of(rest.strip_prefix('/').unwrap_or(rest))
}

/// One text for each way to pick a value of every variable (mixed-radix counting over `choices`).
fn expand(parts: &[Part], choices: &[(String, Vec<String>)], combinations: usize) -> Vec<String> {
	(0..combinations)
		.map(|mut n| {
			let picked: Vec<usize> = choices
				.iter()
				.map(|(_, values)| {
					let i = n % values.len();
					n /= values.len();
					i
				})
				.collect();
			let mut text = String::new();
			for part in parts {
				match part {
					Part::Lit(l) => text.push_str(l),
					Part::Unknown(_) => text.push('*'),
					Part::Choices(name, values) => {
						let at = choices.iter().position(|(n, _)| n == name).unwrap_or(0);
						text.push_str(&values[picked[at]]);
					}
				}
			}
			text
		})
		.collect()
}

/// Resolve the value of a `src` / `href` attribute (a text with placeholders).
#[must_use]
pub fn resolve(
	value: &str,
	tpl: &Template,
	cfg: &Config,
	vars: &HashMap<String, Vec<String>>,
	file_rel: &str,
) -> Src {
	let raw = tpl.restore(value);
	let mut parts: Vec<Part> = Vec::new();
	let mut lit = String::new();
	let mut chars = value.chars();
	while let Some(c) = chars.next() {
		if c != OPEN {
			lit.push(c);
			continue;
		}
		let index: String = chars.by_ref().take_while(|&d| d != CLOSE).collect();
		let name = index
			.parse::<usize>()
			.ok()
			.and_then(|i| tpl.vars.get(i))
			.map(|expr| canon(expr));
		let known = name.as_ref().and_then(|n| vars.get(n));
		match (name, known) {
			(_, Some(values)) if values.len() == 1 => lit.push_str(&values[0]),
			(Some(name), Some(values)) => {
				parts.push(Part::Lit(std::mem::take(&mut lit)));
				parts.push(Part::Choices(name, values.clone()));
			}
			(name, _) => {
				parts.push(Part::Lit(std::mem::take(&mut lit)));
				parts.push(Part::Unknown(name.unwrap_or_else(|| "?".to_owned())));
			}
		}
	}
	parts.push(Part::Lit(lit));
	// the query and the fragment are not part of the file: what is written after them (`?v=<?= $x ?>`) does not matter
	let cut = parts.iter().enumerate().find_map(|(i, part)| match part {
		Part::Lit(text) => text.find(['?', '#']).map(|at| (i, at)),
		_ => None,
	});
	if let Some((i, at)) = cut {
		parts.truncate(i + 1);
		if let Part::Lit(text) = &mut parts[i] {
			text.truncate(at);
		}
	}
	// the variables with candidates, each once, in the order they first appear
	let mut choices: Vec<(String, Vec<String>)> = Vec::new();
	for part in &parts {
		if let Part::Choices(name, values) = part
			&& !choices.iter().any(|(n, _)| n == name)
		{
			choices.push((name.clone(), values.clone()));
		}
	}
	let combinations = choices
		.iter()
		.map(|(_, values)| values.len())
		.fold(1_usize, usize::saturating_mul);
	let too_many = combinations > MAX_COMBINATIONS;
	if too_many {
		for part in &mut parts {
			if let Part::Choices(name, _) = part {
				let name = std::mem::take(name);
				*part = Part::Unknown(name);
			}
		}
		choices.clear();
	}
	let mut unknown_vars: Vec<String> = Vec::new();
	for part in &parts {
		if let Part::Unknown(name) = part
			&& !unknown_vars.contains(name)
		{
			unknown_vars.push(name.clone());
		}
	}
	let unknown = !unknown_vars.is_empty();
	let multi = !choices.is_empty();
	// the text with every variable that is not a single value written as `*`
	let star: String = parts
		.iter()
		.map(|p| match p {
			Part::Lit(l) => l.as_str(),
			_ => "*",
		})
		.collect();
	let keys = source_keys(value);
	if !multi {
		let mut single = resolve_url(&star, unknown, raw, cfg, file_rel);
		single.search_keys = keys;
		give_reason(&mut single, &unknown_vars, too_many);
		return single;
	}
	let combos = expand(&parts, &choices, combinations);
	// the record itself describes the form with `*` (its fixed parts are what `search_keys` need);
	// the candidates are what each combination resolves to
	let mut base = resolve_url(&star, true, raw.clone(), cfg, file_rel);
	let each: Vec<Src> = combos
		.iter()
		.map(|c| resolve_url(c, unknown, raw.clone(), cfg, file_rel))
		.collect();
	merge_candidates(&mut base, &each);
	base.search_keys = keys;
	base.local_path = each.iter().find_map(|s| s.local_path.clone());
	base.confidence = if unknown { "fuzzy" } else { "candidate" };
	give_reason(&mut base, &unknown_vars, too_many);
	base
}

/// The record of a URL with several candidate values: what each candidate resolves to, and what they say together.
fn merge_candidates(base: &mut Src, each: &[Src]) {
	base.candidates = each
		.iter()
		.map(|s| Candidate {
			resolved: s.resolved.clone(),
			local_path: s.local_path.clone(),
			target: s.target,
		})
		.collect();
	let first = each[0].target;
	base.target = if each.iter().all(|s| s.target == first) {
		first
	} else if each.iter().any(|s| s.target == "exists") {
		"partial"
	} else {
		"unresolved"
	};
	if base.target == "partial" {
		let gone: Vec<&str> = each
			.iter()
			.filter(|s| s.target != "exists")
			.filter_map(|s| s.resolved.as_deref())
			.collect();
		base.reason = Some(Reason::new("some_candidates_missing", gone.join(", ")));
	}
	if base.target == "unresolved" {
		base.reason = each.iter().find_map(|s| s.reason.clone());
	}
}

/// A reason for every `unresolved` that has none yet: the variables that have no value, or `other`.
fn give_reason(src: &mut Src, unknown_vars: &[String], too_many: bool) {
	if src.target != "unresolved" || src.reason.is_some() {
		return;
	}
	src.reason = Some(if too_many {
		Reason::new("too_many_candidates", unknown_vars.join(", "))
	} else if !unknown_vars.is_empty() {
		Reason::new("unknown_variable", unknown_vars.join(", "))
	} else {
		Reason::new(
			"other",
			format!(
				"raw: {}; resolved: {}; host: {}",
				src.raw,
				src.resolved.as_deref().unwrap_or("-"),
				src.host.as_deref().unwrap_or("-")
			),
		)
	});
}

/// A URL of this site: look for its file (`path` starts with `/`; `absolute` is the full URL if there was a host).
fn resolve_own(src: &mut Src, path: String, absolute: Option<String>, cfg: &Config) {
	src.own = true;
	// `/../a.js` cannot leave the web root
	let web = normalize(&path);
	let repo_rel = normalize(&format!("{}{web}", cfg.web_root));
	if !web.contains('*') {
		if is_file(cfg, &repo_rel) {
			src.local_path = Some(repo_rel);
		} else if let Some(php) = dynamic_target(cfg, &repo_rel) {
			// `x.js` that a RewriteRule serves from `x.php`
			src.note = Some(format!(
				"{repo_rel} does not exist; probably served by {php}"
			));
			src.local_path = Some(php);
			src.confidence = "candidate";
		}
	}
	src.resolved = Some(match (absolute, cfg.own_hosts.first()) {
		(Some(abs), _) => abs,
		(None, Some(h)) => format!("https://{h}{path}"),
		(None, None) => path,
	});
	src.target = match (src.local_path.is_some(), web.contains('*')) {
		(true, _) => "exists",
		(false, true) => "unresolved",
		(false, false) => "missing",
	};
	src.search_keys = keys_of(&web);
	src.web_path = Some(web);
}

/// A URL without a host and without a leading `/`: relative to the web root or to the file. Returns whether it is still fuzzy.
fn resolve_relative(src: &mut Src, rel: String, fuzzy: bool, cfg: &Config, file_rel: &str) -> bool {
	let from_web = normalize(&format!("{}{rel}", cfg.web_root));
	let from_file = normalize(&format!("{}/{rel}", dirname(file_rel)));
	// (file, remark): a missing `x.js` may be served from `x.php`, as for a URL with a leading `/`
	let mut found: Vec<(String, Option<String>)> = Vec::new();
	for path in [from_web, from_file] {
		if rel.contains('*') {
			break;
		}
		let entry = if is_file(cfg, &path) {
			Some((path, None))
		} else {
			dynamic_target(cfg, &path).map(|php| {
				let note = format!("{path} does not exist; probably served by {php}");
				(php, Some(note))
			})
		};
		if let Some(entry) = entry
			&& !found.iter().any(|(p, _)| *p == entry.0)
		{
			found.push(entry);
		}
	}
	src.search_keys = keys_of(&rel);
	src.own = true;
	if !rel.contains('*') && found.len() != 1 {
		// the directory of a relative URL is the one of the page that loads it, which is not known here
		src.reason = Some(if found.is_empty() {
			Reason::new("relative_url", rel.clone())
		} else {
			let list: Vec<&str> = found.iter().map(|(p, _)| p.as_str()).collect();
			Reason::new("ambiguous_relative", list.join(", "))
		});
	}
	let fuzzy = if let [(only, note)] = found.as_slice() {
		src.target = "exists";
		src.local_path = Some(only.clone());
		src.resolved = Some(only.clone());
		src.note.clone_from(note);
		src.confidence = "candidate";
		fuzzy
	} else {
		true
	};
	src.web_path = Some(rel);
	fuzzy
}

/// Resolve one URL text (the variables are already written in; an unknown part is `*`).
fn resolve_url(
	substituted: &str,
	mut fuzzy: bool,
	raw: String,
	cfg: &Config,
	file_rel: &str,
) -> Src {
	let mut src = Src {
		raw,
		confidence: "exact",
		target: "unresolved",
		..Src::default()
	};
	// the query and the fragment are not part of the file
	let end = substituted.find(['?', '#']).unwrap_or(substituted.len());
	let url = substituted[..end].trim().to_owned();
	if url.is_empty() {
		src.confidence = "fuzzy";
		src.reason = Some(Reason::new("empty", ""));
		return src;
	}
	let absolute = url
		.strip_prefix("//")
		.map(|r| format!("https://{r}"))
		.or_else(|| (url.starts_with("http://") || url.starts_with("https://")).then(|| url.clone()));
	if let Some(abs) = absolute {
		let after = abs.split_once("://").map_or("", |(_, r)| r);
		let (host, path) = after.split_once('/').map_or((after, ""), |(h, p)| (h, p));
		let host = normalize_host(host);
		let host = host.as_str();
		let own_path = format!("/{path}");
		let known_host = !host.contains('*');
		if known_host {
			src.host = Some(host.to_owned());
		} else {
			fuzzy = true;
		}
		if known_host && is_own_host(cfg, host) {
			resolve_own(&mut src, own_path, Some(abs), cfg);
		} else {
			src.target = if fuzzy { "unresolved" } else { "external" };
			src.web_path = Some(path.to_owned());
			src.search_keys = keys_of(after);
			src.resolved = Some(abs);
		}
	} else if url.starts_with('/') {
		resolve_own(&mut src, url, None, cfg);
	} else if url.starts_with('*') {
		fuzzy = true;
		src.search_keys = keys_of(&url);
		src.resolved = Some(url);
	} else {
		fuzzy = resolve_relative(&mut src, url, fuzzy, cfg, file_rel);
	}
	if fuzzy {
		src.confidence = "fuzzy";
	}
	src
}

/// The class of a tag by the rules of the mapping file: (class, name of the rule or the reason).
#[must_use]
pub fn classify(src: &Src, cfg: &Config) -> (String, String) {
	// a URL of this site written without a host has the host of the site
	let host = src.host.clone().or_else(|| {
		src
			.own
			.then(|| cfg.own_hosts.first().map(|h| normalize_host(h)))
			.flatten()
	});
	for rule in &cfg.rules {
		if rule.host.is_none() && rule.path.is_none() {
			continue;
		}
		let host_ok = rule.host.as_ref().is_none_or(|h| {
			let h = normalize_host(h);
			host
				.as_ref()
				.is_some_and(|sh| *sh == h || sh.ends_with(&format!(".{h}")))
		});
		let path_ok = rule.path.as_ref().is_none_or(|p| {
			src
				.web_path
				.as_ref()
				.is_some_and(|wp| wp.starts_with(p.trim_start_matches('/')))
		});
		if host_ok && path_ok {
			return (rule.class.clone(), rule.name.clone());
		}
	}
	if src.local_path.is_some() {
		("in-house".to_owned(), "local_path_exists".to_owned())
	} else if src.own && src.target == "missing" {
		("unknown".to_owned(), "local_file_not_found".to_owned())
	} else if src.own {
		("unknown".to_owned(), "unresolved_variable".to_owned())
	} else {
		("unknown".to_owned(), "no_rule".to_owned())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn cfg() -> Config {
		Config {
			root: "/nonexistent".to_owned(),
			web_root: "web/".to_owned(),
			own_hosts: vec!["www.example.jp".to_owned()],
			..Config::default()
		}
	}

	fn run(value: &str, vars: &[&str], known: &[(&str, &str)]) -> Src {
		let mut tpl = Template::default();
		tpl.vars = vars.iter().map(|s| (*s).to_owned()).collect();
		let map = known
			.iter()
			.map(|(k, v)| (canon(k), vec![(*v).to_owned()]))
			.collect();
		resolve(value, &tpl, &cfg(), &map, "web/page.tpl")
	}

	#[test]
	fn own_path_with_known_variable() {
		let s = run(
			"\u{1}0\u{2}js/a.js?v=1",
			&["$_root[url]"],
			&[("$_root['url']", "/")],
		);
		assert_eq!(s.web_path.as_deref(), Some("js/a.js"));
		assert_eq!(
			s.resolved.as_deref(),
			Some("https://www.example.jp/js/a.js")
		);
		assert_eq!(s.search_keys, ["js/a.js"]);
		assert!(s.own);
	}

	#[test]
	fn external_with_unknown_variable_is_fuzzy_with_keys() {
		let s = run("https://code.x.com/\u{1}0\u{2}/h.js", &["$v"], &[]);
		assert_eq!(s.host.as_deref(), Some("code.x.com"));
		assert_eq!(s.confidence, "fuzzy");
		assert_eq!(s.search_keys, ["code.x.com/", "/h.js"]);
	}

	#[test]
	fn several_candidates_are_all_tried() {
		let mut tpl = Template::default();
		tpl.vars = vec!["$v".to_owned()];
		let mut vars = HashMap::new();
		vars.insert(canon("$v"), vec!["1".to_owned(), "2".to_owned()]);
		let s = resolve(
			"/vendor/\u{1}0\u{2}/a.js",
			&tpl,
			&cfg(),
			&vars,
			"web/page.tpl",
		);
		assert_eq!(s.candidates.len(), 2);
		assert_eq!(
			s.candidates[1].resolved.as_deref(),
			Some("https://www.example.jp/vendor/2/a.js")
		);
		assert_eq!(s.search_keys, ["vendor/", "/a.js"]);
		assert_eq!(s.target, "missing");
	}

	#[test]
	fn search_keys_are_the_text_of_the_source_not_the_value_of_the_variable() {
		// `$_root['url']` is `/admin/`, but `admin/js/a.js` is not in the source
		let s = run(
			"\u{1}0\u{2}js/a.js",
			&["$_root[url]"],
			&[("$_root['url']", "/admin/")],
		);
		assert_eq!(s.search_keys, ["js/a.js"]);
		assert_eq!(s.web_path.as_deref(), Some("admin/js/a.js"));
	}

	#[test]
	fn host_is_compared_without_case_and_port() {
		let s = run("https://WWW.Example.JP:443/js/a.js", &[], &[]);
		assert!(s.own);
		assert_eq!(s.host.as_deref(), Some("www.example.jp"));
	}

	#[test]
	fn dot_segments_cannot_leave_the_web_root() {
		let s = run("/../a.js", &[], &[]);
		assert_eq!(s.web_path.as_deref(), Some("a.js"));
	}

	#[test]
	fn the_same_variable_takes_the_same_value_everywhere() {
		let mut tpl = Template::default();
		tpl.vars = vec!["$v".to_owned(), "$v".to_owned()];
		let mut vars = HashMap::new();
		vars.insert(canon("$v"), vec!["1".to_owned(), "2".to_owned()]);
		let s = resolve(
			"/js/\u{1}0\u{2}/\u{1}1\u{2}.js",
			&tpl,
			&cfg(),
			&vars,
			"web/page.tpl",
		);
		let resolved: Vec<_> = s
			.candidates
			.iter()
			.filter_map(|c| c.resolved.as_deref())
			.collect();
		assert_eq!(
			resolved,
			[
				"https://www.example.jp/js/1/1.js",
				"https://www.example.jp/js/2/2.js"
			]
		);
	}

	#[test]
	fn different_variables_are_combined() {
		let mut tpl = Template::default();
		tpl.vars = vec!["$a".to_owned(), "$b".to_owned()];
		let mut vars = HashMap::new();
		vars.insert(canon("$a"), vec!["x".to_owned(), "y".to_owned()]);
		vars.insert(canon("$b"), vec!["1".to_owned(), "2".to_owned()]);
		let s = resolve(
			"/\u{1}0\u{2}/\u{1}1\u{2}.js",
			&tpl,
			&cfg(),
			&vars,
			"web/p.tpl",
		);
		assert_eq!(s.candidates.len(), 4);
	}

	fn reason(src: &Src) -> (&'static str, String) {
		let r = src.reason.as_ref().expect("an unresolved URL has a reason");
		(r.code, r.detail.clone())
	}

	#[test]
	fn a_variable_without_a_value_is_named() {
		let s = run("https://code.x.com/\u{1}0\u{2}/h.js", &["$v['k']"], &[]);
		assert_eq!(s.target, "unresolved");
		assert_eq!(reason(&s), ("unknown_variable", "$v['k']".to_owned()));
	}

	#[test]
	fn a_variable_in_the_query_does_not_matter() {
		// `/js/a.js?v=<?= $x ?>`: the file is known, whatever `$x` is
		let s = run("/js/a.js?v=\u{1}0\u{2}", &["$x"], &[]);
		assert_eq!(s.target, "missing");
		assert!(s.reason.is_none());
		assert_eq!(s.confidence, "exact");
		// ... but a variable before the query does
		let s = run("/js/\u{1}0\u{2}.js?v=1", &["$x"], &[]);
		assert_eq!(reason(&s), ("unknown_variable", "$x".to_owned()));
	}

	#[test]
	fn a_relative_url_that_is_not_found_is_unresolved_not_missing() {
		let s = run("../js/x.js", &[], &[]);
		assert_eq!(s.target, "unresolved");
		assert_eq!(reason(&s), ("relative_url", "../js/x.js".to_owned()));
	}

	#[test]
	fn an_empty_url_and_the_rest_have_a_reason_too() {
		assert_eq!(reason(&run("?v=1", &[], &[])).0, "empty");
		// what no reason fits is `other`, never no reason
		let mut s = Src {
			raw: "x".to_owned(),
			target: "unresolved",
			..Src::default()
		};
		give_reason(&mut s, &[], false);
		assert_eq!(s.reason.as_ref().map(|r| r.code), Some("other"));
	}

	#[test]
	fn rules_match_host_and_path() {
		let mut c = cfg();
		c.rules = vec![crate::config::Rule {
			name: "hc".into(),
			class: "library".into(),
			host: Some("code.x.com".into()),
			path: None,
		}];
		let s = run("//code.x.com/h.js", &[], &[]);
		assert_eq!(classify(&s, &c), ("library".to_owned(), "hc".to_owned()));
	}
}
