//! What is read from the files of a repository, kept until a file changes. A long-lived process (the daemon) asks for the
//! same files again and again; a file is read again only when its modification time or its size is not the one of the last read.

use std::{
	collections::HashMap,
	fs,
	sync::{Arc, Mutex},
	time::UNIX_EPOCH,
};

use crate::{Config, Forward, Reader, Record, analyze};

/// What is known about one file.
#[derive(Debug, Clone, Default)]
pub struct FileScan {
	/// the tags (without `reach`: it depends on the include graph, not on the file)
	pub records: Vec<Record>,
	/// whether the file has inline scripts or event attributes
	pub has_inline: bool,
	/// the loops that print the arrays of `jsPushArrays`
	pub readers: Vec<Reader>,
	/// the functions the functions of the file call
	pub forwards: Vec<Forward>,
}

type Stamp = Option<(u128, u64)>;

pub struct Store {
	cfg: Config,
	files: Mutex<HashMap<String, (Stamp, Arc<FileScan>)>>,
}

impl Store {
	#[must_use]
	pub fn new(cfg: Config) -> Self {
		Self {
			cfg,
			files: Mutex::new(HashMap::new()),
		}
	}

	#[must_use]
	pub const fn cfg(&self) -> &Config {
		&self.cfg
	}

	fn stamp(&self, rel: &str) -> Stamp {
		let meta = fs::metadata(format!("{}/{rel}", self.cfg.root)).ok()?;
		let modified = meta
			.modified()
			.ok()
			.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
			.map_or(0, |d| d.as_nanos());
		Some((modified, meta.len()))
	}

	/// The scan of a repository-relative file; the file is read when it was not or when it has changed.
	///
	/// # Panics
	///
	/// Panics if the lock of the store was poisoned by a thread that panicked while holding it.
	pub fn get(&self, rel: &str) -> Arc<FileScan> {
		let stamp = self.stamp(rel);
		if let Some((known, scan)) = self.files.lock().unwrap().get(rel)
			&& *known == stamp
		{
			return Arc::clone(scan);
		}
		let scan = Arc::new(fs::read(format!("{}/{rel}", self.cfg.root)).map_or_else(
			|_| FileScan::default(),
			|bytes| {
				let text = String::from_utf8_lossy(&bytes);
				let analysis = analyze(&self.cfg, rel, &text);
				FileScan {
					records: analysis.records,
					has_inline: analysis.has_inline,
					readers: analysis.readers,
					forwards: analysis.forwards,
				}
			},
		));
		self
			.files
			.lock()
			.unwrap()
			.insert(rel.to_owned(), (stamp, Arc::clone(&scan)));
		scan
	}

	/// What is held now, without looking at the files (a long-lived process fills the store once, see the daemon).
	///
	/// # Panics
	///
	/// Panics if the lock of the store was poisoned by a thread that panicked while holding it.
	#[must_use]
	pub fn snapshot(&self) -> Vec<(String, Arc<FileScan>)> {
		self
			.files
			.lock()
			.unwrap()
			.iter()
			.map(|(rel, (_, scan))| (rel.clone(), Arc::clone(scan)))
			.collect()
	}

	/// Forget a file (it is read again at the next `get`).
	///
	/// # Panics
	///
	/// Panics if the lock of the store was poisoned by a thread that panicked while holding it.
	pub fn forget(&self, rel: &str) {
		self.files.lock().unwrap().remove(rel);
	}

	/// How many files are held.
	///
	/// # Panics
	///
	/// Panics if the lock of the store was poisoned by a thread that panicked while holding it.
	#[must_use]
	pub fn len(&self) -> usize {
		self.files.lock().unwrap().len()
	}

	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;

	#[test]
	fn a_file_is_read_again_only_when_it_changes() {
		let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/js-tags-tests/store");
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();
		fs::write(dir.join("a.tpl"), "<script src=\"/js/a.js\"></script>").unwrap();
		let root = dir.canonicalize().unwrap().to_string_lossy().into_owned();
		let store = Store::new(Config::from_json(&root, &serde_json::json!({})));
		let first = store.get("a.tpl");
		assert_eq!(first.records.len(), 1);
		assert!(
			Arc::ptr_eq(&first, &store.get("a.tpl")),
			"an unchanged file is not read again"
		);
		fs::write(
			dir.join("a.tpl"),
			"<script src=\"/js/a.js\"></script>\n<script src=\"/js/b.js\"></script>",
		)
		.unwrap();
		assert_eq!(store.get("a.tpl").records.len(), 2);
		assert!(store.get("missing.tpl").records.is_empty());
		let _ = fs::remove_dir_all(&dir);
	}
}
