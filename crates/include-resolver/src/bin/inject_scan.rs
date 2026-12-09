//! Dev tool for the parity check with `bin/inject.py` (see `test/inject_parity.py`): prints, for every line of the given
//! files that holds an include statement, what `scan_line` returns.

use include_resolver::{Mapping, constants_for, find_config, scan_line, wrappers_of};

fn main() {
	for path in std::env::args().skip(1) {
		let Ok(bytes) = std::fs::read(&path) else {
			continue;
		};
		let text = String::from_utf8_lossy(&bytes);
		let mapping = match find_config(&path) {
			Some((root, cfg)) => Mapping {
				constants: constants_for(&root, &cfg, &path),
				wrappers: wrappers_of(&cfg),
				root: Some(root),
			},
			None => Mapping::default(),
		};
		for (number, line) in text.split('\n').enumerate() {
			let line = line.trim_end_matches('\r');
			if !line.contains("include") && !line.contains("require") {
				continue;
			}
			for s in scan_line(&path, line, &mapping) {
				let fmt = |items: &[(String, include_resolver::Label)]| {
					items
						.iter()
						.map(|(p, l)| format!("{p}|{}", l.as_str()))
						.collect::<Vec<_>>()
						.join(",")
				};
				println!(
					"{path}:{number}:{}:{}:E[{}]:P[{}]",
					s.start,
					s.end,
					fmt(&s.exact),
					fmt(&s.patterns)
				);
			}
		}
	}
}
