//! A helper function that returns script tags (`$obj->getJavaScriptTag()`, `fGetHighchartsScriptTags(...)`) is read where it is
//! defined: its body writes the tags as strings (`php_string_tag`, noted with the name of the function). A call of the helper is
//! tied to those tags by the name of the function.
//!
//! The name is all there is: a method that several classes define is tied to the tags of all of them.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::{Reason, Record};

/// A tag that a helper function writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperTag {
	/// where the function writes the tag
	pub file: String,
	pub line: usize,
	pub kind: &'static str,
	/// the URL, with `*` for what has no value
	pub resolved: Option<String>,
	/// the file in the repository the tag loads, if it is known
	pub local_path: Option<String>,
	pub target_status: &'static str,
	/// the function the tag comes through, when the function that is called does not write it itself but calls this one
	/// (it may return only some of the tags: it can drop, filter or reorder them)
	pub via: Option<String>,
}

/// One call in the body of a function (by name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
	pub function: String,
	pub callee: String,
}

/// The PHP functions that return what was written to the page since an output buffer was started.
const CAPTURING: [&str; 3] = ["ob_get_clean", "ob_get_contents", "ob_get_flush"];

/// How many functions deep a helper that returns what another helper returns is followed.
const MAX_FORWARD_DEPTH: usize = 3;

impl HelperTag {
	#[must_use]
	pub fn to_json(&self) -> Value {
		json!({
			"file": self.file, "line": self.line, "kind": self.kind, "resolved": self.resolved,
			"local_path": self.local_path, "target_status": self.target_status, "via": self.via,
		})
	}
}

/// The same tag of the same function (`via` tells how it was reached, not which tag it is).
fn same_tag(a: &HelperTag, b: &HelperTag) -> bool {
	a.file == b.file && a.line == b.line && a.kind == b.kind && a.resolved == b.resolved
}

/// The tags that the functions of a repository write, by the name of the function.
#[derive(Debug, Default)]
pub struct HelperIndex {
	by_function: HashMap<String, Vec<HelperTag>>,
	/// the functions that return the output of the page captured since a buffer was started (they call `ob_get_clean()` and the like)
	captures: std::collections::HashSet<String>,
}

impl HelperIndex {
	/// From the records of the files of a repository (all of them: a call is tied to a definition in another file).
	pub fn new<'a>(records: impl IntoIterator<Item = &'a Record>) -> Self {
		let mut index = Self::default();
		for record in records {
			// the tags a function writes: strings that it returns or prints, and strings it pushes onto an array (a local one it
			// returns joined, or a global one)
			if !matches!(record.route, "php_string_tag" | "php_array_push") {
				continue;
			}
			let Some(function) = &record.function else {
				continue;
			};
			let tag = HelperTag {
				file: record.file.clone(),
				line: record.line,
				kind: record.kind,
				resolved: record.src.as_ref().and_then(|s| s.resolved.clone()),
				local_path: record.src.as_ref().and_then(|s| s.local_path.clone()),
				target_status: record.target_status,
				via: None,
			};
			let tags = index.by_function.entry(function.clone()).or_default();
			if !tags.contains(&tag) {
				tags.push(tag);
			}
		}
		index
	}

	/// From the scans of the files of a repository: the tags the functions write, and the functions that call a function that writes
	/// tags without writing any themselves (`function plugins() { $all = tags(); return drop_first($all); }`): their tags are
	/// those of the function they call, noted with `via`.
	pub fn from_scans<'a>(scans: impl IntoIterator<Item = &'a crate::FileScan> + Clone) -> Self {
		let mut index = Self::new(
			scans
				.clone()
				.into_iter()
				.flat_map(|scan| scan.records.iter()),
		);
		index.forward(scans.into_iter().flat_map(|scan| scan.forwards.iter()));
		index
	}

	fn forward<'a>(&mut self, forwards: impl IntoIterator<Item = &'a Forward>) {
		let mut calls: HashMap<&str, Vec<&str>> = HashMap::new();
		for forward in forwards {
			calls
				.entry(forward.function.as_str())
				.or_default()
				.push(forward.callee.as_str());
		}
		// a function that writes tags itself is not told by what it calls; the others take the tags of the functions they call
		self.captures = calls
			.iter()
			.filter(|(_, callees)| callees.iter().any(|c| CAPTURING.contains(c)))
			.map(|(function, _)| (*function).to_owned())
			.collect();
		let writers: std::collections::HashSet<String> = self.by_function.keys().cloned().collect();
		for _ in 0..MAX_FORWARD_DEPTH {
			let mut added: Vec<(String, HelperTag)> = Vec::new();
			for (function, callees) in &calls {
				if writers.contains(*function) {
					continue;
				}
				for callee in callees {
					for tag in self.tags_of(callee) {
						let via = HelperTag {
							via: Some((*callee).to_owned()),
							..tag.clone()
						};
						if !self.tags_of(function).iter().any(|t| same_tag(t, &via)) {
							added.push(((*function).to_owned(), via));
						}
					}
				}
			}
			if added.is_empty() {
				break;
			}
			for (function, tag) in added {
				let tags = self.by_function.entry(function).or_default();
				if !tags.iter().any(|t| same_tag(t, &tag)) {
					tags.push(tag);
				}
			}
		}
	}

	/// The tags that the function of that name writes.
	#[must_use]
	pub fn tags_of(&self, function: &str) -> &[HelperTag] {
		self.by_function.get(function).map_or(&[], Vec::as_slice)
	}

	/// The name of the function a `helper_returns_tag` record calls.
	#[must_use]
	pub fn called(record: &Record) -> Option<&str> {
		(record.route == "helper_returns_tag")
			.then(|| record.src.as_ref()?.search_keys.first().map(String::as_str))
			.flatten()
	}

	/// Tie the calls among `records` to the tags of the functions they call.
	pub fn link(&self, records: &mut [Record]) {
		for record in records {
			if let Some(name) = Self::called(record).map(str::to_owned) {
				record.helper_tags = self.tags_of(&name).to_vec();
				if record.helper_tags.is_empty() && self.captures.contains(&name) {
					// what is pushed is the output of the page since the buffer was started: its tags are written in the page, not by a function
					record.target_reason = Some(Reason {
						code: "captured_output",
						detail: name,
					});
				}
			}
		}
	}
}
