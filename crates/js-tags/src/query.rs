//! The questions a daemon answers about the tags of a repository, as JSON: the tags of a file, who loads a script, the scripts of
//! a page. They read the files through a `Store` and the include graph through an `Index`.

use std::{collections::BTreeSet, path::Path};

use include_index::Index;
use serde_json::{Value, json};

use crate::{PageCache, ReachCache, Store};

/// How many entry points are listed for a script.
const MAX_PAGES: usize = 30;

/// The tags of one repository-relative file, as the records of docs/js-tags.md, each with the pages the file belongs to.
#[must_use]
pub fn file_tags(store: &Store, index: &Index, rel: &str) -> Value {
	let scan = store.get(rel);
	let reach = (!scan.records.is_empty()).then(|| ReachCache::new(index).reach(rel));
	let mut last_line = 0;
	let mut ordinal = 0;
	let tags: Vec<Value> = scan
		.records
		.iter()
		.map(|record| {
			ordinal = if record.line == last_line {
				ordinal + 1
			} else {
				0
			};
			last_line = record.line;
			let mut record = record.clone();
			record.reach.clone_from(&reach);
			record.to_json(ordinal)
		})
		.collect();
	json!({"file": rel, "tags": tags})
}

/// Who loads a repository-relative script.
///
/// The tags that point to it (`<script src>`, also those pushed onto `$_header['js']`), the PHP includes that put it into an
/// inline script, and the pages those files belong to. `files` are the repository-relative files to look in (the templates and PHP files of the repository).
#[must_use]
pub fn who_loads(store: &Store, index: &Index, files: &[String], script: &str) -> Value {
	let root = &store.cfg().root;
	let web_root = &store.cfg().web_root;
	let mut loaders: Vec<Value> = Vec::new();
	let mut loader_files: BTreeSet<String> = BTreeSet::new();
	let mut note: Option<String> = None;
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
				if note.is_none() {
					note.clone_from(&record.route_note);
				}
				loader_files.insert(rel.clone());
				loaders.push(json!({
					"file": rel, "line": record.line, "route": record.route, "kind": record.kind,
					"site_scope": record.site_scope, "class": record.class,
				}));
			}
		}
	}
	// `<script><?php include 'x.js'; ?></script>`: the file is part of the page through an include statement
	for found in index.includers_of(&format!("{root}/{script}")) {
		let rel = found
			.src
			.strip_prefix(&format!("{root}/"))
			.unwrap_or(&found.src);
		loader_files.insert(rel.to_owned());
		loaders.push(json!({
			"file": rel, "line": found.inc.line + 1, "route": "php_include", "kind": "script",
			"label": found.label.as_str(),
		}));
	}
	let mut reach = ReachCache::new(index);
	let mut entries: BTreeSet<String> = BTreeSet::new();
	for file in &loader_files {
		entries.extend(reach.entries(file));
	}
	json!({
		"script": script,
		"exists": Path::new(&format!("{root}/{script}")).is_file(),
		"note": note,
		"loaders": loaders,
		"pages": {"count": entries.len(), "entries": entries.iter().take(MAX_PAGES).collect::<Vec<_>>()},
	})
}

/// The scripts of one page (see `PageCache::page_set`).
#[must_use]
pub fn page_scripts(store: &Store, index: &Index, entry: &str) -> Value {
	let set = PageCache::new(index, store).page_set(entry);
	json!({
		"entry": set.entry, "scripts": set.scripts, "templates": set.templates,
		"files": set.files, "fuzzy_skipped": set.fuzzy_skipped,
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
		let store = Store::new(Config::from_json(&root, &serde_json::json!({})));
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

	#[test]
	fn the_scripts_of_a_page_include_the_ones_a_php_include_puts_into_an_inline_script() {
		let (dir, store, index) = fixture("query-page");
		let page = page_scripts(&store, &index, "a.php");
		assert_eq!(page["scripts"], json!(["js/inc.js", "js/lib.js"]));
		let _ = fs::remove_dir_all(&dir);
	}
}
