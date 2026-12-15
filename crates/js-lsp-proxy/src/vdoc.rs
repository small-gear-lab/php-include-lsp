//! The virtual document: what a JavaScript language server is shown instead of a `.tpl` / `.php` file.
//!
//! It is the file itself with everything but the bodies of the inline scripts written over with spaces. Every character
//! keeps its line and its column (in UTF-16 units, as LSP counts them), so a position in the virtual document is the same
//! position in the file and no mapping is needed in either direction.
//!
//! A PHP island inside a script is written over too: with `0` and spaces when it prints something (`var a = <?= $x ?>;`
//! stays valid JavaScript), with spaces when it is code (`<?php if ($a) { ?>`).

use js_tags::InlineScript;

fn blank(c: char, out: &mut String) {
	if c == '\n' || c == '\r' {
		out.push(c);
	} else {
		out.extend(std::iter::repeat_n(' ', c.len_utf16()));
	}
}

/// The virtual document of `src`, given its inline scripts (see `js_tags::inline_scripts`).
#[must_use]
pub fn virtual_text(src: &str, scripts: &[InlineScript]) -> String {
	let bodies: Vec<_> = scripts.iter().map(|s| s.body.clone()).collect();
	let islands: Vec<_> = scripts.iter().flat_map(|s| s.islands.iter()).collect();
	let (mut body_at, mut island_at) = (0, 0);
	let mut out = String::with_capacity(src.len());
	for (i, c) in src.char_indices() {
		while body_at < bodies.len() && bodies[body_at].end <= i {
			body_at += 1;
		}
		while island_at < islands.len() && islands[island_at].range.end <= i {
			island_at += 1;
		}
		let island = islands
			.get(island_at)
			.filter(|island| island.range.start <= i);
		let in_body = bodies.get(body_at).is_some_and(|b| b.start <= i);
		if island.is_some_and(|island| island.prints && island.range.start == i) {
			out.push('0');
		} else if island.is_none() && in_body {
			out.push(c);
		} else {
			blank(c, &mut out);
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	fn utf16_columns(text: &str) -> Vec<usize> {
		text.split('\n').map(|l| l.encode_utf16().count()).collect()
	}

	#[test]
	fn every_line_and_column_is_kept() {
		let src = "<p>日本語 😀</p>\n<script>\nvar a = <?php echo json_encode($x); ?>;\n<?php if ($y) { ?>b();<?php } ?>\nfoo(a);\n</script>\n<p>おわり</p>";
		let virt = virtual_text(src, &js_tags::inline_scripts(src));
		assert_eq!(utf16_columns(&virt), utf16_columns(src));
	}

	#[test]
	fn only_the_script_is_left_and_islands_are_written_over() {
		let src = "<p>x</p>\n<script>\nvar a = <?php echo $x; ?>;\n<?php if ($y) { ?>b();<?php } ?>\nfoo(a);\n</script>\n";
		let virt = virtual_text(src, &js_tags::inline_scripts(src));
		let lines: Vec<&str> = virt.lines().map(str::trim_end).collect();
		assert_eq!(lines[0], "");
		assert_eq!(lines[1], "");
		// `0` takes the place of the printing island, the rest of the island is spaces, the `;` after it is kept
		assert!(lines[2].starts_with("var a = 0 "), "{:?}", lines[2]);
		assert!(lines[2].ends_with(';'));
		assert_eq!(lines[2].len(), "var a = <?php echo $x; ?>;".len());
		assert_eq!(lines[3].trim(), "b();");
		assert_eq!(lines[4], "foo(a);");
	}

	#[test]
	fn a_file_without_inline_scripts_is_blank() {
		let src = "<p>x</p>\n<?php echo 1; ?>\n";
		let virt = virtual_text(src, &js_tags::inline_scripts(src));
		assert!(virt.chars().all(|c| c == ' ' || c == '\n'));
		assert_eq!(virt.len(), src.len());
	}
}
