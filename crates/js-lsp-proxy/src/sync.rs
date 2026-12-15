//! The incremental text synchronization of LSP: a change of a document is a range and the text that replaces it.
//!
//! The client is told `change: 2` (incremental) and the proxy keeps the text of every open document, so that it can make the virtual
//! document of a template from the whole text (see `vdoc`). Positions are those of LSP: a line and a number of UTF-16 code units,
//! and a line ends with `\n`, `\r\n` or `\r`.

use serde_json::Value;

/// The byte offset where a line starts (the end of the text when it has fewer lines).
fn line_start(text: &str, line: u64) -> usize {
	let bytes = text.as_bytes();
	let mut start = 0;
	for _ in 0..line {
		let Some(end) = bytes[start..]
			.iter()
			.position(|&b| b == b'\n' || b == b'\r')
		else {
			return text.len();
		};
		let at = start + end;
		start = if bytes[at] == b'\r' && bytes.get(at + 1) == Some(&b'\n') {
			at + 2
		} else {
			at + 1
		};
	}
	start
}

/// The byte offset of a position. A column past the end of the line is the end of the line, and a column in the middle of a
/// character that takes two UTF-16 code units is after the character.
fn offset(text: &str, position: &Value) -> usize {
	let start = line_start(text, position["line"].as_u64().unwrap_or(0));
	let wanted = position["character"].as_u64().unwrap_or(0);
	let mut units = 0;
	for (i, c) in text[start..].char_indices() {
		if units >= wanted || c == '\n' || c == '\r' {
			return start + i;
		}
		units += c.len_utf16() as u64;
	}
	text.len()
}

/// Apply one `contentChanges` entry: a replacement of the range, or of the whole text when there is no range.
pub fn apply(text: &mut String, change: &Value) {
	let new = change["text"].as_str().unwrap_or("");
	let Some(range) = change.get("range").filter(|r| r.is_object()) else {
		new.clone_into(text);
		return;
	};
	let start = offset(text, &range["start"]);
	let end = offset(text, &range["end"]).max(start);
	text.replace_range(start..end, new);
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	fn change(sl: u64, sc: u64, el: u64, ec: u64, text: &str) -> Value {
		json!({"range": {"start": {"line": sl, "character": sc}, "end": {"line": el, "character": ec}}, "text": text})
	}

	#[test]
	fn a_range_is_replaced() {
		let mut text = "one\ntwo\nthree\n".to_owned();
		apply(&mut text, &change(1, 1, 1, 3, "WO"));
		assert_eq!(text, "one\ntWO\nthree\n");
		apply(&mut text, &change(0, 3, 1, 0, " "));
		assert_eq!(text, "one tWO\nthree\n");
	}

	#[test]
	fn an_insertion_and_a_deletion() {
		let mut text = "ab\n".to_owned();
		apply(&mut text, &change(0, 1, 0, 1, "XY"));
		assert_eq!(text, "aXYb\n");
		apply(&mut text, &change(0, 0, 0, 3, ""));
		assert_eq!(text, "b\n");
		apply(&mut text, &change(1, 0, 1, 0, "end"));
		assert_eq!(text, "b\nend");
	}

	#[test]
	fn a_change_without_a_range_is_the_whole_text() {
		let mut text = "old".to_owned();
		apply(&mut text, &json!({"text": "new"}));
		assert_eq!(text, "new");
	}

	#[test]
	fn columns_are_utf16_code_units() {
		// 日 is one unit, 😀 is two
		let mut text = "日😀x\n".to_owned();
		apply(&mut text, &change(0, 3, 0, 4, "Y"));
		assert_eq!(text, "日😀Y\n");
		// a column in the middle of the pair is after the character
		let mut text = "😀x".to_owned();
		apply(&mut text, &change(0, 1, 0, 2, "Y"));
		assert_eq!(text, "😀Yx");
	}

	#[test]
	fn all_the_line_ends_count_and_a_column_past_the_end_is_the_end() {
		let mut text = "a\r\nb\rc\nd".to_owned();
		apply(&mut text, &change(1, 0, 1, 99, "B"));
		assert_eq!(text, "a\r\nB\rc\nd");
		apply(&mut text, &change(2, 0, 2, 1, "C"));
		assert_eq!(text, "a\r\nB\rC\nd");
		apply(&mut text, &change(3, 1, 3, 1, "!"));
		assert_eq!(text, "a\r\nB\rC\nd!");
		// a line that does not exist is the end of the text
		apply(&mut text, &change(9, 0, 9, 0, "."));
		assert_eq!(text, "a\r\nB\rC\nd!.");
	}
}
