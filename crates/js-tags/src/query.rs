//! The questions a daemon answers about the tags of a repository, as JSON: the tags of a file, who loads a script, the scripts of
//! a page. They read the files through a `Store` and the include graph through an `Index`.

use std::{
	collections::{BTreeSet, HashMap},
	path::Path,
};

use include_index::Index;
use serde_json::{Value, json};

use crate::{HelperIndex, PageCache, Printer, ReachCache, Record, Store};

/// How many entry points are listed for a script.
const MAX_PAGES: usize = 30;

/// Fills in what a record knows only through the other files.
///
/// The pages its file belongs to (`reach`), the tags of the helpers it calls, and the templates that print the array it is
/// pushed onto (`emitted_by`).
///
/// A template prints an array in the pages that include it: the printers of a record are the loops over its array in the templates
/// that the pages its file belongs to include. Different pages may have different printers (a header for each kind of page).
pub struct Annotator<'a> {
	store: &'a Store,
	helpers: HelperIndex,
	reach: ReachCache<'a>,
	/// for an array: the templates that print it, each with the pages that include it (computed once, upwards from the template)
	printers: HashMap<String, Vec<(Printer, BTreeSet<String>)>>,
}

/// How many printers a record lists.
const MAX_PRINTERS: usize = 5;

impl<'a> Annotator<'a> {
	#[must_use]
	pub fn new(store: &'a Store, index: &'a Index, helpers: HelperIndex) -> Self {
		Self {
			store,
			helpers,
			reach: ReachCache::new(index),
			printers: HashMap::new(),
		}
	}

	/// The templates that print an array and the pages each of them is in. The files have to have been read (a daemon reads them all).
	fn printers_of(&mut self, array: &str) -> &[(Printer, BTreeSet<String>)] {
		if !self.printers.contains_key(array) {
			let mut found: Vec<(Printer, BTreeSet<String>)> = Vec::new();
			for (file, scan) in self.store.snapshot() {
				for reader in scan.readers.iter().filter(|r| r.array == array) {
					let pages = self.reach.entries(&file);
					found.push((
						Printer {
							file: file.clone(),
							line: reader.line,
						},
						pages,
					));
				}
			}
			found.sort_by(|a, b| (&a.0.file, a.0.line).cmp(&(&b.0.file, b.0.line)));
			self.printers.insert(array.to_owned(), found);
		}
		&self.printers[array]
	}

	/// The records of one file (`rel`): tie in the pages, the helpers and the printers.
	pub fn annotate(&mut self, rel: &str, records: &mut [Record]) {
		if records.is_empty() {
			return;
		}
		let reach = self.reach.reach(rel);
		// nothing is known to include the file: it is its own page
		let entries: BTreeSet<String> = if reach.pages == 0 {
			BTreeSet::from([rel.to_owned()])
		} else {
			self.reach.entries(rel)
		};
		self.helpers.link(records);
		for record in records {
			record.reach = Some(reach.clone());
			let Some(array) = record.push_target.clone() else {
				continue;
			};
			record.emitted_by = self
				.printers_of(&array)
				.iter()
				.filter(|(_, pages)| pages.intersection(&entries).next().is_some())
				.map(|(printer, _)| printer.clone())
				.take(MAX_PRINTERS)
				.collect();
		}
	}
}

/// The tags of one repository-relative file, as the records of docs/js-tags.md, each with the pages the file belongs to.
#[must_use]
pub fn file_tags(store: &Store, index: &Index, rel: &str) -> Value {
	let scan = store.get(rel);
	let mut records = scan.records.clone();
	let helpers = if records.iter().any(|r| HelperIndex::called(r).is_some()) {
		// a call of a helper function is tied to the tags the function writes, which may be in any file
		let snapshot = store.snapshot();
		HelperIndex::from_scans(snapshot.iter().map(|(_, scan)| &**scan))
	} else {
		HelperIndex::default()
	};
	Annotator::new(store, index, helpers).annotate(rel, &mut records);
	let mut last_line = 0;
	let mut ordinal = 0;
	let tags: Vec<Value> = records
		.into_iter()
		.map(|record| {
			ordinal = if record.line == last_line {
				ordinal + 1
			} else {
				0
			};
			last_line = record.line;
			record.to_json(ordinal)
		})
		.collect();
	json!({"file": rel, "tags": tags})
}

fn is_javascript(path: &str) -> bool {
	Path::new(path)
		.extension()
		.is_some_and(|e| e.eq_ignore_ascii_case("js"))
}

/// The places that load a script: the JSON of each, the files they are in, and the note of the first tag that says how the URL
/// was resolved (`x.js` served from `x.php`).
struct Loaders {
	places: Vec<Value>,
	files: BTreeSet<String>,
	note: Option<String>,
}

/// Who loads a repository-relative script: the tags that point to it (`<script src>`, also those PHP pushes onto an array) and
/// the PHP includes that put it into an inline script. `files` are the repository-relative files to look in.
fn find_loaders(store: &Store, index: &Index, files: &[String], script: &str) -> Loaders {
	let root = &store.cfg().root;
	let web_root = &store.cfg().web_root;
	let mut found = Loaders {
		places: Vec::new(),
		files: BTreeSet::new(),
		note: None,
	};
	for rel in files {
		for record in &store.get(rel).records {
			// a tag points to the script by its file, or, when the file is missing or is served from another (`x.js` from
			// `x.php`), by the URL of the script
			let points_to_it = record.src.as_ref().is_some_and(|src| {
				src.local_path.as_deref() == Some(script)
					|| (src.own
						&& src
							.web_path
							.as_ref()
							.is_some_and(|web| format!("{web_root}{web}") == script))
			});
			if points_to_it {
				if found.note.is_none() {
					found.note.clone_from(&record.route_note);
				}
				found.files.insert(rel.clone());
				found.places.push(json!({
					"file": rel, "line": record.line, "route": record.route, "kind": record.kind,
					"site_scope": record.site_scope, "class": record.class,
				}));
			}
		}
	}
	// `<script><?php include 'x.js'; ?></script>`: the file is part of the page through an include statement
	for included in index.includers_of(&format!("{root}/{script}")) {
		let rel = included
			.src
			.strip_prefix(&format!("{root}/"))
			.unwrap_or(&included.src);
		found.files.insert(rel.to_owned());
		found.places.push(json!({
			"file": rel, "line": included.inc.line + 1, "route": "php_include", "kind": "script",
			"label": included.label.as_str(),
		}));
	}
	found
}

/// What `find_tags` looks for.
#[derive(Debug, Clone)]
pub struct Find {
	/// a host (`taboola.com`), a global (`_taboola`), a path or any text: matched without case against the URLs, the hosts, the search keys
	/// of the tags and what the inline scripts say (`jsfacts`)
	pub query: String,
	/// `product` (the default), `sample`, `vendor` or `any`
	pub scope: Option<String>,
	/// `in-house`, `library`, `third-party` or `unknown`
	pub class: Option<String>,
	/// how many matches are listed (the count and the files are of all of them)
	pub limit: usize,
}

/// The values of a record that a person looks for a tag by, with the name of each.
fn findable(record: &Record) -> Vec<(&'static str, String)> {
	let mut values: Vec<(&'static str, String)> = Vec::new();
	if let Some(src) = &record.src {
		values.push(("url", src.resolved.clone().unwrap_or_default()));
		values.push(("raw", src.raw.clone()));
		if let Some(host) = &src.host {
			values.push(("host", host.clone()));
		}
		values.extend(src.search_keys.iter().map(|k| ("key", k.clone())));
	}
	if let Some(inline) = &record.inline {
		values.extend(inline.facts.urls.iter().map(|v| ("inline_url", v.clone())));
		values.extend(
			inline
				.facts
				.hosts
				.iter()
				.map(|v| ("inline_host", v.clone())),
		);
		values.extend(inline.facts.globals.iter().map(|v| ("global", v.clone())));
		values.extend(inline.facts.calls.iter().map(|v| ("call", v.clone())));
	}
	values.retain(|(_, v)| !v.is_empty());
	values
}

/// Where the tags of a host or a global are: every tag whose URL, host, search key or inline script has `query` in it, with what matched.
///
/// The files are grouped, and the matches (up to `limit`) are listed. Needs every file to have been read (the daemon does it).
#[must_use]
pub fn find_tags(store: &Store, index: &Index, find: &Find) -> Value {
	let needle = find.query.to_lowercase();
	let scope = find.scope.as_deref().unwrap_or("product");
	let mut snapshot = store.snapshot();
	snapshot.sort_by(|a, b| a.0.cmp(&b.0));
	let mut reach = ReachCache::new(index);
	let mut matches: Vec<Value> = Vec::new();
	let mut per_file: Vec<(String, usize)> = Vec::new();
	let mut total = 0usize;
	for (rel, scan) in &snapshot {
		let mut in_file = 0usize;
		for record in &scan.records {
			if (scope != "any" && record.site_scope != scope)
				|| find.class.as_deref().is_some_and(|c| record.class != c)
			{
				continue;
			}
			let mut seen: Vec<(&'static str, String)> = Vec::new();
			for (field, value) in findable(record) {
				if !needle.is_empty()
					&& value.to_lowercase().contains(&needle)
					&& !seen.iter().any(|(f, v)| *f == field && *v == value)
				{
					seen.push((field, value));
				}
			}
			if seen.is_empty() {
				continue;
			}
			total += 1;
			in_file += 1;
			if matches.len() < find.limit {
				let pages = reach.reach(rel);
				// `reach` lists ten pages; a match lists up to `MAX_PAGES`, which is all of them for most tags
				let entries: Vec<String> = if pages.pages > pages.entries.len() {
					reach.entries(rel).into_iter().take(MAX_PAGES).collect()
				} else {
					pages.entries.clone()
				};
				matches.push(json!({
					"file": rel, "line": record.line, "route": record.route, "site_scope": record.site_scope,
					"class": record.class, "class_reason": record.class_reason, "target_status": record.target_status,
					"matched": seen.iter().take(4).map(|(f, v)| json!({"field": f, "value": v})).collect::<Vec<_>>(),
					"search_keys": record.inline.as_ref().map(crate::Inline::search_keys).or_else(|| record.src.as_ref().map(|s| s.search_keys.clone())),
					"inline_bytes": record.inline.as_ref().map(|i| i.bytes),
					"reach": {"pages": pages.pages, "fuzzy_pages": pages.fuzzy_pages, "entries": entries},
				}));
			}
		}
		if in_file > 0 {
			per_file.push((rel.clone(), in_file));
		}
	}
	per_file.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
	json!({
		"query": find.query, "scope": scope, "class": find.class,
		"count": total, "files": per_file.len(),
		"by_file": per_file.iter().take(find.limit).map(|(f, n)| json!({"file": f, "count": n})).collect::<Vec<_>>(),
		"matches": matches,
		"truncated": total > matches.len(),
	})
}

/// What `pages_of` lists.
#[derive(Debug, Clone)]
pub struct PagesOf {
	/// only the pages whose path has this text in it (without case)
	pub contains: Option<String>,
	/// only the pages whose path starts with this text
	pub prefix: Option<String>,
	/// the `next_cursor` of the last answer: the pages that sort after it
	pub cursor: Option<String>,
	/// how many pages are listed
	pub limit: usize,
	/// list the pages that are reached only through includes with variables, instead of those reached through exact and candidate edges
	pub fuzzy: bool,
}

/// Every page (entry point) of a repository-relative file, sorted by path, not only the first ten.
///
/// The cursor is the path of the last page of the answer before: the list is the same whatever changes between two questions.
#[must_use]
pub fn pages_of(index: &Index, rel: &str, find: &PagesOf) -> Value {
	let (strong, fuzzy_only) = ReachCache::new(index).split_entries(rel);
	let (exact_count, fuzzy_count) = (strong.len(), fuzzy_only.len());
	let wanted = if find.fuzzy { fuzzy_only } else { strong };
	let contains = find.contains.as_deref().map(str::to_lowercase);
	let matching: Vec<&String> = wanted
		.iter()
		.filter(|p| {
			find.prefix.as_deref().is_none_or(|x| p.starts_with(x))
				&& contains
					.as_deref()
					.is_none_or(|c| p.to_lowercase().contains(c))
		})
		.collect();
	let after: Vec<&String> = matching
		.iter()
		.copied()
		.filter(|p| find.cursor.as_deref().is_none_or(|c| p.as_str() > c))
		.collect();
	let listed: Vec<&String> = after.iter().copied().take(find.limit).collect();
	let next_cursor = (after.len() > listed.len())
		.then(|| listed.last().map(|p| (*p).clone()))
		.flatten();
	json!({
		"file": rel, "fuzzy": find.fuzzy, "pages": exact_count, "fuzzy_pages": fuzzy_count,
		"matching": matching.len(), "remaining": after.len() - listed.len(),
		"entries": listed, "next_cursor": next_cursor,
	})
}

/// Who loads a repository-relative script, and the pages those places belong to.
#[must_use]
pub fn who_loads(store: &Store, index: &Index, files: &[String], script: &str) -> Value {
	let root = &store.cfg().root;
	let loaders = find_loaders(store, index, files, script);
	let mut reach = ReachCache::new(index);
	let mut entries: BTreeSet<String> = BTreeSet::new();
	for file in &loaders.files {
		entries.extend(reach.entries(file));
	}
	json!({
		"script": script,
		"exists": Path::new(&format!("{root}/{script}")).is_file(),
		"note": loaders.note,
		"loaders": loaders.places,
		"pages": {"count": entries.len(), "entries": entries.iter().take(MAX_PAGES).collect::<Vec<_>>()},
	})
}

/// The entry points (pages) a repository-relative file belongs to.
///
/// Those above a template or PHP file, and, for a script, those of the files that load it. A file that nothing includes is its
/// own entry point. `files` are the files to look in for a script.
#[must_use]
pub fn entries_of(store: &Store, index: &Index, files: &[String], rel: &str) -> Vec<String> {
	let sources: BTreeSet<String> = if is_javascript(rel) {
		find_loaders(store, index, files, rel).files
	} else {
		BTreeSet::from([rel.to_owned()])
	};
	let mut reach = ReachCache::new(index);
	let mut entries = BTreeSet::new();
	for source in sources {
		if reach.reach(&source).pages == 0 {
			entries.insert(source.clone());
		}
		entries.extend(reach.entries(&source));
	}
	entries.into_iter().take(MAX_PAGES).collect()
}

/// The scripts of one page (see `PageCache::page_set`).
#[must_use]
pub fn page_scripts(store: &Store, index: &Index, entry: &str) -> Value {
	let set = PageCache::new(index, store).page_set(entry);
	json!({
		"entry": set.entry, "scripts": set.scripts, "templates": set.templates,
		"files": set.files, "members": set.members, "fuzzy_skipped": set.fuzzy_skipped,
	})
}

#[cfg(test)]
mod tests {
	use std::{fs, path::PathBuf, process::Command};

	use crate::Config;

	use super::*;

	fn repo(name: &str, files: &[(&str, &str)]) -> (PathBuf, Store, Index) {
		let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("../../target/js-tags-tests")
			.join(name);
		let _ = fs::remove_dir_all(&dir);
		for (file, text) in files {
			let path = dir.join(file);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, text).unwrap();
		}
		assert!(
			Command::new("git")
				.args(["init", "-q"])
				.current_dir(&dir)
				.status()
				.unwrap()
				.success()
		);
		let dir = dir.canonicalize().unwrap();
		let root = dir.to_string_lossy().into_owned();
		// the arrays that this repository collects tags in are told by its settings
		let settings = serde_json::json!({"jsPushArrays": ["$_header['js']"]});
		let store = Store::new(Config::from_json(&root, &settings));
		let mut index = Index::new(&root);
		index.build();
		(dir, store, index)
	}

	fn fixture(name: &str) -> (PathBuf, Store, Index) {
		repo(
			name,
			&[
				("a.php", "<?php include __DIR__ . '/part.tpl';"),
				("b.php", "<?php include __DIR__ . '/part.tpl';"),
				(
					"part.tpl",
					"<script src=\"/js/lib.js\"></script>\n<script><?php include_once __DIR__ . '/js/inc.js'; ?></script>",
				),
				("js/lib.js", "function lib() {}\n"),
				("js/inc.js", "function inc() {}\n"),
			],
		)
	}

	#[test]
	fn the_tags_of_a_file_come_with_the_pages_it_belongs_to() {
		let (dir, store, index) = fixture("query-tags");
		let tags = file_tags(&store, &index, "part.tpl");
		let first = &tags["tags"][0];
		assert_eq!(first["src"]["local_path"], "js/lib.js");
		assert_eq!(first["reach"]["entries"], json!(["a.php", "b.php"]));
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn who_loads_a_script_by_a_tag_and_by_a_php_include() {
		let (dir, store, index) = fixture("query-who");
		let files: Vec<String> = ["a.php", "b.php", "part.tpl"]
			.iter()
			.map(|f| (*f).to_owned())
			.collect();
		let by_tag = who_loads(&store, &index, &files, "js/lib.js");
		assert_eq!(by_tag["exists"], true);
		assert_eq!(by_tag["loaders"][0]["file"], "part.tpl");
		assert_eq!(by_tag["loaders"][0]["route"], "tpl_script_tag");
		assert_eq!(by_tag["pages"]["entries"], json!(["a.php", "b.php"]));
		let by_include = who_loads(&store, &index, &files, "js/inc.js");
		assert_eq!(by_include["loaders"][0]["route"], "php_include");
		assert_eq!(by_include["loaders"][0]["file"], "part.tpl");
		assert_eq!(by_include["pages"]["count"], 2);
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn a_script_that_does_not_exist_is_found_by_the_url_of_the_tags() {
		let (dir, store, index) = repo(
			"query-dynamic",
			&[
				("page.tpl", "<script src=\"/js/dyn.js\"></script>\n"),
				("js/dyn.php", "<?php // served as dyn.js\n"),
			],
		);
		let files = vec!["page.tpl".to_owned()];
		let found = who_loads(&store, &index, &files, "js/dyn.js");
		assert_eq!(found["exists"], false);
		assert_eq!(found["loaders"][0]["file"], "page.tpl", "{found}");
		let _ = fs::remove_dir_all(&dir);
	}

	/// A helper class that returns script tags, a page that pushes the result onto the header, and a function nobody calls.
	fn helper_fixture(name: &str) -> (PathBuf, Store, Index) {
		repo(
			name,
			&[
				(
					"widget.php",
					"<?php\nclass W {\n\tpublic function getJavaScriptTag() {\n\t\treturn \"<script src='/js/slider.js'></script>\\n<script src='/js/easing.js'></script>\";\n\t}\n}\n\
					 function unused_tags() {\n\treturn '<script src=\"/js/unused.js\"></script>';\n}\n",
				),
				(
					"page.tpl",
					"<?php\n$w = new W();\n$_header['js'][] = $w->getJavaScriptTag();\n",
				),
				("index.php", "<?php include __DIR__ . '/page.tpl';\n"),
				("other.php", "<?php include __DIR__ . '/widget.php';\n"),
				("js/slider.js", "function slider() {}\n"),
				("js/easing.js", "function easing() {}\n"),
				("js/unused.js", "function unused() {}\n"),
			],
		)
	}

	#[test]
	fn a_call_of_a_helper_is_tied_to_the_tags_the_function_writes() {
		let (dir, store, index) = helper_fixture("query-helper");
		for file in ["widget.php", "page.tpl"] {
			store.get(file); // the process has read the files (the daemon does)
		}
		let tags = file_tags(&store, &index, "page.tpl");
		let call = &tags["tags"][0];
		assert_eq!(call["route"], "helper_returns_tag");
		let linked: Vec<&str> = call["helper_tags"]
			.as_array()
			.unwrap()
			.iter()
			.filter_map(|t| t["local_path"].as_str())
			.collect();
		assert_eq!(linked, ["js/slider.js", "js/easing.js"], "{call}");
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn a_helper_that_returns_what_another_helper_writes_is_tied_to_those_tags_through_it() {
		let (dir, store, index) = repo(
			"query-helper-chain",
			&[
				(
					"tags.php",
					"<?php\nfunction all_tags() {\n\treturn \"<script src='/js/base.js'></script>\\n<script src='/js/plugin.js'></script>\";\n}\n\
					 function plugin_tags() {\n\t$all = all_tags();\n\t$list = explode(\"\\n\", trim($all));\n\tarray_shift($list);\n\treturn implode(\"\\n\", $list);\n}\n\
					 function plugin_tags_again() {\n\treturn plugin_tags();\n}\n",
				),
				(
					"page.tpl",
					"<?php\n$_header['js'][] = plugin_tags_again();\n$_header['js'][] = all_tags();\n",
				),
				("js/base.js", "function base() {}\n"),
				("js/plugin.js", "function plugin() {}\n"),
			],
		);
		for file in ["tags.php", "page.tpl"] {
			store.get(file);
		}
		let tags = file_tags(&store, &index, "page.tpl");
		let linked = |n: usize| -> Vec<(String, Option<String>)> {
			tags["tags"][n]["helper_tags"]
				.as_array()
				.unwrap()
				.iter()
				.map(|t| {
					(
						t["local_path"].as_str().unwrap().to_owned(),
						t["via"].as_str().map(str::to_owned),
					)
				})
				.collect()
		};
		// two functions deep: the name of the function it comes through is the one that was called by the caller
		assert_eq!(
			linked(0),
			[
				("js/base.js".to_owned(), Some("plugin_tags".to_owned())),
				("js/plugin.js".to_owned(), Some("plugin_tags".to_owned()))
			],
			"{tags}"
		);
		// the function that writes the tags is not told by anything else
		assert_eq!(
			linked(1),
			[
				("js/base.js".to_owned(), None),
				("js/plugin.js".to_owned(), None)
			]
		);
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn what_is_pushed_from_an_output_buffer_is_said_to_be_captured_output() {
		let (dir, store, index) = repo(
			"query-capture",
			&[
				(
					"capture.php",
					"<?php\nclass C {\n\tpublic static function begin() { ob_start(); }\n\tpublic static function end() {\n\t\t$c = ob_get_clean();\n\t\treturn trim($c);\n\t}\n}\n",
				),
				(
					"page.tpl",
					"<?php C::begin(); ?>\n<script>\nwork();\n</script>\n<?php $_header['js'][] = C::end(); ?>\n",
				),
			],
		);
		for file in ["capture.php", "page.tpl"] {
			store.get(file);
		}
		let tags = file_tags(&store, &index, "page.tpl");
		let call = tags["tags"]
			.as_array()
			.unwrap()
			.iter()
			.find(|t| t["route"] == "helper_returns_tag")
			.unwrap();
		assert_eq!(call["target_reason"]["code"], "captured_output", "{call}");
		assert_eq!(call["target_reason"]["detail"], "end");
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn the_tags_of_a_host_or_a_global_are_found_wherever_they_are_written() {
		let (dir, store, index) = repo(
			"query-find",
			&[
				(
					"head.tpl",
					"<script>\nwindow._taboola = window._taboola || [];\n_taboola.push({article: 'auto'});\n</script>\n<script src=\"https://cdn.taboola.com/libtrc/x/loader.js\"></script>\n",
				),
				(
					"foot.tpl",
					"<script>\nvar s = document.createElement('script'); s.src = '//static.ads-twitter.com/uwt.js';\nwindow.twq = 1;\n</script>\n<script src=\"/js/own.js\"></script>\n",
				),
				("js/own.js", "function own() {}\n"),
			],
		);
		for file in ["head.tpl", "foot.tpl"] {
			store.get(file);
		}
		let find = |query: &str, class: Option<&str>| {
			find_tags(
				&store,
				&index,
				&Find {
					query: query.to_owned(),
					scope: None,
					class: class.map(str::to_owned),
					limit: 10,
				},
			)
		};
		// a host: the tag that loads it and the inline script that names it
		let taboola = find("TABOOLA", None);
		assert_eq!(taboola["count"], 2, "{taboola}");
		assert_eq!(taboola["files"], 1);
		// every match says which pages it belongs to (nothing includes head.tpl here: it is its own page)
		assert!(
			taboola["matches"][0]["reach"]["pages"].is_u64()
				&& taboola["matches"][0]["reach"]["entries"].is_array(),
			"{taboola}"
		);
		let fields: Vec<&str> = taboola["matches"]
			.as_array()
			.unwrap()
			.iter()
			.flat_map(|m| m["matched"].as_array().unwrap())
			.filter_map(|f| f["field"].as_str())
			.collect();
		assert!(
			fields.contains(&"host") && fields.contains(&"global"),
			"{fields:?}"
		);
		// a global of an inline script, and the host in a string of one
		assert_eq!(find("twq", None)["count"], 1);
		let twitter = find("ads-twitter.com", None);
		assert_eq!(twitter["matches"][0]["file"], "foot.tpl");
		let twitter_fields: Vec<&str> = twitter["matches"][0]["matched"]
			.as_array()
			.unwrap()
			.iter()
			.filter_map(|f| f["field"].as_str())
			.collect();
		assert!(
			twitter_fields.contains(&"inline_host") && twitter_fields.contains(&"inline_url"),
			"{twitter}"
		);
		// the class narrows it: the tag of the host is not in-house
		assert_eq!(find("taboola", Some("in-house"))["count"], 1);
		assert_eq!(find("own.js", Some("in-house"))["count"], 1);
		assert_eq!(find("nothing-like-this", None)["count"], 0);
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn the_scripts_a_helper_writes_belong_to_the_pages_that_call_it_only() {
		let (dir, store, index) = helper_fixture("query-helper-page");
		store.get("widget.php");
		// index.php includes page.tpl, which calls the helper: the page has the scripts of the helper ...
		assert_eq!(
			page_scripts(&store, &index, "index.php")["scripts"],
			json!(["js/easing.js", "js/slider.js"])
		);
		// ... but a page that only includes the file that defines the functions has none: nothing calls them
		assert_eq!(
			page_scripts(&store, &index, "other.php")["scripts"],
			json!([])
		);
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn a_file_that_php_reads_into_the_page_is_part_of_the_page() {
		let (dir, store, index) = repo(
			"query-embedded",
			&[
				(
					"index.php",
					"<?php\n$_header['js'][] = sprintf('<script id=\"loader\">%s</script>', file_get_contents(__DIR__ . '/js/loader.js'));\n\
					 $_header['js'][] = file_get_contents(__DIR__ . '/tpl/embedded.tpl');\n\
					 $_header['js'][] = sprintf(\"<link rel='prev' href='%s' />\", $url);\n",
				),
				(
					"tpl/embedded.tpl",
					"<script src=\"/js/more.js\"></script>\n",
				),
				("js/loader.js", "function loader() {}\n"),
				("js/more.js", "function more() {}\n"),
			],
		);
		let tags = file_tags(&store, &index, "index.php");
		let routes: Vec<(&str, &str)> = tags["tags"]
			.as_array()
			.unwrap()
			.iter()
			.map(|t| (t["route"].as_str().unwrap(), t["kind"].as_str().unwrap()))
			.collect();
		// the file that is read into the inline script of the format, that inline script, the template that is read, and nothing for
		// the `<link rel=prev>` (it is no resource)
		assert_eq!(
			routes,
			[
				("php_file_contents", "script"),
				("php_array_push", "script"),
				("php_file_contents", "script"),
			],
			"{tags}"
		);
		assert_eq!(tags["tags"][0]["src"]["local_path"], "js/loader.js");
		assert_eq!(tags["tags"][0]["push_target"], "$_header['js']");
		// the page has the script that is read in, and the scripts of the template that is read in
		assert_eq!(
			page_scripts(&store, &index, "index.php")["scripts"],
			json!(["js/loader.js", "js/more.js"])
		);
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn the_templates_that_print_an_array_are_found_in_the_pages_of_the_file() {
		let printer = "<?php foreach ($_header['js'] as $js) { echo $js; } ?>\n";
		let (dir, store, index) = repo(
			"query-printers",
			&[
				(
					"page.tpl",
					"<?php\n$_header['js'][] = '<script src=\"/js/a.js\"></script>';\n",
				),
				(
					"index.php",
					"<?php include __DIR__ . '/page.tpl'; include __DIR__ . '/header.tpl';\n",
				),
				(
					"mobile.php",
					"<?php include __DIR__ . '/page.tpl'; include __DIR__ . '/header_m.tpl';\n",
				),
				("bare.php", "<?php include __DIR__ . '/page.tpl';\n"),
				("header.tpl", printer),
				("header_m.tpl", printer),
				("js/a.js", "function a() {}\n"),
			],
		);
		for file in ["header.tpl", "header_m.tpl", "bare.php"] {
			store.get(file); // the process has read the files (the daemon does)
		}
		// the printers are those of the pages the file belongs to: a header for each kind of page
		let tags = file_tags(&store, &index, "page.tpl");
		assert_eq!(
			tags["tags"][0]["emitted_by"],
			json!([{"file": "header.tpl", "line": 1}, {"file": "header_m.tpl", "line": 1}]),
			"{tags}"
		);
		assert_eq!(tags["tags"][0]["push_target"], "$_header['js']");
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn a_tag_that_is_not_pushed_has_no_printer() {
		let (dir, store, index) = repo(
			"query-no-printer",
			&[
				("page.tpl", "<script src=\"/js/a.js\"></script>\n"),
				("index.php", "<?php include __DIR__ . '/page.tpl';\n"),
				("js/a.js", "function a() {}\n"),
			],
		);
		assert_eq!(
			file_tags(&store, &index, "page.tpl")["tags"][0]["emitted_by"],
			Value::Null
		);
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn the_pages_of_a_file_and_of_a_script() {
		let (dir, store, index) = fixture("query-entries");
		let files: Vec<String> = ["a.php", "b.php", "part.tpl"]
			.iter()
			.map(|f| (*f).to_owned())
			.collect();
		assert_eq!(
			entries_of(&store, &index, &files, "part.tpl"),
			["a.php", "b.php"]
		);
		assert_eq!(entries_of(&store, &index, &files, "a.php"), ["a.php"]);
		// a script: the pages of the files that load it
		assert_eq!(
			entries_of(&store, &index, &files, "js/lib.js"),
			["a.php", "b.php"]
		);
		assert_eq!(
			entries_of(&store, &index, &files, "js/inc.js"),
			["a.php", "b.php"]
		);
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn the_scripts_of_a_page_include_the_ones_a_php_include_puts_into_an_inline_script() {
		let (dir, store, index) = fixture("query-page");
		let page = page_scripts(&store, &index, "a.php");
		assert_eq!(page["scripts"], json!(["js/inc.js", "js/lib.js"]));
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn every_page_of_a_file_is_listed_in_pages_after_a_cursor() {
		let mut files: Vec<(String, String)> = (0..5)
			.map(|n| {
				(
					format!("page{n}.php"),
					"<?php include 'part.tpl';\n".to_owned(),
				)
			})
			.collect();
		files.push((
			"part.tpl".to_owned(),
			"<script src=\"/js/a.js\"></script>\n".to_owned(),
		));
		let refs: Vec<(&str, &str)> = files
			.iter()
			.map(|(a, b)| (a.as_str(), b.as_str()))
			.collect();
		let (dir, _store, index) = repo("query-pages-of", &refs);
		let ask = |cursor: Option<&str>, contains: Option<&str>| {
			pages_of(
				&index,
				"part.tpl",
				&PagesOf {
					contains: contains.map(str::to_owned),
					prefix: None,
					cursor: cursor.map(str::to_owned),
					limit: 2,
					fuzzy: false,
				},
			)
		};
		let first = ask(None, None);
		assert_eq!(first["pages"], 5, "{first}");
		assert_eq!(
			first["entries"],
			json!(["page0.php", "page1.php"]),
			"{first}"
		);
		assert_eq!(first["next_cursor"], "page1.php");
		assert_eq!(first["remaining"], 3);
		let second = ask(first["next_cursor"].as_str(), None);
		assert_eq!(
			second["entries"],
			json!(["page2.php", "page3.php"]),
			"{second}"
		);
		let last = ask(second["next_cursor"].as_str(), None);
		assert_eq!(last["entries"], json!(["page4.php"]), "{last}");
		assert!(last["next_cursor"].is_null(), "{last}");
		// a filter narrows the list but not the pages that the file has
		let some = ask(None, Some("PAGE3"));
		assert_eq!(some["entries"], json!(["page3.php"]));
		assert_eq!(
			(some["matching"].clone(), some["pages"].clone()),
			(json!(1), json!(5))
		);
		let _ = fs::remove_dir_all(&dir);
	}
}
