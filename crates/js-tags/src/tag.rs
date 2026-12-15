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
			let value;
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
				value = text[start..k].to_owned();
				i = k + 1;
			} else {
				let start = j;
				let mut k = start;
				while k < len && !bytes[k].is_ascii_whitespace() && bytes[k] != b'>' {
					k += 1;
				}
				value = text[start..k].to_owned();
				i = k;
			}
			attrs.push((name, Some(value)));
		} else {
			attrs.push((name, None));
		}
	}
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

fn floor_boundary(s: &str, mut i: usize) -> usize {
	i = i.min(s.len());
	while !s.is_char_boundary(i) {
		i -= 1;
	}
	i
}

/// `document.write('<script src=...>')` inside the body of an inline script. The offsets are those of the text.
#[must_use]
pub fn scan_document_write(text: &str, body: &Range<usize>) -> Vec<Hit> {
	let body_text = &text[body.clone()];
	let mut hits = Vec::new();
	let mut pos = 0;
	while let Some(p) = body_text[pos..].find("document.write") {
		let at = pos + p;
		pos = at + "document.write".len();
		let window_end = floor_boundary(body_text, pos + 80);
		let Some(q) = body_text[pos..window_end].find("<script") else {
			continue;
		};
		let tag_at = pos + q;
		let snippet_end = floor_boundary(body_text, tag_at + 600);
		let snippet = body_text[tag_at..snippet_end]
			.replace("\\\"", "\"")
			.replace("\\'", "'");
		if let Some(mut hit) = parse_tag(&snippet, 0)
			&& hit.has_attr("src")
		{
			hit.start = body.start + tag_at;
			hit.end = hit.start;
			hits.push(hit);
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
	fn finds_document_write() {
		let text =
			"<script>if (!window.H) { document.write('<script src=\"/js/h.js\"><\\/script>'); }</script>";
		let hits = scan_tags(text);
		let found = scan_document_write(text, hits[0].body.as_ref().unwrap());
		assert_eq!(found.len(), 1);
		assert_eq!(found[0].attr("src"), Some("/js/h.js"));
	}
}
