//! `js-tags-scan --suggest`: what the tags found in a repository say about the js settings of the mapping file.
//!
//! The result has two parts: `settings` (keys that can be pasted into `.intelephense-inject.json`; a value that only a person
//! knows is `null`, which the settings reader skips) and `evidence` (for each key, the values with their counts and a few
//! places, so that a person can see why). Nothing here knows the name of a company's variable or directory: the candidates come
//! from the records (the arrays tags are pushed onto, the variables that have no value, the paths that are missing together)
//! and from a few generic directory names (`vendor`, `libs`, `sample`).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::{Config, Record};

/// Evidence keeps this many values for each key (the settings keep all of them).
const MAX_EVIDENCE: usize = 20;
/// ... and this many places for each value.
const MAX_PLACES: usize = 3;
/// Missing files under one prefix that no file exists under: from this many it looks like another system.
const MIN_MISSING_FOR_PROXY: usize = 2;
/// An array that this many tags are pushed onto is worth a setting.
const MIN_PUSHES_FOR_ARRAY: usize = 2;

/// Directory names (lowercase) of code that is not the product's own: `jsVendorPaths`.
const VENDOR_DIRS: [&str; 10] = [
	"vendor",
	"vendors",
	"lib",
	"libs",
	"third_party",
	"thirdparty",
	"3rdparty",
	"node_modules",
	"external",
	"bower_components",
];

/// Directory names (lowercase, start of the name) of templates and samples: `jsSamplePaths`.
const SAMPLE_PREFIXES: [&str; 4] = ["sample", "_sample", "demo", "example"];

#[derive(Default)]
struct Tally {
	count: usize,
	places: Vec<(String, usize)>,
}

impl Tally {
	fn add(&mut self, file: &str, line: usize) {
		self.count += 1;
		if self.places.len() < MAX_PLACES {
			self.places.push((file.to_owned(), line));
		}
	}

	fn evidence(&self, value: &str) -> Value {
		json!({
			"value": value,
			"count": self.count,
			"places": self.places.iter().map(|(f, l)| json!({"file": f, "line": l})).collect::<Vec<_>>(),
		})
	}
}

/// Values sorted by count (most first), then by name.
fn ranked(map: &BTreeMap<String, Tally>) -> Vec<(&String, &Tally)> {
	let mut items: Vec<_> = map.iter().collect();
	items.sort_by(|a, b| b.1.count.cmp(&a.1.count).then_with(|| a.0.cmp(b.0)));
	items
}

fn evidence_of(map: &BTreeMap<String, Tally>) -> Value {
	Value::Array(
		ranked(map)
			.into_iter()
			.take(MAX_EVIDENCE)
			.map(|(value, tally)| tally.evidence(value))
			.collect(),
	)
}

/// `.htaccess` files of the repository: (repository-relative path, whether it has a `RewriteRule`).
#[must_use]
pub fn find_htaccess(root: &str, files: &[String]) -> Vec<(String, bool)> {
	files
		.iter()
		.filter(|f| f.rsplit('/').next() == Some(".htaccess"))
		.map(|f| {
			let has_rule = std::fs::read_to_string(format!("{root}/{f}")).is_ok_and(|text| {
				text
					.lines()
					.any(|l| l.trim_start().starts_with("RewriteRule"))
			});
			(f.clone(), has_rule)
		})
		.collect()
}

/// The prefix of `path` (with a trailing slash) up to and including the first directory that `matches`; the file name is not one.
fn dir_prefix(path: &str, matches: impl Fn(&str) -> bool) -> Option<String> {
	let parts: Vec<&str> = path.split('/').collect();
	let dirs = parts.len().saturating_sub(1);
	let at = parts[..dirs]
		.iter()
		.position(|p| matches(&p.to_lowercase()))?;
	Some(format!("{}/", parts[..=at].join("/")))
}

/// Prefixes (one or two directories deep) of the paths that are missing, where no file that exists is under the prefix.
fn proxy_candidates(cfg: &Config, records: &[Record]) -> BTreeMap<String, Tally> {
	let mut exists: BTreeSet<String> = BTreeSet::new();
	let mut missing: Vec<(&str, &Record)> = Vec::new();
	for record in records.iter().filter(|r| r.site_scope == "product") {
		let Some(src) = &record.src else { continue };
		let Some(web) = src.web_path.as_deref() else {
			continue;
		};
		if src.target == "exists" {
			exists.insert(web.to_owned());
		} else if src.target == "missing" && src.own {
			missing.push((web, record));
		}
	}
	let under = |prefix: &str| exists.iter().any(|p| p.starts_with(prefix));
	let known = |prefix: &str| {
		cfg
			.proxy_prefixes
			.iter()
			.any(|p| prefix.starts_with(&format!("{}/", p.trim_end_matches('/'))))
	};
	let mut found: BTreeMap<String, Tally> = BTreeMap::new();
	for depth in 1..=2 {
		let mut level: BTreeMap<String, Tally> = BTreeMap::new();
		for (web, record) in &missing {
			let parts: Vec<&str> = web.split('/').collect();
			if parts.len() <= depth {
				continue;
			}
			let prefix = format!("{}/", parts[..depth].join("/"));
			// a shallower prefix that was taken already covers this one
			if known(&prefix) || found.keys().any(|f| prefix.starts_with(f.as_str())) {
				continue;
			}
			level
				.entry(prefix)
				.or_default()
				.add(&record.file, record.line);
		}
		for (prefix, tally) in level {
			if tally.count >= MIN_MISSING_FOR_PROXY && !under(&prefix) {
				found.insert(prefix, tally);
			}
		}
	}
	found
}

/// What one kind of suggestion adds: the `settings` value (all of them) and the `evidence` (the top ones).
type Found = Option<(Value, Value)>;

fn found_list(map: &BTreeMap<String, Tally>) -> Found {
	(!map.is_empty()).then(|| {
		(
			json!(ranked(map).iter().map(|(v, _)| v).collect::<Vec<_>>()),
			evidence_of(map),
		)
	})
}

fn product(records: &[Record]) -> impl Iterator<Item = &Record> {
	records.iter().filter(|r| r.site_scope == "product")
}

/// The arrays that tags are pushed onto and that `jsPushArrays` does not name.
fn push_arrays(cfg: &Config, records: &[Record]) -> Found {
	let mut arrays: BTreeMap<String, Tally> = BTreeMap::new();
	for record in product(records) {
		if let Some(target) = &record.push_target
			&& !cfg.push_arrays.contains(target)
		{
			arrays
				.entry(target.clone())
				.or_default()
				.add(&record.file, record.line);
		}
	}
	arrays.retain(|_, t| t.count >= MIN_PUSHES_FOR_ARRAY);
	found_list(&arrays)
}

/// The variables of a URL that have no value (`null`: only a person knows it).
fn unknown_vars(records: &[Record]) -> Found {
	let mut vars: BTreeMap<String, Tally> = BTreeMap::new();
	for record in product(records) {
		if let Some(reason) = &record.target_reason
			&& reason.code == "unknown_variable"
		{
			// a call that nothing answers for (`Finder::path('x')`) is not a variable: see `unresolved_calls`
			for name in reason.detail.split(", ").filter(|n| n.starts_with('$')) {
				vars
					.entry(name.to_owned())
					.or_default()
					.add(&record.file, record.line);
			}
		}
	}
	(!vars.is_empty()).then(|| {
		let map: serde_json::Map<String, Value> = ranked(&vars)
			.iter()
			.map(|(name, _)| ((*name).clone(), Value::Null))
			.collect();
		(Value::Object(map), evidence_of(&vars))
	})
}

/// The calls in a URL that nothing answers for, by the name of the function (`wrappers` of the mapping file may know it).
fn unresolved_calls(records: &[Record]) -> Option<Value> {
	let mut calls: BTreeMap<String, Tally> = BTreeMap::new();
	for record in product(records) {
		if let Some(reason) = &record.target_reason
			&& reason.code == "unknown_variable"
		{
			for name in reason.detail.split(", ").filter(|n| !n.starts_with('$')) {
				let function = name.split('(').next().unwrap_or(name);
				if !function.is_empty() {
					calls
						.entry(function.to_owned())
						.or_default()
						.add(&record.file, record.line);
				}
			}
		}
	}
	(!calls.is_empty()).then(|| evidence_of(&calls))
}

/// Directories by name: `matches` takes the lowercase name of a directory; `known` says the settings have the path already.
fn dirs_by_name(
	cfg: &Config,
	records: &[Record],
	matches: impl Fn(&str) -> bool,
	known: impl Fn(&str) -> bool,
) -> Found {
	let mut dirs: BTreeMap<String, Tally> = BTreeMap::new();
	for record in records {
		if known(&record.file) || cfg.is_vendor(&record.file) || cfg.is_sample(&record.file) {
			continue;
		}
		if let Some(prefix) = dir_prefix(&record.file, &matches) {
			dirs
				.entry(prefix)
				.or_default()
				.add(&record.file, record.line);
		}
	}
	found_list(&dirs)
}

/// `.htaccess` files with rewrite rules that the settings do not read. The setting replaces the default, so it lists all.
fn unread_htaccess(cfg: &Config, htaccess: &[(String, bool)]) -> Found {
	let read: Vec<String> = cfg.raw.get("jsHtaccess").map_or_else(
		|| vec![format!("{}.htaccess", cfg.web_root)],
		|listed| {
			listed
				.as_array()
				.into_iter()
				.flatten()
				.filter_map(|v| v.as_str().map(str::to_owned))
				.collect()
		},
	);
	let unread: Vec<&String> = htaccess
		.iter()
		.filter(|(path, has_rule)| *has_rule && !read.contains(path))
		.map(|(path, _)| path)
		.collect();
	if unread.is_empty() {
		return None;
	}
	let mut all = read;
	all.extend(unread.iter().map(|p| (*p).clone()));
	Some((
		json!(all),
		json!(
			unread
				.iter()
				.map(|p| json!({"value": p, "has_rewrite_rule": true}))
				.collect::<Vec<_>>()
		),
	))
}

/// The hosts that no rule of `jsClasses` names: a rule without a `class` (`null`) for a person to fill in.
fn unclassified_hosts(records: &[Record]) -> Found {
	let mut hosts: BTreeMap<String, Tally> = BTreeMap::new();
	for record in product(records) {
		if let Some(src) = &record.src
			&& src.target == "external"
			&& record.class == "unknown"
			&& let Some(host) = &src.host
		{
			hosts
				.entry(host.clone())
				.or_default()
				.add(&record.file, record.line);
		}
	}
	(!hosts.is_empty()).then(|| {
		let rules: Vec<Value> = ranked(&hosts)
			.iter()
			.map(|(host, _)| json!({"name": host, "host": host, "class": null}))
			.collect();
		(Value::Array(rules), evidence_of(&hosts))
	})
}

/// The suggestions for a repository (see the module doc). `htaccess` is `find_htaccess`.
#[must_use]
pub fn suggest(cfg: &Config, records: &[Record], htaccess: &[(String, bool)]) -> Value {
	let proxy = proxy_candidates(cfg, records);
	let suggestions = [
		("jsPushArrays", push_arrays(cfg, records)),
		("jsVars", unknown_vars(records)),
		("jsProxyPrefixes", found_list(&proxy)),
		(
			"jsVendorPaths",
			dirs_by_name(
				cfg,
				records,
				|name| VENDOR_DIRS.contains(&name),
				|path| cfg.is_vendor(path),
			),
		),
		(
			"jsSamplePaths",
			dirs_by_name(
				cfg,
				records,
				|name| SAMPLE_PREFIXES.iter().any(|p| name.starts_with(p)),
				|path| cfg.is_sample(path),
			),
		),
		("jsHtaccess", unread_htaccess(cfg, htaccess)),
		("jsClasses", unclassified_hosts(records)),
	];
	let mut settings = serde_json::Map::new();
	let mut evidence = serde_json::Map::new();
	for (key, found) in suggestions {
		if let Some((value, why)) = found {
			settings.insert(key.into(), value);
			evidence.insert(key.into(), why);
		}
	}
	if let Some(calls) = unresolved_calls(records) {
		evidence.insert("unresolved_calls".into(), calls);
	}
	// how the tags of the product stand now: a person sees whether the settings are worth the trouble
	let mut summary: BTreeMap<&str, usize> = BTreeMap::new();
	for record in product(records) {
		*summary.entry(record.target_status).or_default() += 1;
	}
	json!({
		"settings": settings,
		"evidence": evidence,
		"product_targets": summary,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::scan_source;

	fn cfg(settings: &Value) -> Config {
		Config::from_json("/nonexistent", settings)
	}

	fn scan(cfg: &Config, files: &[(&str, &str)]) -> Vec<Record> {
		files
			.iter()
			.flat_map(|(rel, src)| scan_source(cfg, rel, src))
			.collect()
	}

	#[test]
	fn arrays_that_tags_are_pushed_onto_are_suggested_unless_named() {
		let files = [(
			"a.php",
			"<?php\n$h['js'][] = '<script src=\"/a.js\"></script>';\n$h['js'][] = '<script src=\"/b.js\"></script>';\n$one['x'][] = '<script src=\"/c.js\"></script>';\n",
		)];
		let c = cfg(&json!({}));
		let out = suggest(&c, &scan(&c, &files), &[]);
		assert_eq!(out["settings"]["jsPushArrays"], json!(["$h['js']"]));
		assert_eq!(out["evidence"]["jsPushArrays"][0]["count"], 2);

		let named = cfg(&json!({"jsPushArrays": ["$h['js']"]}));
		let out = suggest(&named, &scan(&named, &files), &[]);
		assert!(out["settings"].get("jsPushArrays").is_none());
	}

	#[test]
	fn variables_without_a_value_are_suggested_with_a_null_the_reader_skips() {
		let files = [(
			"a.tpl",
			"<script src=\"<?= $_u['cdn'] ?>a.js\"></script>\n<script src=\"<?= $_u['cdn'] ?>b.js\"></script>\n",
		)];
		let c = cfg(&json!({}));
		let out = suggest(&c, &scan(&c, &files), &[]);
		let vars = &out["settings"]["jsVars"];
		assert!(vars["$_u['cdn']"].is_null(), "{out}");
		assert_eq!(out["evidence"]["jsVars"][0]["count"], 2);
		// pasted as it is, the settings reader skips the null
		let pasted = cfg(&json!({"jsVars": vars}));
		assert!(pasted.vars.is_empty());
	}

	#[test]
	fn a_call_in_a_url_is_not_a_variable() {
		let files = [(
			"a.tpl",
			"<link rel=\"stylesheet\" href=\"<?= Finder::path('/x/page.css') ?>\">\n<script src=\"<?= Finder::path('/x/a.js') ?>\"></script>\n",
		)];
		let c = cfg(&json!({}));
		let out = suggest(&c, &scan(&c, &files), &[]);
		assert!(out["settings"].get("jsVars").is_none(), "{out}");
		assert_eq!(
			out["evidence"]["unresolved_calls"][0]["value"], "Finder::path",
			"{out}"
		);
	}

	#[test]
	fn missing_files_under_a_directory_with_no_file_are_a_proxy_candidate() {
		let c = Config {
			root: "/nonexistent".to_owned(),
			own_hosts: vec!["www.example.jp".to_owned()],
			..Config::default()
		};
		let files = [(
			"a.tpl",
			"<script src=\"/blog/a.js\"></script>\n<script src=\"/blog/b.js\"></script>\n<script src=\"/one/c.js\"></script>\n",
		)];
		let out = suggest(&c, &scan(&c, &files), &[]);
		assert_eq!(
			out["settings"]["jsProxyPrefixes"],
			json!(["blog/"]),
			"{out}"
		);

		let known = Config {
			proxy_prefixes: vec!["blog/".to_owned()],
			..c
		};
		let out = suggest(&known, &scan(&known, &files), &[]);
		assert!(out["settings"].get("jsProxyPrefixes").is_none(), "{out}");
	}

	#[test]
	fn directories_are_suggested_by_name_unless_the_settings_have_them() {
		let tag = "<script src=\"https://x.example/a.js\"></script>\n";
		let files = [
			("app/libs/a.tpl", tag),
			("app/libs/b.tpl", tag),
			("app/_sample/c.tpl", tag),
			("app/pages/d.tpl", tag),
		];
		let c = cfg(&json!({}));
		let out = suggest(&c, &scan(&c, &files), &[]);
		assert_eq!(out["settings"]["jsVendorPaths"], json!(["app/libs/"]));
		assert_eq!(out["settings"]["jsSamplePaths"], json!(["app/_sample/"]));

		let named = cfg(&json!({"jsVendorPaths": ["app/libs"], "jsSamplePaths": ["app/_sample"]}));
		let out = suggest(&named, &scan(&named, &files), &[]);
		assert!(out["settings"].get("jsVendorPaths").is_none());
		assert!(out["settings"].get("jsSamplePaths").is_none());
	}

	#[test]
	fn htaccess_files_with_rules_that_are_not_read_are_listed_with_the_ones_that_are() {
		let c = cfg(&json!({"jsWebRoot": "web/"}));
		let found = vec![
			("web/.htaccess".to_owned(), true),
			("web/blog/.htaccess".to_owned(), true),
			("web/old/.htaccess".to_owned(), false),
		];
		let out = suggest(&c, &[], &found);
		assert_eq!(
			out["settings"]["jsHtaccess"],
			json!(["web/.htaccess", "web/blog/.htaccess"])
		);
	}

	#[test]
	fn hosts_without_a_class_are_listed_as_rules_without_one() {
		let c =
			cfg(&json!({"jsClasses": [{"name": "cdn", "host": "cdn.example", "class": "library"}]}));
		let files = [(
			"a.tpl",
			"<script src=\"https://cdn.example/a.js\"></script>\n<script src=\"https://ad.example/b.js\"></script>\n",
		)];
		let out = suggest(&c, &scan(&c, &files), &[]);
		assert_eq!(
			out["settings"]["jsClasses"],
			json!([{"name": "ad.example", "host": "ad.example", "class": null}])
		);
		// a rule without a class is skipped by the reader
		let pasted = cfg(&json!({"jsClasses": out["settings"]["jsClasses"]}));
		assert!(pasted.rules.is_empty());
	}
}
