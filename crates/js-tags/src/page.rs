//! The scripts of one page: what a browser would run for an entry point, as far as the includes show it.
//!
//! The files of a page are the entry point and everything it includes, directly or through other files (exact and candidate
//! edges; an include with a variable is left out and counted). Every file of the page tells which scripts it loads (the
//! `<script src>` of its tags, also those PHP pushes onto an array) and whether it has inline scripts or event attributes.
//! The order is not kept: the globals of a page are one scope, whatever the order of the scripts.

use std::collections::HashSet;

use include_index::Index;
use include_resolver::Label;

use crate::{HelperIndex, Store};

/// The most files one page may have; the include graph of a legacy repository can be much larger than any page.
const MAX_FILES: usize = 2000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageSet {
	/// the entry point, repository-relative
	pub entry: String,
	/// the scripts the files of the page load, repository-relative (only those that exist in the repository)
	pub scripts: Vec<String>,
	/// the files of the page that have inline scripts or event attributes
	pub templates: Vec<String>,
	/// how many files the page has
	pub files: usize,
	/// the files of the page (the entry point and everything it includes)
	pub members: Vec<String>,
	/// the includes with a variable that were not followed
	pub fuzzy_skipped: usize,
}

fn is_javascript(path: &str) -> bool {
	std::path::Path::new(path)
		.extension()
		.is_some_and(|e| e.eq_ignore_ascii_case("js"))
}

/// Computes the `PageSet` of entry points; what is read from the files is kept by the `Store`.
pub struct PageCache<'a> {
	index: &'a Index,
	store: &'a Store,
}

impl<'a> PageCache<'a> {
	#[must_use]
	pub const fn new(index: &'a Index, store: &'a Store) -> Self {
		Self { index, store }
	}

	/// The page of an entry point (a repository-relative file).
	#[must_use]
	pub fn page_set(&self, entry: &str) -> PageSet {
		let root = format!("{}/", self.store.cfg().root);
		let mut page = PageSet {
			entry: entry.to_owned(),
			..PageSet::default()
		};
		let mut seen: HashSet<String> = HashSet::from([entry.to_owned()]);
		let mut queue = vec![entry.to_owned()];
		let mut calls: Vec<String> = Vec::new();
		while let Some(rel) = queue.pop() {
			let scan = self.store.get(&rel);
			for record in &scan.records {
				if let Some(name) = HelperIndex::called(record) {
					calls.push(name.to_owned());
				}
				if record.function.is_some() {
					continue; // written inside a function: a call of it puts the tag into the page (below)
				}
				// a file that PHP reads into the page (`file_get_contents`): if it is a template it has tags and code of its own
				if record.route == "php_file_contents"
					&& let Some(file) = record.src.as_ref().and_then(|s| s.local_path.as_ref())
					&& !is_javascript(file)
					&& seen.insert(file.clone())
				{
					queue.push(file.clone());
				}
				let local = record
					.src
					.as_ref()
					.filter(|_| record.kind == "script")
					.and_then(|src| src.local_path.clone());
				if let Some(path) = local
					&& is_javascript(&path)
					&& !page.scripts.contains(&path)
				{
					page.scripts.push(path);
				}
			}
			if scan.has_inline {
				page.templates.push(rel.clone());
			}
			page.files += 1;
			page.members.push(rel.clone());
			if page.files >= MAX_FILES {
				break;
			}
			for inc in self.index.includes_of(&format!("{root}{rel}")).iter() {
				let (targets, _vague) = self.index.targets_of(inc);
				for (target, label) in targets {
					if label == Label::Fuzzy {
						page.fuzzy_skipped += 1;
					} else if let Some(child) = target.strip_prefix(&root) {
						if is_javascript(child) {
							// `<script><?php include 'x.js'; ?></script>`: the file is part of the page as a script
							if !page.scripts.iter().any(|s| s == child) {
								page.scripts.push(child.to_owned());
							}
						} else if seen.insert(child.to_owned()) {
							queue.push(child.to_owned());
						}
					}
				}
			}
		}
		// the scripts that the helper functions called by the files of the page write
		if !calls.is_empty() {
			let snapshot = self.store.snapshot();
			let helpers = HelperIndex::new(snapshot.iter().flat_map(|(_, scan)| scan.records.iter()));
			for tag in calls.iter().flat_map(|name| helpers.tags_of(name)) {
				if let Some(path) = tag.local_path.as_ref().filter(|p| is_javascript(p))
					&& !page.scripts.contains(path)
				{
					page.scripts.push(path.clone());
				}
			}
		}
		page.scripts.sort();
		page.templates.sort();
		page
	}
}

#[cfg(test)]
mod tests {
	use std::{fs, path::PathBuf, process::Command};

	use crate::Config;

	use super::*;

	fn repo(name: &str, files: &[(&str, &str)]) -> PathBuf {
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
		dir.canonicalize().unwrap()
	}

	#[test]
	fn a_script_included_by_php_into_an_inline_script_is_a_script_of_the_page() {
		let dir = repo(
			"page-include-js",
			&[
				("index.php", "<?php include __DIR__ . '/part.tpl';"),
				(
					"part.tpl",
					"<script><?php include_once __DIR__ . '/js/inc.js'; ?></script>",
				),
				("js/inc.js", "function inc() {}\n"),
			],
		);
		let root = dir.to_string_lossy().into_owned();
		let cfg = Config::from_json(&root, &serde_json::json!({}));
		let mut index = Index::new(&root);
		index.build();
		let store = Store::new(cfg);
		let page = PageCache::new(&index, &store).page_set("index.php");
		assert_eq!(page.scripts, ["js/inc.js"], "{page:?}");
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn a_page_has_the_scripts_and_the_inline_code_of_everything_it_includes() {
		let dir = repo(
			"page-set",
			&[
				(
					"index.php",
					"<?php include __DIR__ . '/tpl/head.tpl'; include __DIR__ . '/tpl/body.tpl';",
				),
				(
					"tpl/head.tpl",
					"<script src=\"/js/lib.js\"></script>\n<script src=\"/js/missing.js\"></script>",
				),
				(
					"tpl/body.tpl",
					"<a onclick=\"go()\">x</a>\n<?php include __DIR__ . '/' . $part . '.tpl';",
				),
				("tpl/other.tpl", "<script src=\"/js/other.js\"></script>"),
				("js/lib.js", "function go() {}\n"),
				("js/other.js", "function go() {}\n"),
				("elsewhere.php", "<script>var x;</script>"),
			],
		);
		let root = dir.to_string_lossy().into_owned();
		let cfg = Config::from_json(&root, &serde_json::json!({}));
		let mut index = Index::new(&root);
		index.build();
		let store = Store::new(cfg);
		let page = PageCache::new(&index, &store).page_set("index.php");
		assert_eq!(page.scripts, ["js/lib.js"], "{page:?}");
		assert_eq!(page.templates, ["tpl/body.tpl"], "{page:?}");
		assert_eq!(page.files, 3);
		assert!(
			page.fuzzy_skipped >= 1,
			"the include with a variable is counted, not followed: {page:?}"
		);
		let _ = fs::remove_dir_all(&dir);
	}
}
