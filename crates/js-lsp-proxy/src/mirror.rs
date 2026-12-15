//! The mirror workspace, the directory that the language server is told is the workspace.
//!
//! It holds nothing but a `tsconfig.json`. The documents of the repository are shown to the
//! language server under this directory (the server finds `tsconfig.json` from the place of a file, so the files must be below it),
//! and everything that comes back is written with the paths of the repository again.
//!
//! A template (`x.tpl`) is shown as `x.tpl.js`, a script (`x.js`) under its own name.

use std::path::{Path, PathBuf};

use lsp_client::{path_to_uri, uri_to_path};
use serde_json::Value;

/// Files that hold HTML and PHP: what the language server sees of them is the virtual document (see `vdoc`).
pub const TEMPLATE_EXTENSIONS: [&str; 5] = ["tpl", "php", "phtml", "inc", "html"];

#[must_use]
pub fn is_template(path: &Path) -> bool {
	path
		.extension()
		.and_then(|e| e.to_str())
		.is_some_and(|e| TEMPLATE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

#[derive(Debug, Clone)]
pub struct Mirror {
	/// the repository (the workspace of the client)
	pub repo: PathBuf,
	/// the directory the language server is told is the workspace
	pub root: PathBuf,
}

impl Mirror {
	/// The place of a repository file in the mirror; None for a file outside the repository.
	#[must_use]
	pub fn mirror_path(&self, real: &Path) -> Option<PathBuf> {
		let inside = real.strip_prefix(&self.repo).ok()?;
		let path = self.root.join(inside);
		Some(if is_template(real) {
			let mut name = path.into_os_string();
			name.push(".js");
			PathBuf::from(name)
		} else {
			path
		})
	}

	/// The repository file a path of the mirror stands for; None for a path outside the mirror.
	#[must_use]
	pub fn real_path(&self, mirror: &Path) -> Option<PathBuf> {
		let inside = mirror.strip_prefix(&self.root).ok()?;
		let path = self.repo.join(inside);
		if path.extension().is_some_and(|e| e == "js") {
			let without = path.with_extension("");
			if is_template(&without) {
				return Some(without);
			}
		}
		Some(path)
	}

	#[must_use]
	pub fn to_mirror_uri(&self, uri: &str) -> String {
		self
			.mirror_path(Path::new(&uri_to_path(uri)))
			.map_or_else(|| uri.to_owned(), |p| path_to_uri(&p))
	}

	#[must_use]
	pub fn to_real_uri(&self, uri: &str) -> String {
		self
			.real_path(Path::new(&uri_to_path(uri)))
			.map_or_else(|| uri.to_owned(), |p| path_to_uri(&p))
	}

	/// Write every `file://` string of a message that points into the mirror with the path of the repository.
	pub fn rewrite_to_real(&self, value: &mut Value) {
		match value {
			Value::String(s) if s.starts_with("file://") => *s = self.to_real_uri(s),
			Value::Array(items) => items.iter_mut().for_each(|v| self.rewrite_to_real(v)),
			Value::Object(map) => map.values_mut().for_each(|v| self.rewrite_to_real(v)),
			_ => {}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn mirror() -> Mirror {
		Mirror {
			repo: PathBuf::from("/repo"),
			root: PathBuf::from("/mirror"),
		}
	}

	#[test]
	fn templates_get_a_js_suffix_and_scripts_keep_their_name() {
		let m = mirror();
		assert_eq!(
			m.to_mirror_uri("file:///repo/tpl/a.tpl"),
			"file:///mirror/tpl/a.tpl.js"
		);
		assert_eq!(
			m.to_mirror_uri("file:///repo/js/a.js"),
			"file:///mirror/js/a.js"
		);
		assert_eq!(
			m.to_real_uri("file:///mirror/tpl/a.tpl.js"),
			"file:///repo/tpl/a.tpl"
		);
		assert_eq!(
			m.to_real_uri("file:///mirror/js/a.js"),
			"file:///repo/js/a.js"
		);
	}

	#[test]
	fn a_file_outside_the_repository_is_left_alone() {
		assert_eq!(
			mirror().to_mirror_uri("file:///elsewhere/a.js"),
			"file:///elsewhere/a.js"
		);
	}

	#[test]
	fn the_paths_inside_a_message_are_written_back() {
		let mut value = serde_json::json!([{"uri": "file:///mirror/tpl/a.tpl.js", "range": {"start": {"line": 1, "character": 2}}}, {"x": "plain"}]);
		mirror().rewrite_to_real(&mut value);
		assert_eq!(value[0]["uri"], "file:///repo/tpl/a.tpl");
		assert_eq!(value[0]["range"]["start"]["line"], 1);
		assert_eq!(value[1]["x"], "plain");
	}
}
