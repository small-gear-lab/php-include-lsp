//! Dev tool for the parity check with `bin/index.py` (see `test/index_parity.py`): builds the index of the repository and
//! prints includers, include targets, variable origins and include trees for (a sample of) its files.

use include_index::{Flow, Index, Node};
use include_resolver::Label;
use std::time::{Duration, Instant};

const fn label(l: Label) -> &'static str {
	l.as_str()
}

fn flow(f: &Flow) -> String {
	match f {
		Flow::Own(file, l) => format!("own|{file}:{l}"),
		Flow::Inherited(file, l) => format!("inherited|{file}:{l}"),
		Flow::Maybe(file, l) => format!("maybe|{file}:{l}"),
		Flow::Missing(n) => format!("missing|{n}"),
		Flow::Drop => "drop|-".to_owned(),
		Flow::Unknown => "unknown|-".to_owned(),
		Flow::Keep => "keep|-".to_owned(),
		Flow::Undefined => "undefined|-".to_owned(),
	}
}

fn walk(node: &Node, which: &str, depth: usize, path: &str) {
	println!(
		"T|{path}|{which}|{depth}|{}|{}|{}|{}",
		node.file,
		node.label.map_or("-", label),
		node.line.map_or_else(|| "-".to_owned(), |l| l.to_string()),
		node.more
	);
	for child in &node.children {
		walk(child, which, depth + 1, path);
	}
}

/// `PROBE_ONLY=path:line:name` (1-based line): one query, timed twice. `PROBE_COVERAGE_INHERITED`: the variables that the includers
/// of every 20th file define (the questions that a template raises), with the time of `classify` for comparison. Otherwise: the
/// variables that every file defines at file level.
fn coverage_probe(index: &Index) {
	if let Ok(one) = std::env::var("PROBE_ONLY") {
		let mut parts = one.rsplitn(3, ':');
		let (name, line, path) = (
			parts.next().unwrap_or(""),
			parts.next().unwrap_or("1"),
			parts.next().unwrap_or(""),
		);
		let line = line.parse::<usize>().unwrap_or(1).saturating_sub(1);
		for pass in 1..=2 {
			let t = Instant::now();
			let c = index.coverage(path, line, name, false);
			eprintln!(
				"pass {pass}: {:?} {} unknown={}",
				t.elapsed(),
				c.state.as_str(),
				c.unknown
			);
		}
		return;
	}
	let inherited = std::env::var_os("PROBE_COVERAGE_INHERITED").is_some();
	let mut files = index.list_files();
	files.sort();
	let (mut queries, mut slowest) = (0_u32, (Duration::ZERO, String::new()));
	let (mut classify_time, mut coverage_time) = (Duration::ZERO, Duration::ZERO);
	let started = Instant::now();
	for path in files.iter().step_by(if inherited { 20 } else { 1 }) {
		// (line, name) of the questions
		let mut asks: Vec<(usize, String)> = Vec::new();
		if inherited {
			let mut names = std::collections::BTreeSet::new();
			for r in index.includers_of(path) {
				for (scope, name) in index.get_parse(&r.src).defs.keys() {
					if *scope == r.inc.scope {
						names.insert(name.clone());
					}
				}
			}
			asks.extend(
				names
					.into_iter()
					.take(40)
					.map(|name| (usize::MAX / 2, name)),
			);
		} else {
			let parsed = index.get_parse(path);
			let mut defs: Vec<_> = parsed
				.defs
				.iter()
				.filter(|((scope, _), _)| *scope == 0)
				.collect();
			defs.sort();
			asks.extend(
				defs
					.into_iter()
					.map(|((_, name), row)| (*row, name.clone())),
			);
		}
		for (line, name) in asks {
			if inherited {
				let t = Instant::now();
				let _ = index.classify(path, line, &name);
				classify_time += t.elapsed();
			}
			let t = Instant::now();
			let c = index.coverage(path, line, &name, false);
			let took = t.elapsed();
			coverage_time += took;
			queries += 1;
			if took > slowest.0 {
				slowest = (took, format!("{path}:{} ${name}", line.saturating_add(1)));
			}
			println!(
				"V|{path}|{line}|{name}|{}|{}|{}|{}|{}|{}",
				c.state.as_str(),
				c.defined,
				c.undefined,
				c.undefined_confirmed,
				c.unknown,
				u8::from(c.truncated)
			);
		}
	}
	eprintln!(
		"coverage: {queries} queries in {:?} (coverage {coverage_time:?}, classify {classify_time:?}); slowest {:?} ({})",
		started.elapsed(),
		slowest.0,
		slowest.1
	);
}

fn main() {
	let root = std::env::args().nth(1).expect("usage: index_probe ROOT");
	let started = Instant::now();
	let mut index = Index::new(&root);
	index.build();
	eprintln!("build: {:?}", started.elapsed());
	let threads = std::env::var("PROBE_THREADS")
		.ok()
		.and_then(|v| v.parse().ok())
		.unwrap_or(0);
	let parse_started = Instant::now();
	index.parse_all(threads);
	eprintln!(
		"parse_all ({threads} threads, 0 = one per CPU): {:?}",
		parse_started.elapsed()
	);
	if std::env::var_os("PROBE_PARSE_ONLY").is_some() {
		return;
	}
	if std::env::var_os("PROBE_COVERAGE").is_some() {
		// not part of the parity check (the Python code has no counterpart): the include contexts of variables, with the time
		// they took
		coverage_probe(&index);
		return;
	}
	let mut timing = [Duration::ZERO; 4];
	let mut files = index.list_files();
	files.sort();
	for (n, path) in files.iter().enumerate() {
		let t = Instant::now();
		for r in index.includers_of(path) {
			println!(
				"A|{path}|{}|{}|{}|{}",
				r.src,
				r.inc.line,
				r.inc.col,
				label(r.label)
			);
		}
		timing[0] += t.elapsed();
		let t = Instant::now();
		for inc in index.includes_of(path).iter() {
			let (targets, vague) = index.targets_of(inc);
			let targets: Vec<String> = targets
				.iter()
				.map(|(p, l)| format!("{p}|{}", label(*l)))
				.collect();
			println!(
				"R|{path}|{}|{}|{}|{}|{}|{}",
				inc.line,
				inc.col,
				inc.scope,
				u8::from(inc.known()),
				u8::from(vague),
				targets.join(",")
			);
		}
		timing[1] += t.elapsed();
		let t = Instant::now();
		if n % 10 == 0 {
			let parsed = index.get_parse(path);
			let mut defs: Vec<_> = parsed.defs.iter().collect();
			defs.sort();
			for ((_, name), row) in defs {
				println!(
					"O|{path}|{row}|{name}|{}",
					flow(&index.origin(path, *row, name))
				);
				println!(
					"C|{path}|{row}|{name}|{}",
					flow(&index.classify(path, *row, name))
				);
			}
		}
		timing[2] += t.elapsed();
		let t = Instant::now();
		if n % 50 == 0 {
			let (down, up) = index.tree(path, 3, 30, 300);
			walk(&down, "down", 0, path);
			walk(&up, "up", 0, path);
		}
		timing[3] += t.elapsed();
	}
	eprintln!(
		"includers: {:?}, includes/targets: {:?}, origin/classify: {:?}, tree: {:?}",
		timing[0], timing[1], timing[2], timing[3]
	);
}
