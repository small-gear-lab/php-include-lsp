//! Which pages a file belongs to: the entry points (files that nothing includes) from which it can be reached through includes.
//!
//! The include graph comes from `include-index`. A tag written in a shared template is on every page that includes the
//! template, directly or through other templates.

use std::collections::{BTreeSet, HashMap, HashSet};

use include_index::Index;
use include_resolver::Label;

/// How many entry points are listed in a record.
const MAX_ENTRIES: usize = 10;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reach {
	/// entry points reached through exact and candidate edges
	pub pages: usize,
	/// further entry points that are reached only when fuzzy edges (includes with variables) are followed too
	pub fuzzy_pages: usize,
	/// the first `pages` entry points by name, repository-relative
	pub entries: Vec<String>,
}

/// Computes `Reach` for repository-relative files; the includers of a file are asked of the index only once.
pub struct ReachCache<'a> {
	index: &'a Index,
	/// file -> (including file, true when the edge is exact or candidate), one entry for each including file
	includers: HashMap<String, Vec<(String, bool)>>,
	memo: HashMap<String, Reach>,
}

impl<'a> ReachCache<'a> {
	#[must_use]
	pub fn new(index: &'a Index) -> Self {
		Self {
			index,
			includers: HashMap::new(),
			memo: HashMap::new(),
		}
	}

	fn includers_of(&mut self, abs: &str) -> Vec<(String, bool)> {
		if let Some(known) = self.includers.get(abs) {
			return known.clone();
		}
		let mut by_file: Vec<(String, bool)> = Vec::new();
		for found in self.index.includers_of(abs) {
			// the pattern of an include with a variable may match the including file itself: that is no includer
			if found.src == abs {
				continue;
			}
			let strong = matches!(found.label, Label::Exact | Label::Candidate);
			match by_file.iter_mut().find(|(src, _)| *src == found.src) {
				Some((_, known)) => *known |= strong,
				None => by_file.push((found.src, strong)),
			}
		}
		self.includers.insert(abs.to_owned(), by_file.clone());
		by_file
	}

	/// The entry points above `start` (itself when nothing includes it).
	fn entries_above(&mut self, start: &str, follow_fuzzy: bool) -> BTreeSet<String> {
		let mut entries = BTreeSet::new();
		let mut seen: HashSet<String> = HashSet::from([start.to_owned()]);
		let mut queue = vec![start.to_owned()];
		while let Some(file) = queue.pop() {
			let above = self.includers_of(&file);
			if above.is_empty() {
				entries.insert(file);
				continue;
			}
			for (src, strong) in above {
				if (strong || follow_fuzzy) && seen.insert(src.clone()) {
					queue.push(src);
				}
			}
		}
		entries
	}

	/// Every entry point reached through exact and candidate edges (repository-relative), not only the first ten.
	pub fn entries(&mut self, rel: &str) -> BTreeSet<String> {
		let root = format!("{}/", self.index.root);
		self
			.entries_above(&format!("{root}{rel}"), false)
			.into_iter()
			.map(|e| e.strip_prefix(&root).unwrap_or(&e).to_owned())
			.collect()
	}

	/// Every entry point of a file, in two sets (repository-relative): those reached through exact and candidate edges, and those
	/// reached only through fuzzy edges (includes with variables).
	pub fn split_entries(&mut self, rel: &str) -> (BTreeSet<String>, BTreeSet<String>) {
		let root = format!("{}/", self.index.root);
		let abs = format!("{root}{rel}");
		let strong = self.entries_above(&abs, false);
		let all = self.entries_above(&abs, true);
		let relative = |set: BTreeSet<String>| -> BTreeSet<String> {
			set
				.into_iter()
				.map(|e| e.strip_prefix(&root).unwrap_or(&e).to_owned())
				.collect()
		};
		let fuzzy = all.difference(&strong).cloned().collect();
		(relative(strong), relative(fuzzy))
	}

	/// The pages of a repository-relative file.
	pub fn reach(&mut self, rel: &str) -> Reach {
		if let Some(known) = self.memo.get(rel) {
			return known.clone();
		}
		let root = format!("{}/", self.index.root);
		let abs = format!("{root}{rel}");
		let strong = self.entries_above(&abs, false);
		let all = self.entries_above(&abs, true);
		let reach = Reach {
			pages: strong.len(),
			fuzzy_pages: all.difference(&strong).count(),
			entries: strong
				.iter()
				.take(MAX_ENTRIES)
				.map(|e| e.strip_prefix(&root).unwrap_or(e).to_owned())
				.collect(),
		};
		self.memo.insert(rel.to_owned(), reach.clone());
		reach
	}
}

#[cfg(test)]
mod tests {
	use std::{fs, path::PathBuf};

	use super::*;

	fn repo(name: &str, files: &[(&str, &str)]) -> PathBuf {
		let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("../../target/js-tags-tests")
			.join(name);
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();
		for (file, text) in files {
			fs::write(dir.join(file), text).unwrap();
		}
		// the index lists the files with `git ls-files`; `target/` of this repository is ignored, so the test repository has its own
		let status = std::process::Command::new("git")
			.args(["init", "-q"])
			.current_dir(&dir)
			.status()
			.unwrap();
		assert!(status.success());
		dir.canonicalize().unwrap()
	}

	#[test]
	fn a_shared_template_belongs_to_every_page_above_it() {
		let dir = repo(
			"reach-shared",
			&[
				("a.php", "<?php include __DIR__ . '/b.tpl';"),
				("c.php", "<?php include __DIR__ . '/b.tpl';"),
				("b.tpl", "<?php include __DIR__ . '/d.tpl';"),
				("d.tpl", "<p>x</p>"),
				("alone.php", "<p>y</p>"),
			],
		);
		let root = dir.to_string_lossy().into_owned();
		let mut index = Index::new(&root);
		index.build();
		let mut cache = ReachCache::new(&index);
		let shared = cache.reach("d.tpl");
		assert_eq!(shared.pages, 2);
		assert_eq!(shared.entries, ["a.php", "c.php"]);
		assert_eq!(shared.fuzzy_pages, 0);
		// a page is its own entry point
		assert_eq!(cache.reach("alone.php").entries, ["alone.php"]);
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn a_variable_include_that_matches_its_own_file_does_not_hide_the_page() {
		let dir = repo(
			"reach-self",
			&[
				(
					"index.php",
					"<?php $n = 'a'; include __DIR__ . '/' . $n . '.php';",
				),
				("a.php", "<p>x</p>"),
			],
		);
		let root = dir.to_string_lossy().into_owned();
		let mut index = Index::new(&root);
		index.build();
		let mut cache = ReachCache::new(&index);
		assert_eq!(cache.reach("index.php").entries, ["index.php"]);
		let a = cache.reach("a.php");
		assert_eq!(
			(a.pages, a.fuzzy_pages, a.entries.len()),
			(0, 1, 0),
			"{a:?}"
		);
		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn pages_reached_only_through_a_variable_include_are_counted_apart() {
		let dir = repo(
			"reach-fuzzy",
			&[
				("p1.php", "<?php include __DIR__ . '/part.tpl';"),
				(
					"p2.php",
					"<?php $n = 'part'; include __DIR__ . '/' . $n . '.tpl';",
				),
				("part.tpl", "<p>x</p>"),
			],
		);
		let root = dir.to_string_lossy().into_owned();
		let mut index = Index::new(&root);
		index.build();
		let mut cache = ReachCache::new(&index);
		let r = cache.reach("part.tpl");
		assert_eq!((r.pages, r.fuzzy_pages), (1, 1), "{r:?}");
		let _ = fs::remove_dir_all(&dir);
	}
}
