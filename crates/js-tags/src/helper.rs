//! A helper function that returns script tags (`$obj->getJavaScriptTag()`, `fGetHighchartsScriptTags(...)`) is read where it is
//! defined: its body writes the tags as strings (`php_string_tag`, noted with the name of the function). A call of the helper is
//! tied to those tags by the name of the function.
//!
//! The name is all there is: a method that several classes define is tied to the tags of all of them.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::Record;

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
}

impl HelperTag {
	#[must_use]
	pub fn to_json(&self) -> Value {
		json!({
			"file": self.file, "line": self.line, "kind": self.kind, "resolved": self.resolved,
			"local_path": self.local_path, "target_status": self.target_status,
		})
	}
}

/// The tags that the functions of a repository write, by the name of the function.
#[derive(Debug, Default)]
pub struct HelperIndex {
	by_function: HashMap<String, Vec<HelperTag>>,
}

impl HelperIndex {
	/// From the records of the files of a repository (all of them: a call is tied to a definition in another file).
	pub fn new<'a>(records: impl IntoIterator<Item = &'a Record>) -> Self {
		let mut index = Self::default();
		for record in records {
			if record.route != "php_string_tag" {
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
			};
			let tags = index.by_function.entry(function.clone()).or_default();
			if !tags.contains(&tag) {
				tags.push(tag);
			}
		}
		index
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
			if let Some(name) = Self::called(record) {
				record.helper_tags = self.tags_of(name).to_vec();
			}
		}
	}
}
