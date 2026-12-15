//! The pages of a repository, from the include graph of `include-index` and the scripts that `js-tags` finds.
//!
//! The graph is built when the first page is asked for (a few seconds for a large repository), not at the start.

use std::{
	collections::{BTreeSet, HashMap},
	path::{Path, PathBuf},
};

use js_tags::{Config, Index, PageCache, ReachCache, Store};

use crate::{
	mirror::is_template,
	proxy::{Page, Pages},
};

/// The most entry points that are listed for a script.
const MAX_ENTRIES: usize = 20;

struct Built {
	store: &'static Store,
	index: &'static Index,
	pages: PageCache<'static>,
	reach: ReachCache<'static>,
	/// script -> the files that load it; read from the whole repository when a script is asked about
	loaders: Option<HashMap<String, Vec<String>>>,
}

#[derive(Default)]
pub struct RepoPages {
	repo: PathBuf,
	built: Option<Built>,
}

impl RepoPages {
	#[must_use]
	pub fn new() -> Self {
		Self::default()
	}

	fn built(&mut self) -> &mut Built {
		let repo = &self.repo;
		self.built.get_or_insert_with(|| {
			let root = repo.to_string_lossy().into_owned();
			let cfg = Config::load(&format!("{root}/x")).unwrap_or_else(|| Config {
				root: root.clone(),
				..Config::default()
			});
			// the index lives as long as the proxy does
			let store: &'static Store = Box::leak(Box::new(Store::new(cfg)));
			let mut index = Index::new(&store.cfg().root);
			index.build();
			let index: &'static Index = Box::leak(Box::new(index));
			Built {
				store,
				index,
				pages: PageCache::new(index, store),
				reach: ReachCache::new(index),
				loaders: None,
			}
		})
	}
}

impl Built {
	fn loaders_of(&mut self, script: &str) -> Vec<String> {
		if self.loaders.is_none() {
			let root = format!("{}/", self.store.cfg().root);
			let mut map: HashMap<String, Vec<String>> = HashMap::new();
			for file in self.index.list_files() {
				let Some(rel) = file.strip_prefix(&root) else {
					continue;
				};
				for record in &self.store.get(rel).records {
					if let Some(path) = record.src.as_ref().and_then(|s| s.local_path.clone()) {
						let sites = map.entry(path).or_default();
						if !sites.iter().any(|s| s == rel) {
							sites.push(rel.to_owned());
						}
					}
				}
			}
			self.loaders = Some(map);
		}
		self
			.loaders
			.as_ref()
			.and_then(|map| map.get(script))
			.cloned()
			.unwrap_or_default()
	}

	/// The entry points of a file: the pages above a template, the pages of the files that load a script.
	fn entries_of(&mut self, rel: &str) -> Vec<String> {
		let sources = if is_template(Path::new(rel)) {
			vec![rel.to_owned()]
		} else {
			self.loaders_of(rel)
		};
		let mut entries = BTreeSet::new();
		for source in sources {
			let reach = self.reach.reach(&source);
			if reach.pages == 0 {
				entries.insert(source);
			}
			entries.extend(reach.entries);
		}
		entries.into_iter().take(MAX_ENTRIES).collect()
	}
}

impl Pages for RepoPages {
	fn start(&mut self, repo: &Path) {
		repo.clone_into(&mut self.repo);
	}

	fn page_for(&mut self, rel: &str) -> Option<Page> {
		let entry = self.built().entries_of(rel).into_iter().next()?;
		self.page_of(&entry)
	}

	fn page_of(&mut self, entry: &str) -> Option<Page> {
		let set = self.built().pages.page_set(entry);
		Some(Page {
			entry: set.entry,
			scripts: set.scripts,
			templates: set.templates,
		})
	}

	fn entries_of(&mut self, rel: &str) -> Vec<String> {
		self.built().entries_of(rel)
	}
}
