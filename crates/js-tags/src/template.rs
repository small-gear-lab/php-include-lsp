//! Text with placeholders. Both sides of a legacy page are brought to this form before the tags are read:
//! the HTML of a `.tpl` (a `<?php echo $x ?>` becomes a placeholder) and the string a PHP file pushes onto `$_header['js']`
//! (`'<script src="' . $_root['pru'] . 'js/a.js">'`, where the variable becomes a placeholder).

use tree_sitter::Node;

pub const OPEN: char = '\u{1}';
pub const CLOSE: char = '\u{2}';

#[derive(Debug, Default)]
pub struct Template {
	pub text: String,
	/// the source text of each placeholder, in order
	pub vars: Vec<String>,
	/// (offset in `text`, offset in the source file) of the start of each piece
	map: Vec<(usize, usize)>,
}

impl Template {
	fn push_lit(&mut self, s: &str, src_off: usize) {
		self.map.push((self.text.len(), src_off));
		self.text.push_str(s);
	}

	fn push_var(&mut self, expr: &str, src_off: usize) {
		self.map.push((self.text.len(), src_off));
		self.text.push(OPEN);
		self.text.push_str(&self.vars.len().to_string());
		self.text.push(CLOSE);
		self.vars.push(expr.to_owned());
	}

	/// The offset in the source file of an offset in the text (approximate inside a placeholder).
	#[must_use]
	pub fn source_offset(&self, off: usize) -> usize {
		let (start, src) = self
			.map
			.iter()
			.rev()
			.find(|(t, _)| *t <= off)
			.copied()
			.unwrap_or((0, 0));
		src + (off - start)
	}

	/// `text` with the placeholders written back as their source text (for `raw`).
	#[must_use]
	pub fn restore(&self, text: &str) -> String {
		let mut out = String::new();
		let mut chars = text.chars();
		while let Some(c) = chars.next() {
			if c == OPEN {
				let index: String = chars.by_ref().take_while(|&d| d != CLOSE).collect();
				if let Some(expr) = index.parse::<usize>().ok().and_then(|i| self.vars.get(i)) {
					out.push_str("<?= ");
					out.push_str(expr);
					out.push_str(" ?>");
				}
			} else {
				out.push(c);
			}
		}
		out
	}
}

/// Where a `<?php` / `<?=` tag opens at or after `from`: (offset of `<?`, offset after the opening, is `<?=`).
fn find_php_open(src: &str, from: usize) -> Option<(usize, usize, bool)> {
	let mut pos = from;
	while let Some(i) = src[pos..].find("<?") {
		let at = pos + i;
		let rest = &src[at + 2..];
		if rest.starts_with('=') {
			return Some((at, at + 3, true));
		}
		if rest.starts_with("php") && rest[3..].starts_with(|c: char| c.is_whitespace()) {
			return Some((at, at + 3, false));
		}
		pos = at + 2;
	}
	None
}

/// The expression a PHP island prints: after the last `echo` of `<?php ... ?>`, or the whole of `<?= ... ?>`.
fn island_expr(code: &str, short_echo: bool) -> String {
	let mut expr = code.trim();
	if !short_echo
		&& let Some(i) = expr.rfind("echo")
		&& expr[..i]
			.chars()
			.next_back()
			.is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'))
		&& expr[i + 4..].starts_with(|c: char| c.is_whitespace() || c == '(')
	{
		expr = expr[i + 4..].trim();
	}
	expr
		.trim_end_matches(';')
		.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ")
}

/// The HTML of a file: text outside PHP tags is kept, each PHP island becomes a placeholder.
#[must_use]
pub fn html_template(src: &str) -> Template {
	let mut t = Template::default();
	let mut pos = 0;
	while pos < src.len() {
		let Some((open, code_start, short_echo)) = find_php_open(src, pos) else {
			t.push_lit(&src[pos..], pos);
			break;
		};
		t.push_lit(&src[pos..open], pos);
		let end = src[code_start..]
			.find("?>")
			.map_or(src.len(), |i| code_start + i);
		t.push_var(&island_expr(&src[code_start..end], short_echo), open);
		pos = (end + 2).min(src.len());
	}
	t
}

/// A double-quoted string body (or heredoc body): `\"` `\\` `\$` are unescaped, interpolations become placeholders.
/// Other escapes (`\n`, `\/`) stay as written so that line counts and JavaScript strings are unchanged.
fn interpolate(inner: &str, src_off: usize, t: &mut Template) {
	let mut lit = String::new();
	let mut iter = inner.char_indices().peekable();
	while let Some((i, c)) = iter.next() {
		match c {
			'\\' => match iter.peek().map(|&(_, d)| d) {
				Some(d @ ('"' | '\\' | '$')) => {
					lit.push(d);
					iter.next();
				}
				_ => lit.push('\\'),
			},
			'{' if inner[i + 1..].starts_with('$') => {
				let close = inner[i..].find('}').map_or(inner.len(), |j| i + j);
				t.push_lit(&std::mem::take(&mut lit), src_off);
				t.push_var(&inner[i + 1..close], src_off);
				while iter.peek().is_some_and(|&(j, _)| j <= close) {
					iter.next();
				}
			}
			'$' if inner[i + 1..].starts_with(|d: char| d.is_alphabetic() || d == '_') => {
				let mut end = i + 1;
				while inner[end..].starts_with(|d: char| d.is_alphanumeric() || d == '_') {
					end += inner[end..].chars().next().map_or(1, char::len_utf8);
				}
				if inner[end..].starts_with('[') {
					if let Some(j) = inner[end..].find(']') {
						end += j + 1;
					}
				} else if inner[end..].starts_with("->")
					&& inner[end + 2..].starts_with(|d: char| d.is_alphabetic() || d == '_')
				{
					end += 2;
					while inner[end..].starts_with(|d: char| d.is_alphanumeric() || d == '_') {
						end += inner[end..].chars().next().map_or(1, char::len_utf8);
					}
				}
				t.push_lit(&std::mem::take(&mut lit), src_off);
				t.push_var(&inner[i..end], src_off);
				while iter.peek().is_some_and(|&(j, _)| j < end) {
					iter.next();
				}
			}
			_ => lit.push(c),
		}
	}
	t.push_lit(&lit, src_off);
}

fn text<'a>(node: Node, src: &'a str) -> &'a str {
	&src[node.byte_range()]
}

/// Evaluate a PHP expression made of string literals, heredocs and `.` into a template; anything else is a placeholder.
pub fn eval_expr(node: Node, src: &str, t: &mut Template) {
	let off = node.start_byte();
	match node.kind() {
		"string" => {
			let s = text(node, src);
			let inner = s.get(1..s.len().saturating_sub(1)).unwrap_or("");
			t.push_lit(&inner.replace("\\'", "'").replace("\\\\", "\\"), off);
		}
		"encapsed_string" => {
			let s = text(node, src);
			interpolate(s.get(1..s.len().saturating_sub(1)).unwrap_or(""), off, t);
		}
		"heredoc" | "nowdoc" => {
			let mut cursor = node.walk();
			let body = node
				.children(&mut cursor)
				.find(|c| c.kind().ends_with("_body"));
			if let Some(body) = body {
				let body_text = text(body, src);
				if node.kind() == "heredoc" {
					interpolate(body_text, body.start_byte(), t);
				} else {
					t.push_lit(body_text, body.start_byte());
				}
			}
		}
		"binary_expression"
			if node
				.child_by_field_name("operator")
				.is_some_and(|o| text(o, src) == ".") =>
		{
			if let (Some(l), Some(r)) = (
				node.child_by_field_name("left"),
				node.child_by_field_name("right"),
			) {
				eval_expr(l, src, t);
				eval_expr(r, src, t);
			}
		}
		"parenthesized_expression" => match node.named_child(0) {
			Some(inner) => eval_expr(inner, src, t),
			None => t.push_var(text(node, src), off),
		},
		_ => t.push_var(text(node, src), off),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn html_islands_become_placeholders() {
		let t = html_template("<a src=\"<?php echo $_root['url'] ?>js/b.js?v=<?= $v; ?>\">");
		assert_eq!(t.vars, ["$_root['url']", "$v"]);
		assert_eq!(t.text, "<a src=\"\u{1}0\u{2}js/b.js?v=\u{1}1\u{2}\">");
	}

	#[test]
	fn double_quoted_interpolation() {
		let mut t = Template::default();
		interpolate(
			r#"<script src=\"$_root[url]js/a.js\"></script>{$v['k']}x"#,
			0,
			&mut t,
		);
		assert_eq!(t.vars, ["$_root[url]", "$v['k']"]);
		assert_eq!(
			t.text,
			"<script src=\"\u{1}0\u{2}js/a.js\"></script>\u{1}1\u{2}x"
		);
	}
}
