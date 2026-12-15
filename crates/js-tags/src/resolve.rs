//! Where a `src` / `href` points to, and which class (in-house, library, third-party) it belongs to.

use std::{collections::HashMap, path::Path};

use crate::{
	Config, canon,
	template::{CLOSE, OPEN, Template},
};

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
	Choices(Vec<String>),
	Unknown,
}

/// The most combinations of candidate values that are tried; above it the variables count as unknown.
const MAX_COMBINATIONS: usize = 32;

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
		let known = index
			.parse::<usize>()
			.ok()
			.and_then(|i| tpl.vars.get(i))
			.and_then(|expr| vars.get(&canon(expr)));
		match known {
			Some(values) if values.len() == 1 => lit.push_str(&values[0]),
			Some(values) => {
				parts.push(Part::Lit(std::mem::take(&mut lit)));
				parts.push(Part::Choices(values.clone()));
			}
			None => {
				parts.push(Part::Lit(std::mem::take(&mut lit)));
				parts.push(Part::Unknown);
			}
		}
	}
	parts.push(Part::Lit(lit));
	let combinations: usize = parts
		.iter()
		.map(|p| if let Part::Choices(v) = p { v.len() } else { 1 })
		.product();
	if combinations > MAX_COMBINATIONS {
		for part in &mut parts {
			if matches!(part, Part::Choices(_)) {
				*part = Part::Unknown;
			}
		}
	}
	let unknown = parts.iter().any(|p| matches!(p, Part::Unknown));
	let multi = parts.iter().any(|p| matches!(p, Part::Choices(_)));
	// the text with every variable that is not a single value written as `*`
	let star: String = parts
		.iter()
		.map(|p| match p {
			Part::Lit(l) => l.as_str(),
			_ => "*",
		})
		.collect();
	if !multi {
		return resolve_url(&star, unknown, raw, cfg, file_rel);
	}
	let mut combos = vec![String::new()];
	for part in &parts {
		combos = match part {
			Part::Lit(l) => combos.into_iter().map(|c| c + l).collect(),
			Part::Unknown => combos.into_iter().map(|c| c + "*").collect(),
			Part::Choices(values) => combos
				.iter()
				.flat_map(|c| values.iter().map(move |v| format!("{c}{v}")))
				.collect(),
		};
	}
	// the record itself describes the form with `*` (its fixed parts are what `search_keys` need);
	// the candidates are what each combination resolves to
	let mut base = resolve_url(&star, true, raw.clone(), cfg, file_rel);
	let each: Vec<Src> = combos
		.iter()
		.map(|c| resolve_url(c, unknown, raw.clone(), cfg, file_rel))
		.collect();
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
	base.local_path = each.iter().find_map(|s| s.local_path.clone());
	base.confidence = if unknown { "fuzzy" } else { "candidate" };
	base
}

/// A URL of this site: look for its file (`path` starts with `/`; `absolute` is the full URL if there was a host).
fn resolve_own(src: &mut Src, path: String, absolute: Option<String>, cfg: &Config) {
	src.own = true;
	let web = path.trim_start_matches('/').to_owned();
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
	let mut found: Vec<String> = Vec::new();
	for path in [from_web, from_file] {
		if !rel.contains('*') && is_file(cfg, &path) && !found.contains(&path) {
			found.push(path);
		}
	}
	src.search_keys = keys_of(&rel);
	if found.is_empty() && !rel.contains('*') && !fuzzy {
		src.target = "missing";
	}
	src.own = true;
	let fuzzy = if let [only] = found.as_slice() {
		src.target = "exists";
		src.local_path = Some(only.clone());
		src.resolved = Some(only.clone());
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
		return src;
	}
	let absolute = url
		.strip_prefix("//")
		.map(|r| format!("https://{r}"))
		.or_else(|| (url.starts_with("http://") || url.starts_with("https://")).then(|| url.clone()));
	if let Some(abs) = absolute {
		let after = abs.split_once("://").map_or("", |(_, r)| r);
		let (host, path) = after.split_once('/').map_or((after, ""), |(h, p)| (h, p));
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
	for rule in &cfg.rules {
		if rule.host.is_none() && rule.path.is_none() {
			continue;
		}
		let host_ok = rule.host.as_ref().is_none_or(|h| {
			src
				.host
				.as_ref()
				.is_some_and(|sh| sh == h || sh.ends_with(&format!(".{h}")))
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
