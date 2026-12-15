//! The pages of a repository, asked of the resident daemon (the include index is the one the PHP proxy and the MCP tools share).
//!
//! While the daemon is still building the index its answers are provisional (`meta.provisional`): the proxy says so (see
//! `Pages::provisional`) and asks again when the index is ready.

use std::{
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use include_client::Client;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

use crate::proxy::{Page, Pages};

/// How long a request waits for an index that is being built, before it is answered from what is there.
pub const READY_WAIT: Duration = Duration::from_secs(1);

pub struct RepoPages {
	repo: PathBuf,
	client: Arc<Client>,
	runtime: Runtime,
	ready_wait: Duration,
	/// the progress `(done, total)` of the index when the last answer came from one that is being built
	provisional: Option<(u64, u64)>,
}

impl RepoPages {
	/// # Panics
	///
	/// Panics if the runtime of the client cannot be created.
	#[must_use]
	pub fn new(client: Arc<Client>, ready_wait: Duration) -> Self {
		Self {
			repo: PathBuf::new(),
			client,
			runtime: Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("the runtime starts"),
			ready_wait,
			provisional: None,
		}
	}

	/// One request about a repository-relative file; None when the daemon cannot answer (no mapping file, no daemon).
	fn ask(&mut self, method: &str, rel: &str) -> Option<Value> {
		let path = self.repo.join(rel).to_string_lossy().into_owned();
		let (client, wait) = (Arc::clone(&self.client), self.ready_wait);
		let reply = self.runtime.block_on(async move {
			client
				.call(
					"wait",
					json!({"path": path, "timeout": wait.as_secs_f64()}),
					wait + Duration::from_secs(10),
				)
				.await?;
			client
				.call(method, json!({"path": path}), Duration::from_secs(120))
				.await
		});
		let reply = reply.ok()?;
		self.provisional = reply.provisional().then(|| reply.progress());
		Some(reply.result)
	}

	fn strings(value: &Value) -> Vec<String> {
		value
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|v| v.as_str().map(str::to_owned))
			.collect()
	}
}

impl Pages for RepoPages {
	fn start(&mut self, repo: &Path) {
		repo.clone_into(&mut self.repo);
		// the daemon starts indexing at once, before the first question
		let (client, folder) = (
			Arc::clone(&self.client),
			repo.to_string_lossy().into_owned(),
		);
		let _ = self.runtime.block_on(async move {
			client
				.call("open", json!({"folder": folder}), Duration::from_secs(30))
				.await
		});
	}

	fn page_for(&mut self, rel: &str) -> Option<Page> {
		let entry = Self::strings(&self.ask("js_entries", rel)?["entries"])
			.into_iter()
			.next()?;
		self.page_of(&entry)
	}

	fn page_of(&mut self, entry: &str) -> Option<Page> {
		let page = self.ask("page_scripts", entry)?;
		Some(Page {
			entry: entry.to_owned(),
			scripts: Self::strings(&page["scripts"]),
			templates: Self::strings(&page["templates"]),
			members: Self::strings(&page["members"]),
		})
	}

	fn entries_of(&mut self, rel: &str) -> Vec<String> {
		self
			.ask("js_entries", rel)
			.map_or_else(Vec::new, |reply| Self::strings(&reply["entries"]))
	}

	fn provisional(&mut self) -> Option<(u64, u64)> {
		self.provisional
	}
}
