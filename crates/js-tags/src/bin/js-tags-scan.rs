//! `js-tags-scan [--root DIR] [--no-reach] [FILE ...]`: one JSON object per tag site (see docs/js-tags.md).
//! `reach` needs the include index of the repository, which takes a few seconds to build: `--no-reach` leaves it out.
//! Without FILE it reads the `*.php` and `*.tpl` files `git ls-files` lists in DIR.

use std::{
	io::Write,
	path::{Path, PathBuf},
	process::Command,
};

fn main() {
	let mut args = std::env::args().skip(1);
	let mut root = PathBuf::from(".");
	let mut files: Vec<String> = Vec::new();
	let mut with_reach = true;
	while let Some(arg) = args.next() {
		if arg == "--root" {
			root = PathBuf::from(args.next().expect("--root needs a directory"));
		} else if arg == "--no-reach" {
			with_reach = false;
		} else {
			files.push(arg);
		}
	}
	let root = root.canonicalize().expect("the root exists");
	let root_str = root.to_string_lossy().into_owned();
	let cfg = js_tags::Config::load(&format!("{root_str}/x")).unwrap_or_else(|| {
		eprintln!("no .intelephense-inject.json above {root_str}: no variables, no classes");
		js_tags::Config {
			root: root_str.clone(),
			..js_tags::Config::default()
		}
	});
	if files.is_empty() {
		let listed = Command::new("git")
			.args(["-C", &root_str, "ls-files", "-z", "--", "*.php", "*.tpl"])
			.output()
			.expect("git runs");
		if !listed.status.success() {
			eprintln!(
				"git ls-files failed in {root_str}: {}",
				String::from_utf8_lossy(&listed.stderr).trim()
			);
			std::process::exit(1);
		}
		files = String::from_utf8_lossy(&listed.stdout)
			.split('\0')
			.filter(|f| !f.is_empty())
			.map(str::to_owned)
			.collect();
	}
	let mut index = js_tags::Index::new(&cfg.root);
	if with_reach {
		index.build();
	}
	let store = js_tags::Store::new(cfg.clone());
	// all the files first: a call of a helper function is tied to the tags the function writes, which may be in another file
	let mut scans: Vec<(String, Vec<js_tags::Record>)> = Vec::new();
	for file in files {
		// the files are relative to --root, but the records are relative to the root of the mapping file
		let abs = if Path::new(&file).is_absolute() {
			PathBuf::from(&file)
		} else {
			root.join(&file)
		};
		let rel = abs
			.strip_prefix(&cfg.root)
			.map_or_else(|_| file.clone(), |p| p.to_string_lossy().into_owned());
		let records = store.get(&rel).records.clone();
		scans.push((rel, records));
	}
	let helpers = js_tags::HelperIndex::new(scans.iter().flat_map(|(_, records)| records.iter()));
	let (annotator_helpers, plain_helpers) = if with_reach {
		(helpers, js_tags::HelperIndex::default())
	} else {
		(js_tags::HelperIndex::default(), helpers)
	};
	// with the include index: the pages, the printers of the arrays; without it only the helpers are tied
	let mut annotator =
		with_reach.then(|| js_tags::Annotator::new(&store, &index, annotator_helpers));
	let stdout = std::io::stdout();
	let mut out = stdout.lock();
	for (rel, mut records) in scans {
		let mut last_line = 0;
		let mut ordinal = 0;
		if let Some(annotator) = annotator.as_mut() {
			annotator.annotate(&rel, &mut records);
		} else {
			plain_helpers.link(&mut records);
		}
		for record in records {
			ordinal = if record.line == last_line {
				ordinal + 1
			} else {
				0
			};
			last_line = record.line;
			if writeln!(out, "{}", record.to_json(ordinal)).is_err() {
				return;
			}
		}
	}
}
