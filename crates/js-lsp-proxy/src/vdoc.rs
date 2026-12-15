//! The virtual document: what a JavaScript language server is shown instead of a `.tpl` / `.php` file.
//!
//! It is the file itself with everything but the bodies of the inline scripts written over with spaces. Every character
//! keeps its line and its column (in UTF-16 units, as LSP counts them), so a position in the virtual document is the same
//! position in the file and no mapping is needed in either direction.
//!
//! A PHP island inside a script is written over too: with `0` and spaces when it prints something (`var a = <?= $x ?>;`
//! stays valid JavaScript), with spaces when it is code (`<?php if ($a) { ?>`).

use js_tags::{InlineScript, ScriptKind};

fn blank(c: char, out: &mut String) {
	if c == '\n' || c == '\r' {
		out.push(c);
	} else {
		out.extend(std::iter::repeat_n(' ', c.len_utf16()));
	}
}

/// The characters an HTML entity in an attribute stands for; the entity is written as the character and spaces for the rest of its length.
const ENTITIES: [(&str, char); 7] = [
	("&quot;", '"'),
	("&amp;", '&'),
	("&lt;", '<'),
	("&gt;", '>'),
	("&#39;", '\''),
	("&#34;", '"'),
	("&apos;", '\''),
];

/// The virtual document of `src`, given its pieces of JavaScript (see `js_tags::inline_scripts`).
#[must_use]
pub fn virtual_text(src: &str, scripts: &[InlineScript]) -> String {
	let bodies: Vec<_> = scripts.iter().map(|s| (s.body.clone(), s.kind)).collect();
	let islands: Vec<_> = scripts.iter().flat_map(|s| s.islands.iter()).collect();
	// after the code of an attribute `;` takes the place of the closing quote, so that two handlers cannot run together
	let semicolons: Vec<usize> = scripts
		.iter()
		.filter(|s| {
			s.kind != ScriptKind::Inline && matches!(src.as_bytes().get(s.body.end), Some(b'"' | b'\''))
		})
		.map(|s| s.body.end)
		.collect();
	let (mut body_at, mut island_at, mut skip) = (0, 0, 0);
	let mut out = String::with_capacity(src.len());
	for (i, c) in src.char_indices() {
		while body_at < bodies.len() && bodies[body_at].0.end <= i {
			body_at += 1;
		}
		while island_at < islands.len() && islands[island_at].range.end <= i {
			island_at += 1;
		}
		let island = islands
			.get(island_at)
			.filter(|island| island.range.start <= i);
		let body = bodies.get(body_at).filter(|(range, _)| range.start <= i);
		if skip > 0 {
			skip -= 1; // the rest of an entity that was written as one character
			out.push(' ');
		} else if island.is_some_and(|island| island.prints && island.range.start == i) {
			out.push('0');
		} else if semicolons.binary_search(&i).is_ok() {
			out.push(';');
		} else if island.is_none() && body.is_some() {
			let entity = body
				.filter(|(_, kind)| *kind != ScriptKind::Inline)
				.and_then(|_| ENTITIES.iter().find(|(text, _)| src[i..].starts_with(text)));
			if let Some((text, decoded)) = entity {
				out.push(*decoded);
				skip = text.len() - 1;
			} else {
				out.push(c);
			}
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
	fn event_attributes_become_statements_with_their_positions_kept() {
		let src = "<a onclick=\"show(&quot;x&quot;)\" onmouseover='hover(1)'>日本</a>\n<a href=\"javascript:go(<?= $id ?>)\">z</a>";
		let virt = virtual_text(src, &js_tags::inline_scripts(src));
		assert_eq!(utf16_columns(&virt), utf16_columns(src));
		let lines: Vec<&str> = virt.lines().collect();
		let first = lines[0].trim();
		// the entities are written back as characters, `;` takes the place of the closing quote
		// (an entity is one character and spaces, which are fine between the tokens of JavaScript)
		assert_eq!(
			first.split_whitespace().collect::<String>(),
			"show(\"x\");hover(1);"
		);
		assert!(lines[1].trim().starts_with("go(0"), "{:?}", lines[1]);
		assert!(lines[1].trim().ends_with(");"));
		// the code starts where it starts in the file
		assert_eq!(lines[0].find("show("), src.find("show("));
	}

	#[test]
	fn a_file_without_inline_scripts_is_blank() {
		let src = "<p>x</p>\n<?php echo 1; ?>\n";
		let virt = virtual_text(src, &js_tags::inline_scripts(src));
		assert!(virt.chars().all(|c| c == ' ' || c == '\n'));
		assert_eq!(virt.len(), src.len());
	}
}
