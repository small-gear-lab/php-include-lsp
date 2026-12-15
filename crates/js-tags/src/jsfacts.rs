//! What the body of an inline script says without being parsed as JavaScript: the URLs in its strings, and the names of the globals
//! it defines and the functions it calls at the top level (`window.twq = ...`, `var yads_ad_ds = ...`, `_taboola.push(...)`).
//!
//! The tags of advertising and measurement services are mostly inline: the script of the service is loaded by a few lines that name its
//! host and the global it leaves. Those are what a person greps for (`git log -S`), so they are listed. It is a lexical reading (strings,
//! comments, brackets): good for the snippets that a service gives, not a model of JavaScript.

use crate::template::{CLOSE, OPEN};

/// Each list keeps this many names.
const MAX_ITEMS: usize = 20;
const MAX_NAME: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JsFacts {
	/// the URLs of the strings (`https://x.example/a.js`, `//x.example/a.js`; a PHP expression in one is `*`), without the fragment
	pub urls: Vec<String>,
	/// the hosts of `urls`
	pub hosts: Vec<String>,
	/// the names the script defines as globals: `var`, `let`, `const`, `function` and `class` at the top level, and `window.NAME = ...`
	pub globals: Vec<String>,
	/// the names it calls at the top level (`NAME(...)`, `NAME.method(...)`) that are not part of the language or of the browser
	pub calls: Vec<String>,
}

/// Names that are not the service's: keywords, the objects of the language and the browser, and the libraries every page has.
const COMMON: [&str; 46] = [
	"if",
	"for",
	"while",
	"switch",
	"catch",
	"return",
	"typeof",
	"new",
	"function",
	"with",
	"else",
	"do",
	"try",
	"in",
	"of",
	"delete",
	"void",
	"throw",
	"await",
	"async",
	"document",
	"window",
	"self",
	"this",
	"console",
	"setTimeout",
	"setInterval",
	"clearTimeout",
	"clearInterval",
	"JSON",
	"Math",
	"Object",
	"Array",
	"String",
	"Number",
	"Date",
	"parseInt",
	"parseFloat",
	"isNaN",
	"encodeURIComponent",
	"decodeURIComponent",
	"alert",
	"jQuery",
	"$",
	"undefined",
	"null",
];

fn push_unique(list: &mut Vec<String>, item: &str) {
	if !item.is_empty()
		&& item.len() <= MAX_NAME
		&& list.len() < MAX_ITEMS
		&& !list.iter().any(|i| i == item)
	{
		list.push(item.to_owned());
	}
}

fn is_ident_start(c: char) -> bool {
	c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident(c: char) -> bool {
	is_ident_start(c) || c.is_ascii_digit()
}

/// The text of the script with every placeholder of a PHP island written as `with`.
fn replace_islands(body: &str, with: &str) -> String {
	let mut out = String::with_capacity(body.len());
	let mut chars = body.chars();
	while let Some(c) = chars.next() {
		if c == OPEN {
			for d in chars.by_ref() {
				if d == CLOSE {
					break;
				}
			}
			out.push_str(with);
		} else {
			out.push(c);
		}
	}
	out
}

/// The host of a URL that starts with `//` (the scheme is already off).
fn host_of(after_slashes: &str) -> &str {
	let end = after_slashes
		.find(['/', '?', '#', ':'])
		.unwrap_or(after_slashes.len());
	&after_slashes[..end]
}

fn urls_of(text: &str, facts: &mut JsFacts) {
	let text = text.replace("\\/", "/");
	let bytes = text.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		let rest = &text[i..];
		// `https://`, `http://`, or `//` that opens a string
		let (skip, ok) = if rest.starts_with("https://") {
			(8, true)
		} else if rest.starts_with("http://") {
			(7, true)
		} else if rest.starts_with("//")
			&& i > 0
			&& matches!(bytes[i - 1], b'\'' | b'"' | b'`')
			&& rest[2..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '*')
		{
			(2, true)
		} else {
			(1, false)
		};
		if !ok {
			i += rest.chars().next().map_or(1, char::len_utf8);
			continue;
		}
		let end = rest
			.find(|c: char| {
				c.is_whitespace()
					|| matches!(
						c,
						'\'' | '"' | '`' | '<' | '>' | ')' | '\\' | '{' | '}' | '|'
					)
			})
			.unwrap_or(rest.len());
		let url = rest[..end].trim_end_matches(['.', ',', ';', ':']);
		let after = &url[skip.min(url.len())..];
		let host = host_of(after).to_lowercase();
		// a host has a dot (or is a placeholder that may hold one); `http://` on its own is a prefix, not a URL
		if (host.contains('.') || host.contains('*')) && !host.starts_with('.') {
			let shown = url.split('#').next().unwrap_or(url);
			push_unique(&mut facts.urls, shown);
			push_unique(&mut facts.hosts, &host);
		}
		i += end.max(1);
	}
}

/// The next character that is not a space, and its position.
fn next_significant(chars: &[char], from: usize) -> Option<(usize, char)> {
	chars[from..]
		.iter()
		.enumerate()
		.find(|(_, c)| !c.is_whitespace())
		.map(|(n, c)| (from + n, *c))
}

fn read_ident(chars: &[char], from: usize) -> (String, usize) {
	let mut end = from;
	while end < chars.len() && is_ident(chars[end]) {
		end += 1;
	}
	(chars[from..end].iter().collect(), end)
}

/// A `=` that assigns (not `==`, `===`, `=>`).
fn is_assignment(chars: &[char], at: usize) -> bool {
	chars.get(at) == Some(&'=') && !matches!(chars.get(at + 1), Some('=' | '>'))
}

/// The position after the string (or comment) that starts at `i`.
const fn skip_quoted(chars: &[char], i: usize) -> usize {
	let quote = chars[i];
	let mut at = i + 1;
	while at < chars.len() && chars[at] != quote {
		if chars[at] == '\\' {
			at += 1;
		}
		at += 1;
	}
	at + 1
}

/// `window.NAME = ` and `window['NAME'] = ` define a global (at any depth); `window.NAME(` at the top level calls one. `end` is after `window`.
fn window_member(chars: &[char], end: usize, depth: i32, facts: &mut JsFacts) {
	let Some((at, n)) = next_significant(chars, end) else {
		return;
	};
	if n == '.' {
		let Some((start, first)) = next_significant(chars, at + 1) else {
			return;
		};
		if !is_ident_start(first) {
			return;
		}
		let (member, member_end) = read_ident(chars, start);
		match next_significant(chars, member_end) {
			Some((a, _)) if is_assignment(chars, a) => push_unique(&mut facts.globals, &member),
			Some((_, '(')) if depth == 0 => push_unique(&mut facts.calls, &member),
			_ => {}
		}
	} else if n == '['
		&& let Some((start, quote)) = next_significant(chars, at + 1)
		&& matches!(quote, '\'' | '"')
		&& let Some(close) = chars[start + 1..]
			.iter()
			.position(|&d| d == quote)
			.map(|p| start + 1 + p)
		&& let Some((bracket, ']')) = next_significant(chars, close + 1)
		&& let Some((a, _)) = next_significant(chars, bracket + 1)
		&& is_assignment(chars, a)
	{
		push_unique(
			&mut facts.globals,
			&chars[start + 1..close].iter().collect::<String>(),
		);
	}
}

/// A name at the top level that is not a property: `NAME = ` defines a global, `NAME(` and `NAME.method(` call one.
fn top_level_name(chars: &[char], name: &str, end: usize, facts: &mut JsFacts) {
	match next_significant(chars, end) {
		Some((at, _)) if is_assignment(chars, at) => push_unique(&mut facts.globals, name),
		Some((_, '(')) => push_unique(&mut facts.calls, name),
		Some((at, '.')) => {
			if let Some((start, first)) = next_significant(chars, at + 1)
				&& is_ident_start(first)
			{
				let (_, member_end) = read_ident(chars, start);
				match next_significant(chars, member_end) {
					Some((_, '(')) => push_unique(&mut facts.calls, name),
					Some((a, _)) if is_assignment(chars, a) => push_unique(&mut facts.calls, name),
					_ => {}
				}
			}
		}
		_ => {}
	}
}

fn names_of(text: &str, facts: &mut JsFacts) {
	let chars: Vec<char> = text.chars().collect();
	let mut depth: i32 = 0;
	let mut i = 0;
	// the last character that was not a space or part of a comment: `.` before a name says it is a property
	let mut prev = ';';
	while i < chars.len() {
		let c = chars[i];
		match c {
			'/' if chars.get(i + 1) == Some(&'/') => {
				while i < chars.len() && chars[i] != '\n' {
					i += 1;
				}
			}
			'/' if chars.get(i + 1) == Some(&'*') => {
				i += 2;
				while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
					i += 1;
				}
				i += 2;
			}
			'\'' | '"' | '`' => {
				i = skip_quoted(&chars, i);
				prev = c;
			}
			'(' | '[' | '{' | ')' | ']' | '}' => {
				depth = if matches!(c, '(' | '[' | '{') {
					depth + 1
				} else {
					(depth - 1).max(0)
				};
				prev = c;
				i += 1;
			}
			_ if is_ident_start(c) => {
				let (name, mut end) = read_ident(&chars, i);
				let property = prev == '.';
				match name.as_str() {
					"var" | "let" | "const" | "function" | "class" if !property => {
						if let Some((at, n)) = next_significant(&chars, end)
							&& is_ident_start(n)
						{
							let (declared, declared_end) = read_ident(&chars, at);
							// the name is the one that is declared, not a call
							end = declared_end;
							if depth == 0 {
								push_unique(&mut facts.globals, &declared);
							}
						}
					}
					"window" | "self" | "globalThis" if !property => window_member(&chars, end, depth, facts),
					_ if !property && depth == 0 && !COMMON.contains(&name.as_str()) => {
						top_level_name(&chars, &name, end, facts);
					}
					_ => {}
				}
				prev = 'a';
				i = end;
			}
			_ => {
				if !c.is_whitespace() {
					prev = c;
				}
				i += 1;
			}
		}
	}
}

/// The facts of the body of an inline script (`body` has the placeholders of the PHP islands, see `template`).
#[must_use]
pub fn facts(body: &str) -> JsFacts {
	let mut facts = JsFacts::default();
	urls_of(&replace_islands(body, "*"), &mut facts);
	names_of(&replace_islands(body, " "), &mut facts);
	facts
}

#[cfg(test)]
mod tests {
	use std::fmt::Write;

	use super::*;

	#[test]
	fn the_snippet_of_a_measurement_service() {
		let body = r"
!function(e,t,n,s,u,a){e.twq||(s=e.twq=function(){s.exe?s.exe.apply(s,arguments):s.queue.push(arguments);
},s.version='1.1',s.queue=[],u=t.createElement(n),u.async=!0,u.src='//static.ads-twitter.com/uwt.js',
a=t.getElementsByTagName(n)[0],a.parentNode.insertBefore(u,a))}(window,document,'script');
twq('config','abcde');
";
		let f = facts(body);
		assert_eq!(f.urls, ["//static.ads-twitter.com/uwt.js"]);
		assert_eq!(f.hosts, ["static.ads-twitter.com"]);
		assert!(f.calls.contains(&"twq".to_owned()), "{f:?}");
	}

	#[test]
	fn globals_are_what_is_declared_at_the_top_level_and_what_is_put_on_window() {
		let body = "var yads_ad_ds = '1234';\nwindow._taboola = window._taboola || [];\nwindow['dc_tag'] = 1;\nfoo = 2;\n\
			function setup() { var local = 1; inner = 2; }\n(function () { var hidden = 1; window.shown = 2; })();\n_taboola.push({article: 'auto'});\nga('send', 'pageview');";
		let f = facts(body);
		assert_eq!(
			f.globals,
			["yads_ad_ds", "_taboola", "dc_tag", "foo", "setup", "shown"]
		);
		assert_eq!(f.calls, ["_taboola", "ga"]);
	}

	#[test]
	fn urls_in_strings_with_escapes_and_php_islands() {
		let body = format!(
			"var s = 'https://ad.example.jp/x.js?id={OPEN}0{CLOSE}#a'; var t = \"http:\\/\\/cdn.example.com\\/y.js\"; var u = '//t.example.net/{OPEN}1{CLOSE}.js'; var v = 'http://';"
		);
		let f = facts(&body);
		assert_eq!(
			f.urls,
			[
				"https://ad.example.jp/x.js?id=*",
				"http://cdn.example.com/y.js",
				"//t.example.net/*.js"
			]
		);
		assert_eq!(
			f.hosts,
			["ad.example.jp", "cdn.example.com", "t.example.net"]
		);
	}

	#[test]
	fn strings_comments_and_comparisons_are_not_names() {
		let body =
			"// foo = 1;\n/* bar = 2; */\nvar s = 'baz = 3; qux(1)';\nif (a == b) { c(); }\nx => y;\n";
		let f = facts(body);
		assert_eq!(f.globals, ["s"]);
		assert!(f.calls.is_empty(), "{f:?}");
	}

	#[test]
	fn the_lists_are_short() {
		let mut body = String::new();
		for n in 0..40 {
			writeln!(body, "var name{n} = 1;").unwrap();
		}
		assert_eq!(facts(&body).globals.len(), MAX_ITEMS);
	}
}
