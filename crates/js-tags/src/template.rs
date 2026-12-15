//! Text with placeholders. Both sides of a legacy page are brought to this form before the tags are read:
//! the HTML of a `.tpl` (a `<?php echo $x ?>` becomes a placeholder) and the string a PHP file pushes onto an array
//! (`'<script src="' . $_root['pru'] . 'js/a.js">'`, where the variable becomes a placeholder).

use tree_sitter::{Node, Tree};

pub const OPEN: char = '\u{1}';
pub const CLOSE: char = '\u{2}';

/// A PHP island of a file: its byte range in the source, and whether it prints something (`<?= ?>`, `echo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Island {
	pub range: std::ops::Range<usize>,
	pub prints: bool,
}

#[derive(Debug, Default)]
pub struct Template {
	/// the PHP islands of an HTML template, in the order of its placeholders (`vars[i]` is printed by `islands[i]`)
	pub islands: Vec<Island>,
	pub text: String,
	/// the source text of each placeholder, in order
	pub vars: Vec<String>,
	/// how each placeholder is written in the file when it is a whole PHP tag (`<?php echo $x; ?>`); the others are shown as `<?= expr ?>`
	forms: Vec<Option<String>>,
	/// (offset in `text`, offset in the source file) of the start of each piece
	map: Vec<(usize, usize)>,
}

impl Template {
	fn push_lit(&mut self, s: &str, src_off: usize) {
		self.map.push((self.text.len(), src_off));
		self.text.push_str(s);
	}

	fn push_island(&mut self, expr: &str, source: &str, range: std::ops::Range<usize>, prints: bool) {
		let start = range.start;
		self.islands.push(Island { range, prints });
		self.push_var(expr, start);
		self.forms[self.vars.len() - 1] = Some(source.to_owned());
	}

	fn push_var(&mut self, expr: &str, src_off: usize) {
		self.map.push((self.text.len(), src_off));
		self.text.push(OPEN);
		self.text.push_str(&self.vars.len().to_string());
		self.text.push(CLOSE);
		self.vars.push(expr.to_owned());
		self.forms.push(None);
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
				if let Some(i) = index.parse::<usize>().ok().filter(|i| *i < self.vars.len()) {
					if let Some(written) = self.forms.get(i).and_then(Option::as_deref) {
						out.push_str(written);
					} else {
						out.push_str("<?= ");
						out.push_str(&self.vars[i]);
						out.push_str(" ?>");
					}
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
			return Some((at, at + 5, false));
		}
		pos = at + 2;
	}
	None
}

/// The expression a PHP island prints: after the last `echo` of `<?php ... ?>`, or the whole of `<?= ... ?>`.
fn island_expr(code: &str, short_echo: bool) -> (String, bool) {
	let mut expr = code.trim();
	let echo_at = if short_echo {
		None
	} else {
		expr.rfind("echo").filter(|&i| {
			expr[..i]
				.chars()
				.next_back()
				.is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'))
				&& expr[i + 4..].starts_with(|c: char| c.is_whitespace() || c == '(')
		})
	};
	if let Some(i) = echo_at {
		expr = expr[i + 4..].trim();
	}
	let expr = expr
		.trim_end_matches(';')
		.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ");
	(expr, short_echo || echo_at.is_some())
}

/// What a PHP island between two pieces of HTML prints: the gap runs from `<?php` / `<?=` to the `?>` that is followed by HTML.
fn gap_expr(gap: &str) -> (String, bool) {
	let short_echo = gap.starts_with("<?=");
	let code = gap
		.strip_prefix("<?=")
		.or_else(|| gap.strip_prefix("<?php"))
		.unwrap_or(gap);
	island_expr(
		code.trim_end().strip_suffix("?>").unwrap_or(code),
		short_echo,
	)
}

/// The `<?php` / `<?=` and `?>` tokens of the syntax tree, in order: (is it an opening tag, its range).
/// A `?>` inside a PHP string or comment is not a token, so it does not end a block.
fn php_tags(tree: &Tree) -> Vec<(bool, std::ops::Range<usize>)> {
	let mut tags = Vec::new();
	let mut stack = vec![tree.root_node()];
	while let Some(node) = stack.pop() {
		match node.kind() {
			"php_tag" => tags.push((true, node.byte_range())),
			"php_end_tag" => tags.push((false, node.byte_range())),
			_ => {
				let mut cursor = node.walk();
				let mut children: Vec<Node> = node.children(&mut cursor).collect();
				children.reverse();
				stack.extend(children);
			}
		}
	}
	tags.sort_by_key(|(_, range)| range.start);
	tags
}

/// The HTML of a file from its syntax tree: everything outside `<?php ... ?>` is kept as it is (white space included),
/// and each PHP island becomes a placeholder.
fn html_template_of_tree(src: &str, tree: &Tree) -> Template {
	let mut t = Template::default();
	let mut pos = 0;
	let mut island: Option<usize> = None;
	for (opening, range) in php_tags(tree) {
		if opening {
			if island.is_none() {
				t.push_lit(&src[pos..range.start], pos);
				island = Some(range.start);
			}
		} else if let Some(start) = island.take() {
			let (expr, prints) = gap_expr(&src[start..range.end]);
			t.push_island(&expr, &src[start..range.end], start..range.end, prints);
			pos = range.end;
		}
	}
	match island {
		Some(start) => {
			let (expr, prints) = gap_expr(&src[start..]);
			t.push_island(&expr, &src[start..], start..src.len(), prints);
		}
		None => t.push_lit(&src[pos..], pos),
	}
	t
}

/// The HTML of a file: text outside PHP tags is kept, each PHP island becomes a placeholder.
/// Uses the syntax tree when there is one without errors, otherwise a plain scan for `<?php` and `?>`.
#[must_use]
pub fn html_template(src: &str, tree: Option<&Tree>) -> Template {
	match tree {
		Some(tree) if !tree.root_node().has_error() => html_template_of_tree(src, tree),
		_ => html_template_lexical(src),
	}
}

fn html_template_lexical(src: &str) -> Template {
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
		let (expr, prints) = island_expr(&src[code_start..end], short_echo);
		let close = (end + 2).min(src.len());
		t.push_island(&expr, &src[open..close], open..close, prints);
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

	fn parse(src: &str) -> Tree {
		let mut parser = tree_sitter::Parser::new();
		parser
			.set_language(&tree_sitter_php::LANGUAGE_PHP.into())
			.unwrap();
		parser.parse(src, None).unwrap()
	}

	#[test]
	fn a_closing_tag_inside_a_php_string_does_not_end_the_block() {
		let src =
			"<?php $s = '?>'; $_header['js'][] = '<script src=\"a.js\"></script>'; ?><b>x</b><?= $v ?>y";
		let t = html_template(src, Some(&parse(src)));
		assert!(!t.text.contains("<script"), "{:?}", t.text);
		assert_eq!(t.vars.last().map(String::as_str), Some("$v"));
		assert!(t.text.contains("<b>x</b>"));
	}

	#[test]
	fn a_line_comment_ends_at_the_closing_tag() {
		// PHP ends `// ...` at `?>`: the JavaScript after it is HTML
		let src = "<script>\n<?php // note ?>\nvar a = 1;\n<?php // more ?>\nvar b = 2;\n</script>";
		let t = html_template(src, Some(&parse(src)));
		assert!(t.text.contains("var a = 1;"), "{:?}", t.text);
		assert!(t.text.contains("var b = 2;"), "{:?}", t.text);
		assert_eq!(t.vars.len(), 2);
	}

	#[test]
	fn a_closing_tag_inside_a_block_comment_does_not_end_the_block() {
		let src = "<?php /* $(\"a\").on(); <?php // x ?> var a; */ ?>HTML";
		let t = html_template(src, Some(&parse(src)));
		assert_eq!(t.text, format!("{OPEN}0{CLOSE}HTML"));
	}

	#[test]
	fn the_tree_and_the_plain_scan_agree_on_simple_files() {
		let src =
			"<a src=\"<?php echo $_root['url'] ?>js/b.js?v=<?= $v; ?>\">x<?php if ($a) { ?>y<?php } ?>";
		let tree = parse(src);
		let by_tree = html_template(src, Some(&tree));
		let by_scan = html_template(src, None);
		assert_eq!(by_tree.text, by_scan.text);
		assert_eq!(by_tree.vars, by_scan.vars);
	}

	#[test]
	fn html_islands_become_placeholders() {
		let t = html_template(
			"<a src=\"<?php echo $_root['url'] ?>js/b.js?v=<?= $v; ?>\">",
			None,
		);
		assert_eq!(t.vars, ["$_root['url']", "$v"]);
		assert_eq!(t.text, "<a src=\"\u{1}0\u{2}js/b.js?v=\u{1}1\u{2}\">");
	}

	#[test]
	fn the_code_of_a_php_tag_starts_after_the_tag() {
		let t = html_template("<script><?php if ($a) { ?>x<?php } ?></script>", None);
		assert_eq!(t.vars, ["if ($a) {", "}"]);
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
