//! `js-tags-scan [--root DIR] [FILE ...]`: one JSON object per tag site (see docs/js-tags.md).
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
	while let Some(arg) = args.next() {
		if arg == "--root" {
			root = PathBuf::from(args.next().expect("--root needs a directory"));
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
	let stdout = std::io::stdout();
	let mut out = stdout.lock();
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
		let mut last_line = 0;
		let mut ordinal = 0;
		for record in js_tags::scan_file(&cfg, &rel) {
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
