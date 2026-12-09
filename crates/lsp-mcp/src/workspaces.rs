//! The workspaces the server answers for.
//!
//! A language server is started for a workspace the first time a question concerns it, and stopped again when nothing has
//! asked it anything for a while (its index stays on disk, so the next start is quick).

use std::{
	path::{Path, PathBuf},
	sync::Arc,
	time::{Duration, Instant},
};

use anyhow::Result;
use lsp_client::LspClient;
use serde_json::{Map, Value};
use tokio::sync::Mutex;

/// How a language server is started: the same for every workspace.
pub struct Launch {
	pub command: String,
	pub args: Vec<String>,
	/// The directory for the indexes; every workspace gets a directory of its own below it.
	pub storage_path: Option<String>,
	pub licence_key: Option<String>,
}

struct Running {
	client: Arc<LspClient>,
	last_used: Instant,
}

struct Workspace {
	name: String,
	root: PathBuf,
	running: Mutex<Option<Running>>,
}

/// What the language server of a workspace is doing.
pub enum State {
	Stopped,
	Starting,
	Running { idle: Duration },
}

pub struct Workspaces {
	entries: Vec<Workspace>,
	launch: Launch,
}

/// The index directory of one workspace: a name made of its path, below `base`.
fn storage_dir(base: &str, root: &Path) -> String {
	let name: String = root
		.to_string_lossy()
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
				c
			} else {
				'-'
			}
		})
		.collect();
	format!("{}/{}", base.trim_end_matches('/'), name.trim_matches('-'))
}

impl Workspaces {
	/// The workspaces as (name, root); the first one is the default. A root that is listed twice counts once.
	pub fn new(workspaces: Vec<(String, PathBuf)>, launch: Launch) -> Self {
		let mut entries: Vec<Workspace> = Vec::new();
		for (name, root) in workspaces {
			if !entries.iter().any(|w| w.root == root) {
				entries.push(Workspace {
					name,
					root,
					running: Mutex::new(None),
				});
			}
		}
		Self { entries, launch }
	}

	/// The workspaces as (name, root), the default one first.
	pub fn list(&self) -> Vec<(&str, &Path)> {
		self
			.entries
			.iter()
			.map(|w| (w.name.as_str(), w.root.as_path()))
			.collect()
	}

	fn known(&self) -> String {
		self
			.entries
			.iter()
			.map(|w| format!("{}（{}）", w.name, w.root.display()))
			.collect::<Vec<_>>()
			.join("、")
	}

	/// A workspace by its root (the whole path), by its name, or by the name of its directory, in that order.
	fn by_name(&self, wanted: &str) -> Result<usize, String> {
		let path = Path::new(wanted);
		let canonical = path.canonicalize().ok();
		let exact = self
			.entries
			.iter()
			.position(|w| w.root == path || canonical.as_deref() == Some(w.root.as_path()));
		if let Some(index) = exact {
			return Ok(index);
		}
		let find = |same: &dyn Fn(&Workspace) -> bool| -> Vec<usize> {
			self
				.entries
				.iter()
				.enumerate()
				.filter(|(_, w)| same(w))
				.map(|(index, _)| index)
				.collect()
		};
		let mut found = find(&|w| w.name == wanted);
		if found.is_empty() {
			found = find(&|w| w.root.file_name().is_some_and(|n| n == wanted));
		}
		match found.as_slice() {
			[index] => Ok(*index),
			[] => Err(format!(
				"不明なワークスペース: {wanted}（使えるのは: {}）",
				self.known()
			)),
			_ => Err(format!(
				"{wanted} という名前のワークスペースが複数ある。パス全体で指定する（{}）",
				self.known()
			)),
		}
	}

	/// The workspace a question is about: the one that is named, else the one that holds the file, else the first.
	///
	/// An absolute path belongs to the deepest workspace above it. A relative path belongs to the first workspace where the file
	/// exists.
	///
	/// # Errors
	///
	/// Fails when the name matches no workspace, or several.
	pub fn pick(&self, workspace: Option<&str>, file: Option<&str>) -> Result<usize, String> {
		if let Some(name) = workspace.filter(|n| !n.is_empty()) {
			return self.by_name(name);
		}
		let Some(file) = file else {
			return Ok(0);
		};
		let path = Path::new(file);
		if path.is_absolute() {
			return Ok(
				self
					.entries
					.iter()
					.enumerate()
					.filter(|(_, w)| path.starts_with(&w.root))
					.max_by_key(|(_, w)| w.root.components().count())
					.map_or(0, |(index, _)| index),
			);
		}
		Ok(
			self
				.entries
				.iter()
				.position(|w| w.root.join(path).exists())
				.unwrap_or(0),
		)
	}

	async fn start(&self, workspace: &Workspace) -> Result<LspClient> {
		let mut options = Map::new();
		if let Some(base) = &self.launch.storage_path {
			options.insert(
				"storagePath".to_owned(),
				Value::String(storage_dir(base, &workspace.root)),
			);
		}
		if let Some(key) = &self.launch.licence_key {
			options.insert("licenceKey".to_owned(), Value::String(key.clone()));
		}
		LspClient::start(
			workspace.root.clone(),
			&self.launch.command,
			&self.launch.args,
			Value::Object(options),
		)
		.await
	}

	/// The language server of a workspace, started if it is not running.
	///
	/// # Errors
	///
	/// Fails when the language server cannot be started.
	pub async fn client(&self, index: usize) -> Result<Arc<LspClient>> {
		let workspace = &self.entries[index];
		let mut slot = workspace.running.lock().await;
		if let Some(running) = slot.as_mut()
			&& running.client.is_alive()
		{
			running.last_used = Instant::now();
			return Ok(Arc::clone(&running.client));
		}
		let client = Arc::new(self.start(workspace).await?);
		*slot = Some(Running {
			client: Arc::clone(&client),
			last_used: Instant::now(),
		});
		drop(slot);
		Ok(client)
	}

	/// Stop the language servers that have not been asked anything for `idle` (and the ones that have died). A server that
	/// is answering a question is left alone.
	pub async fn stop_idle(&self, idle: Duration) {
		for workspace in &self.entries {
			let mut slot = workspace.running.lock().await;
			let stale = slot.as_ref().is_some_and(|running| {
				!running.client.is_alive()
					|| (running.last_used.elapsed() >= idle && Arc::strong_count(&running.client) == 1)
			});
			if stale {
				slot.take();
			}
			drop(slot);
			if stale {
				eprintln!(
					"php-lsp-mcp: stopped the language server of {} (idle)",
					workspace.root.display()
				);
			}
		}
	}

	pub fn states(&self) -> Vec<(&str, &Path, State)> {
		self
			.entries
			.iter()
			.map(|workspace| {
				let state = workspace
					.running
					.try_lock()
					.map_or(State::Starting, |slot| {
						slot
							.as_ref()
							.filter(|running| running.client.is_alive())
							.map_or(State::Stopped, |running| State::Running {
								idle: running.last_used.elapsed(),
							})
					});
				(workspace.name.as_str(), workspace.root.as_path(), state)
			})
			.collect()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn launch() -> Launch {
		Launch {
			command: "unused".to_owned(),
			args: vec![],
			storage_path: None,
			licence_key: None,
		}
	}

	/// Named after the directories, as when the configuration gives no names.
	fn named(roots: Vec<PathBuf>) -> Vec<(String, PathBuf)> {
		roots
			.into_iter()
			.map(|root| {
				(
					root.file_name().unwrap().to_string_lossy().into_owned(),
					root,
				)
			})
			.collect()
	}

	fn touch(path: &Path) {
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		std::fs::write(path, "<?php\n").unwrap();
	}

	#[test]
	fn picks_the_workspace_of_a_question() {
		let base = std::env::temp_dir().join(format!("php-lsp-mcp-pick-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&base);
		let (a, b, inner) = (base.join("a"), base.join("b"), base.join("a/inner"));
		for dir in [&a, &b] {
			touch(&dir.join("both.php"));
		}
		touch(&b.join("only_b.php"));
		touch(&inner.join("deep.php"));
		let two = Workspaces::new(named(vec![a.clone(), b.clone()]), launch());
		// nothing says which: the first
		assert_eq!(two.pick(None, None), Ok(0));
		assert_eq!(two.pick(Some(""), Some("nope.php")), Ok(0));
		// by the name of the directory, or by the whole path
		assert_eq!(two.pick(Some("b"), None), Ok(1));
		assert_eq!(two.pick(Some(b.to_str().unwrap()), None), Ok(1));
		// a name beats the path of the file
		assert_eq!(two.pick(Some("b"), a.join("both.php").to_str()), Ok(1));
		assert!(two.pick(Some("c"), None).unwrap_err().contains("不明"));
		// an absolute path: the workspace above it
		assert_eq!(two.pick(None, b.join("both.php").to_str()), Ok(1));
		assert_eq!(two.pick(None, Some("/elsewhere/x.php")), Ok(0));
		// a relative path: the first workspace where the file exists
		assert_eq!(two.pick(None, Some("only_b.php")), Ok(1));
		assert_eq!(two.pick(None, Some("both.php")), Ok(0));
		// nested workspaces: the deepest one
		let nested = Workspaces::new(named(vec![a.clone(), inner.clone()]), launch());
		assert_eq!(nested.pick(None, inner.join("deep.php").to_str()), Ok(1));
		assert_eq!(nested.pick(None, a.join("both.php").to_str()), Ok(0));
		// a configured name comes before the name of a directory
		let renamed = Workspaces::new(
			vec![("b".to_owned(), a.clone()), ("front".to_owned(), b)],
			launch(),
		);
		assert_eq!(renamed.pick(Some("b"), None), Ok(0));
		assert_eq!(renamed.pick(Some("front"), None), Ok(1));
		assert_eq!(renamed.list()[1].0, "front");
		// two directories with the same name need the whole path
		let (x1, x2) = (base.join("one/x"), base.join("two/x"));
		touch(&x1.join("f.php"));
		touch(&x2.join("f.php"));
		let same = Workspaces::new(named(vec![x1, x2.clone()]), launch());
		assert!(same.pick(Some("x"), None).unwrap_err().contains("複数"));
		assert_eq!(same.pick(Some(x2.to_str().unwrap()), None), Ok(1));
		// a root listed twice counts once
		assert_eq!(
			Workspaces::new(named(vec![a.clone(), a]), launch())
				.list()
				.len(),
			1
		);
		let _ = std::fs::remove_dir_all(&base);
	}

	#[test]
	fn index_directories_are_named_after_the_path() {
		assert_eq!(
			storage_dir("/cache/lsp/", Path::new("/home/me/work/app_one")),
			"/cache/lsp/home-me-work-app_one"
		);
		assert_ne!(
			storage_dir("/c", Path::new("/a/x")),
			storage_dir("/c", Path::new("/b/x"))
		);
	}
}
