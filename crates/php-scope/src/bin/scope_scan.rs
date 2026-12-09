//! Dev tool for the parity check with `bin/scope_ts.py` (see `test/scope_parity.py`).

fn main() {
	for path in std::env::args().skip(1) {
		let Ok(bytes) = std::fs::read(&path) else {
			continue;
		};
		let text = String::from_utf8_lossy(&bytes);
		let result = php_scope::parse(text.as_bytes());
		for (id, start, end) in &result.scopes {
			println!("{path}|S|{id}|{start}|{end}");
		}
		let mut defs: Vec<_> = result.defs.iter().collect();
		defs.sort();
		for ((scope, name), row) in defs {
			println!("{path}|D|{scope}|{name}|{row}");
		}
		for (row, col, scope) in &result.includes {
			println!("{path}|I|{row}|{col}|{scope}");
		}
	}
}
