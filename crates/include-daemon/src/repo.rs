//! One repository: its index, built in the background while requests are already answered (provisionally).

use std::{
	sync::{
		Arc, Mutex, RwLock,
		atomic::{AtomicBool, AtomicUsize, Ordering},
		mpsc,
	},
	thread,
	time::{Duration, Instant},
};

use include_index::{Index, Scan};
use js_tags::{Config, Store};
use serde_json::{Value, json};

/// How many scanned files are put into the index under one write lock.
const BATCH: usize = 64;

pub struct Repo {
	pub root: String,
	pub index: RwLock<Index>,
	total: AtomicUsize,
	done: AtomicUsize,
	ready: AtomicBool,
	parsed: AtomicUsize,
	warm: AtomicBool,
	/// what is read from the files for the questions about script tags (`js_tags`, `who_loads_js`, `page_scripts`)
	pub js: Store,
	js_warm: AtomicBool,
	/// held while every file is read into `js`, so that two requests do not read the repository twice
	js_lock: Mutex<()>,
}

impl Repo {
	/// Create the repository and start building its index on background threads.
	pub fn open(root: &str) -> Arc<Self> {
		let repo = Arc::new(Self {
			root: root.to_owned(),
			index: RwLock::new(Index::new(root)),
			total: AtomicUsize::new(0),
			done: AtomicUsize::new(0),
			ready: AtomicBool::new(false),
			parsed: AtomicUsize::new(0),
			warm: AtomicBool::new(false),
			js: Store::new(
				Config::load(&format!("{root}/x")).unwrap_or_else(|| Config {
					root: root.to_owned(),
					..Config::default()
				}),
			),
			js_warm: AtomicBool::new(false),
			js_lock: Mutex::new(()),
		});
		let worker = Arc::clone(&repo);
		thread::spawn(move || worker.build());
		repo
	}

	/// The include edges of every file are in the index (the syntax trees may still be read in the background).
	pub fn is_ready(&self) -> bool {
		self.ready.load(Ordering::SeqCst)
	}

	/// The syntax tree of every file has been read.
	pub fn is_warm(&self) -> bool {
		self.warm.load(Ordering::SeqCst)
	}

	pub fn file_count(&self) -> usize {
		self.index.read().unwrap().file_count()
	}

	/// What every reply says about the index it was computed from. While the edges are being read the answers are
	/// `provisional`: files that are not read yet are missing from them.
	pub fn meta(&self) -> Value {
		let (done, total) = (
			self.done.load(Ordering::SeqCst),
			self.total.load(Ordering::SeqCst),
		);
		json!({
			"root": self.root,
			"state": if self.is_ready() { "ready" } else { "indexing" },
			"provisional": !self.is_ready(),
			"progress": { "done": done, "total": total },
			"warm": self.is_warm(),
			"js_warm": self.js_warm.load(Ordering::SeqCst),
		})
	}

	/// The repository-relative PHP files and templates of the index.
	pub fn js_files(index: &Index, root: &str) -> Vec<String> {
		let prefix = format!("{root}/");
		index
			.files_by_size()
			.iter()
			.filter_map(|path| path.strip_prefix(&prefix))
			.map(str::to_owned)
			.collect()
	}

	/// Read every file of the repository into `js` (once; a request that needs it waits for the one that is doing it).
	pub fn warm_js(&self) {
		let _held = self.js_lock.lock().unwrap();
		if self.js_warm.load(Ordering::SeqCst) {
			return;
		}
		let started = Instant::now();
		// while the index is being built its list of files is not complete: what is read now is read again by the next request (a file that
		// has not changed is not read twice), and the files are all read only once the list is whole
		let complete = self.is_ready();
		let files = Self::js_files(&self.index.read().unwrap(), &self.root);
		let next = AtomicUsize::new(0);
		thread::scope(|scope| {
			for _ in 0..Self::threads() {
				let (files, next) = (&files, &next);
				scope.spawn(move || {
					loop {
						let i = next.fetch_add(1, Ordering::Relaxed);
						let Some(rel) = files.get(i) else { break };
						self.js.get(rel);
					}
				});
			}
		});
		self.js_warm.store(complete, Ordering::SeqCst);
		eprintln!(
			"daemon: {}: script tags read in {:?}{}",
			self.root,
			started.elapsed(),
			if complete {
				""
			} else {
				" (the index was not ready: they are read again)"
			}
		);
	}

	pub fn progress(&self) -> Value {
		json!({ "done": self.done.load(Ordering::SeqCst), "total": self.total.load(Ordering::SeqCst), "parsed": self.parsed.load(Ordering::SeqCst) })
	}

	/// Wait until the edges are indexed (polling; the wait is short and rare).
	pub fn wait_ready(&self, timeout: Duration) -> bool {
		let begin = Instant::now();
		while !self.is_ready() {
			if begin.elapsed() >= timeout {
				return false;
			}
			thread::sleep(Duration::from_millis(20));
		}
		true
	}

	/// A request about `path` while the index is still being built: read that file now, so that its own edges are there.
	pub fn ensure_scanned(&self, path: &str) {
		if self.is_ready() || self.index.read().unwrap().is_indexed(path) {
			return;
		}
		let scan = self.index.read().unwrap().scan_file(path);
		self.index.write().unwrap().apply(path, scan);
	}

	fn threads() -> usize {
		thread::available_parallelism().map_or(1, usize::from)
	}

	fn build(&self) {
		let started = Instant::now();
		let files = self.index.read().unwrap().list_files();
		self.total.store(files.len(), Ordering::SeqCst);
		// A test knob: slow the build down so that a test can ask while it is in progress.
		let delay = std::env::var("PHP_INCLUDE_LSP_BUILD_DELAY_MS")
			.ok()
			.and_then(|v| v.parse::<u64>().ok())
			.map(Duration::from_millis);

		// Files are read on several threads (no lock needed), and put into the index in batches under a short write lock.
		let next = AtomicUsize::new(0);
		let (sender, receiver) = mpsc::sync_channel::<(String, Scan)>(4 * BATCH);
		thread::scope(|scope| {
			for _ in 0..Self::threads() {
				let sender = sender.clone();
				let (files, next) = (&files, &next);
				scope.spawn(move || {
					loop {
						let i = next.fetch_add(1, Ordering::Relaxed);
						let Some(path) = files.get(i) else { break };
						let scan = self.index.read().unwrap().scan_file(path);
						if sender.send((path.clone(), scan)).is_err() {
							break;
						}
					}
				});
			}
			drop(sender);
			let mut batch: Vec<(String, Scan)> = Vec::with_capacity(BATCH);
			let flush = |batch: &mut Vec<(String, Scan)>| {
				if batch.is_empty() {
					return;
				}
				let count = batch.len();
				let mut index = self.index.write().unwrap();
				for (path, scan) in batch.drain(..) {
					index.apply(&path, scan);
				}
				drop(index);
				self.done.fetch_add(count, Ordering::SeqCst);
				if let Some(delay) = delay {
					thread::sleep(delay);
				}
			};
			for item in receiver {
				batch.push(item);
				if batch.len() >= BATCH {
					flush(&mut batch);
				}
			}
			flush(&mut batch);
		});
		self.ready.store(true, Ordering::SeqCst);
		eprintln!(
			"daemon: {}: {} files indexed in {:?}",
			self.root,
			self.file_count(),
			started.elapsed()
		);

		// Then read the syntax trees, the biggest files first. A request for a file that is being read waits for it.
		let order = self.index.read().unwrap().files_by_size();
		let next = AtomicUsize::new(0);
		thread::scope(|scope| {
			for _ in 0..Self::threads() {
				let (order, next) = (&order, &next);
				scope.spawn(move || {
					loop {
						let i = next.fetch_add(1, Ordering::Relaxed);
						let Some(path) = order.get(i) else { break };
						self.index.read().unwrap().get_parse(path);
						self.parsed.fetch_add(1, Ordering::Relaxed);
					}
				});
			}
		});
		self.warm.store(true, Ordering::SeqCst);
		eprintln!(
			"daemon: {}: syntax trees read in {:?}",
			self.root,
			started.elapsed()
		);
		self.warm_js();
	}
}
