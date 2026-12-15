//! Reading `<script>` and `<link>` tags out of a template (text with placeholders, see `template.rs`).

use std::ops::Range;

use crate::template::{CLOSE, OPEN};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
	Script,
	Link,
}

#[derive(Debug)]
pub struct Hit {
	pub kind: Kind,
	/// offset of the `<` in the text
	pub start: usize,
	/// offset after the end of the tag (after `</script>` for an inline script)
	pub end: usize,
	/// attribute names are lower-cased; a value may contain placeholders
	pub attrs: Vec<(String, Option<String>)>,
	/// the body of a `<script>` without `src`
	pub body: Option<Range<usize>>,
}

impl Hit {
	#[must_use]
	pub fn attr(&self, name: &str) -> Option<&str> {
		self
			.attrs
			.iter()
			.find(|(n, _)| n == name)
			.and_then(|(_, v)| v.as_deref())
	}

	#[must_use]
	pub fn has_attr(&self, name: &str) -> bool {
		self.attrs.iter().any(|(n, _)| n == name)
	}
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
	s.get(..prefix.len())
		.is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// The attributes of a tag as read from the text: name and range of the value.
type RawAttrs = Vec<(String, Option<Range<usize>>)>;

/// The attributes of a tag, from the place after its name: (name in lower case, range of the value) and the offset after the `>`.
/// A quoted value is the text between the quotes.
fn read_attrs(text: &str, start: usize) -> Option<(RawAttrs, usize)> {
	let bytes = text.as_bytes();
	let len = bytes.len();
	let mut i = start;
	let mut attrs = Vec::new();
	loop {
		while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/' || bytes[i] == b'\\') {
			i += 1;
		}
		if i >= len {
			return None;
		}
		if bytes[i] == b'>' {
			i += 1;
			break;
		}
		if bytes[i] == OPEN as u8 {
			// a placeholder in the place of an attribute
			while i < len && bytes[i] != CLOSE as u8 {
				i += 1;
			}
			i += 1;
			continue;
		}
		let name_start = i;
		while i < len
			&& !bytes[i].is_ascii_whitespace()
			&& !matches!(bytes[i], b'=' | b'>' | b'/')
			&& bytes[i] != OPEN as u8
		{
			i += 1;
		}
		if i == name_start {
			i += 1;
			continue;
		}
		let name = text[name_start..i].to_ascii_lowercase();
		let mut j = i;
		while j < len && bytes[j].is_ascii_whitespace() {
			j += 1;
		}
		if j < len && bytes[j] == b'=' {
			j += 1;
			while j < len && bytes[j].is_ascii_whitespace() {
				j += 1;
			}
			let value: Range<usize>;
			if j < len && (bytes[j] == b'"' || bytes[j] == b'\'') {
				let quote = bytes[j];
				let start = j + 1;
				let mut k = start;
				while k < len && bytes[k] != quote {
					k += 1;
				}
				if k >= len {
					return None;
				}
				value = start..k;
				i = k + 1;
			} else {
				let start = j;
				let mut k = start;
				while k < len && !bytes[k].is_ascii_whitespace() && bytes[k] != b'>' {
					k += 1;
				}
				value = start..k;
				i = k;
			}
			attrs.push((name, Some(value)));
		} else {
			attrs.push((name, None));
		}
	}
	Some((attrs, i))
}

/// Read the tag that starts with the `<` at `at`.
fn parse_tag(text: &str, at: usize) -> Option<Hit> {
	let bytes = text.as_bytes();
	let len = bytes.len();
	let rest = &text[at + 1..];
	let (kind, name_len) = if starts_with_ci(rest, "script") {
		(Kind::Script, 6)
	} else if starts_with_ci(rest, "link") {
		(Kind::Link, 4)
	} else {
		return None;
	};
	let mut i = at + 1 + name_len;
	match bytes.get(i) {
		Some(b) if b.is_ascii_whitespace() || *b == b'>' || *b == b'/' => {}
		_ => return None,
	}
	let (raw_attrs, end) = read_attrs(text, i)?;
	i = end;
	let attrs = raw_attrs
		.into_iter()
		.map(|(name, value)| (name, value.map(|r| text[r].to_owned())))
		.collect();
	let mut hit = Hit {
		kind,
		start: at,
		end: i,
		attrs,
		body: None,
	};
	if kind == Kind::Script && !hit.has_attr("src") {
		let lower = text[i..].to_ascii_lowercase();
		let close = lower.find("</script").map_or(len, |p| i + p);
		hit.body = Some(i..close);
		hit.end = text[close..].find('>').map_or(len, |p| close + p + 1);
	}
	Some(hit)
}

/// Every `<script>` and `<link>` of the text, in order. The inside of an inline script is not scanned.
#[must_use]
pub fn scan_tags(text: &str) -> Vec<Hit> {
	let mut hits = Vec::new();
	let mut pos = 0;
	while let Some(p) = text[pos..].find('<') {
		let at = pos + p;
		if text[at..].starts_with("<!--") && !text[at..].starts_with("<!--[if") {
			// a commented-out tag is not loaded
			pos = text[at + 4..]
				.find("-->")
				.map_or(text.len(), |i| at + 4 + i + 3);
			continue;
		}
		if let Some(hit) = parse_tag(text, at) {
			pos = hit.end.max(at + 1);
			hits.push(hit);
		} else {
			pos = at + 1;
		}
	}
	hits
}

/// The arguments of a call: the text from after the `(` at `open` to the matching `)`; quoted strings are skipped.
/// None when the call does not close.
const fn call_arguments(text: &str, open: usize) -> Option<Range<usize>> {
	let bytes = text.as_bytes();
	let (mut depth, mut i) = (1_usize, open + 1);
	let mut quote: Option<u8> = None;
	while i < bytes.len() {
		match (quote, bytes[i]) {
			(Some(_), b'\\') => i += 1,
			(Some(q), c) if c == q => quote = None,
			(None, c @ (b'"' | b'\'' | b'`')) => quote = Some(c),
			(None, b'(') => depth += 1,
			(None, b')') => {
				depth -= 1;
				if depth == 0 {
					return Some(open + 1..i);
				}
			}
			_ => {}
		}
		i += 1;
	}
	None
}

/// `document.write('<script src=...>')` inside the body of an inline script: the script tags in the arguments of each call.
/// The offsets are those of the text (the tag takes the place of the call).
#[must_use]
pub fn scan_document_write(text: &str, body: &Range<usize>) -> Vec<Hit> {
	let body_text = &text[body.clone()];
	let mut hits = Vec::new();
	let mut pos = 0;
	while let Some(p) = body_text[pos..].find("document.write") {
		let at = pos + p;
		pos = at + "document.write".len();
		let rest = &body_text[pos..];
		let name_end = pos + if rest.starts_with("ln") { 2 } else { 0 };
		let open = name_end + body_text[name_end..].len() - body_text[name_end..].trim_start().len();
		if !body_text[open..].starts_with('(') {
			continue;
		}
		let Some(args) = call_arguments(body_text, open) else {
			continue;
		};
		// the quotes of the JavaScript string are not those of the attributes
		let snippet = body_text[args].replace("\\\"", "\"").replace("\\'", "'");
		for mut hit in scan_tags(&snippet) {
			if hit.kind == Kind::Script && hit.has_attr("src") {
				hit.start = body.start + at;
				hit.end = hit.start;
				hits.push(hit);
			}
		}
	}
	hits
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reads_attributes_with_placeholders() {
		let hits =
			scan_tags("<p><script type=\"text/javascript\" src=\"\u{1}0\u{2}js/a.js\" async></script>");
		assert_eq!(hits.len(), 1);
		assert_eq!(hits[0].attr("src"), Some("\u{1}0\u{2}js/a.js"));
		assert!(hits[0].has_attr("async"));
		assert!(hits[0].body.is_none());
	}

	#[test]
	fn inline_script_has_a_body_and_is_not_scanned() {
		let text =
			"<script>var a = '<script src=\"x.js\">';</script><link rel=\"stylesheet\" href=\"a.css\">";
		let hits = scan_tags(text);
		assert_eq!(hits.len(), 2);
		let body = hits[0].body.clone().unwrap();
		assert_eq!(&text[body], "var a = '<script src=\"x.js\">';");
		assert_eq!(hits[1].kind, Kind::Link);
	}

	#[test]
	fn commented_out_tags_are_skipped_but_conditional_comments_are_not() {
		let text = "<!-- <script src=\"/old.js\"></script> --><!--[if IE]><script src=\"/ie.js\"></script><![endif]-->";
		let hits = scan_tags(text);
		assert_eq!(hits.len(), 1);
		assert_eq!(hits[0].attr("src"), Some("/ie.js"));
	}

	#[test]
	fn document_write_is_read_by_the_arguments_of_each_call() {
		// the first call has no tag; the second has two; the window of the old reading would have taken the wrong one
		let text = "<script>document.write('x'); document.write('<script src=\"/js/a.js\"><\\/script><script src=\"/js/b.js\"><\\/script>'); var n = (1 + 2); document.writeln ( \"<script src='/js/c.js'><\\/script>\" );</script>";
		let body = scan_tags(text)[0].body.clone().unwrap();
		let found: Vec<String> = scan_document_write(text, &body)
			.iter()
			.filter_map(|h| h.attr("src").map(str::to_owned))
			.collect();
		assert_eq!(found, ["/js/a.js", "/js/b.js", "/js/c.js"]);
	}

	#[test]
	fn finds_document_write() {
		let text =
			"<script>if (!window.H) { document.write('<script src=\"/js/h.js\"><\\/script>'); }</script>";
		let hits = scan_tags(text);
		let found = scan_document_write(text, hits[0].body.as_ref().unwrap());
		assert_eq!(found.len(), 1);
		assert_eq!(found[0].attr("src"), Some("/js/h.js"));
	}
}

/// An attribute whose value is JavaScript: `on*="..."` or `href="javascript:..."`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeAttr {
	pub name: String,
	/// the code, as offsets in the text (for `href`, after `javascript:`)
	pub code: Range<usize>,
}

/// The attributes that hold JavaScript, in order. The inside of an inline script and of a comment is not scanned.
#[must_use]
pub fn scan_code_attributes(text: &str) -> Vec<CodeAttr> {
	let mut found = Vec::new();
	let bytes = text.as_bytes();
	let mut pos = 0;
	while let Some(p) = text[pos..].find('<') {
		let at = pos + p;
		pos = at + 1;
		if text[at..].starts_with("<!--") && !text[at..].starts_with("<!--[if") {
			pos = text[at + 4..]
				.find("-->")
				.map_or(text.len(), |i| at + 4 + i + 3);
			continue;
		}
		if !bytes.get(at + 1).is_some_and(u8::is_ascii_alphabetic) {
			continue;
		}
		let name_end = text[at + 1..]
			.find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
			.map_or(text.len(), |i| at + 1 + i);
		let Some((attrs, end)) = read_attrs(text, name_end) else {
			continue;
		};
		if text[at + 1..name_end].eq_ignore_ascii_case("script")
			&& !attrs.iter().any(|(n, _)| n == "src")
		{
			// an inline script: its body is JavaScript of its own
			let lower = text[end..].to_ascii_lowercase();
			pos = lower.find("</script").map_or(text.len(), |i| end + i);
			continue;
		}
		pos = end;
		for (name, value) in attrs {
			let Some(value) = value else { continue };
			if name.len() > 2 && name.starts_with("on") {
				found.push(CodeAttr { name, code: value });
			} else if name == "href" {
				let raw = &text[value.clone()];
				let trimmed = raw.trim_start();
				if starts_with_ci(trimmed, "javascript:") {
					let skipped = raw.len() - trimmed.len() + "javascript:".len();
					found.push(CodeAttr {
						name,
						code: value.start + skipped..value.end,
					});
				}
			}
		}
	}
	found
}
