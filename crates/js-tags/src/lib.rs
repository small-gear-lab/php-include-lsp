//! The script tags of a PHP repository: where each is written, where it loads from, who wrote it (see `docs/js-tags.md`).
//!
//! The index holds static facts of the current tree only. It knows nothing about git history.

mod config;
mod page;
mod query;
mod reach;
mod resolve;
mod rewrite;
mod store;
mod tag;
mod template;

use std::{fs, ops::Range, path::Path};

use serde_json::{Value, json};
use tree_sitter::{Language, Node, Parser, Tree};

pub use config::{Config, Rule};
pub use include_index::Index;
pub use page::{PageCache, PageSet};
pub use query::{entries_of, file_tags, page_scripts, who_loads};
pub use reach::{Reach, ReachCache};
pub use resolve::Reason;
use resolve::{Src, classify, resolve};
pub use rewrite::Rewrites;
pub use store::{FileScan, Store};
use tag::{Hit, Kind, scan_code_attributes, scan_document_write, scan_tags};
pub use template::Island;
use template::{Template, eval_expr, html_template};

/// `$_root[url]`, `{$_root['url']}`, `$_root["url"]` -> `$_root['url']`
pub(crate) fn canon(expr: &str) -> String {
	let e = expr.trim().trim_start_matches('{').trim_end_matches('}');
	let flat: String = e
		.chars()
		.filter(|c| !c.is_whitespace() && *c != '\'' && *c != '"')
		.collect();
	flat.replace('[', "['").replace(']', "']")
}

/// One tag site.
#[derive(Debug, Clone)]
pub struct Record {
	pub file: String,
	pub line: usize,
	pub col: usize,
	pub route: &'static str,
	/// `sample` when the file is under `jsSamplePaths`, otherwise `product`
	pub site_scope: &'static str,
	pub route_note: Option<String>,
	pub kind: &'static str,
	pub src: Option<Src>,
	pub class: String,
	pub class_reason: String,
	/// whether the file the tag loads exists: `exists`, `missing`, `external`, `unresolved` or `inline`
	pub target_status: &'static str,
	/// why `target_status` is `unresolved` or `partial`
	pub target_reason: Option<Reason>,
	pub rel: Option<String>,
	pub script_type: Option<String>,
	pub is_async: bool,
	pub defer: bool,
	pub inline: Option<Inline>,
	/// the pages the file of the tag belongs to; filled in by the caller (see `ReachCache`)
	pub reach: Option<Reach>,
}

#[derive(Debug, Clone)]
pub struct Inline {
	pub bytes: usize,
	pub has_php: bool,
	pub php_exprs: Vec<String>,
}

impl Record {
	#[must_use]
	pub fn to_json(&self, ordinal: usize) -> Value {
		let src = self.src.as_ref().map(|s| {
			json!({
				"raw": s.raw,
				"resolved": s.resolved,
				"local_path": s.local_path,
				"host": s.host,
				"search_keys": s.search_keys,
				"confidence": s.confidence,
				"candidates": if s.candidates.is_empty() { Value::Null } else {
					Value::Array(s.candidates.iter().map(|c| json!({
						"resolved": c.resolved, "local_path": c.local_path, "target_status": c.target,
					})).collect())
				},
			})
		});
		let mut attrs = json!({
			"type": self.script_type,
			"async": self.is_async,
			"defer": self.defer,
		});
		if let Some(rel) = &self.rel {
			attrs["rel"] = json!(rel);
		}
		json!({
			"id": format!("{}:{}#{}", self.file, self.line, ordinal),
			"site": {"file": self.file, "line": self.line, "col": self.col},
			"site_scope": self.site_scope,
			"route": self.route,
			"route_note": self.route_note,
			"kind": self.kind,
			"src": src,
			"class": self.class,
			"class_reason": self.class_reason,
			"target_status": self.target_status,
			"target_reason": self.target_reason.as_ref().map(|r| json!({"code": r.code, "detail": r.detail})),
			"attrs": attrs,
			"inline": self.inline.as_ref().map(|i| json!({
				"bytes": i.bytes, "has_php": i.has_php, "php_exprs": i.php_exprs,
			})),
			"emitted_by": Value::Null,
			"reach": self.reach.as_ref().map(|r| json!({
				"pages": r.pages, "fuzzy_pages": r.fuzzy_pages, "entries": r.entries,
			})),
		})
	}
}

fn line_starts(src: &str) -> Vec<usize> {
	std::iter::once(0)
		.chain(src.match_indices('\n').map(|(i, _)| i + 1))
		.collect()
}

fn line_col(starts: &[usize], off: usize) -> (usize, usize) {
	let line = starts.partition_point(|&s| s <= off);
	(line, off - starts[line - 1] + 1)
}

/// How a template maps its offsets to a place in the file.
enum Place<'a> {
	/// the template is made of the file's own text (`html_template`): lines from the source offsets
	Source(&'a [usize]),
	/// the template is made from one PHP expression starting at (line, col): lines from the newlines before the offset
	Expr(usize, usize),
}

struct Ctx<'a> {
	cfg: &'a Config,
	file: &'a str,
	vars: std::collections::HashMap<String, Vec<String>>,
}

fn is_resource_link(hit: &Hit) -> bool {
	hit.attr("rel").is_some_and(|rel| {
		rel.split_whitespace().any(|r| {
			matches!(
				r.to_ascii_lowercase().as_str(),
				"stylesheet" | "preload" | "modulepreload" | "prefetch"
			)
		})
	})
}

fn inline_of(tpl: &Template, body: &Range<usize>) -> Inline {
	let text = &tpl.text[body.clone()];
	let mut exprs: Vec<String> = Vec::new();
	let mut chars = text.chars();
	while let Some(c) = chars.next() {
		if c == template::OPEN {
			let index: String = chars
				.by_ref()
				.take_while(|&d| d != template::CLOSE)
				.collect();
			if let Some(expr) = index.parse::<usize>().ok().and_then(|i| tpl.vars.get(i))
				&& !exprs.contains(expr)
				&& exprs.len() < 8
			{
				exprs.push(expr.clone());
			}
		}
	}
	Inline {
		bytes: text.len(),
		has_php: text.contains(template::OPEN),
		php_exprs: exprs,
	}
}

/// The records of the tags found in `tpl`. `route` is the route of a tag that is written as it is.
fn records_of(
	ctx: &Ctx,
	tpl: &Template,
	place: &Place,
	route: &'static str,
	out: &mut Vec<Record>,
) {
	let site = |off: usize| match place {
		Place::Source(starts) => line_col(starts, tpl.source_offset(off)),
		Place::Expr(line, col) => {
			let newlines = tpl.text[..off].matches('\n').count();
			if newlines == 0 {
				(*line, *col)
			} else {
				(line + newlines, 1)
			}
		}
	};
	let push = |hit: &Hit, route: &'static str, out: &mut Vec<Record>| {
		let (line, col) = site(hit.start);
		let mut record = Record {
			file: ctx.file.to_owned(),
			line,
			col,
			route,
			site_scope: "product",
			route_note: None,
			kind: "script",
			src: None,
			class: "in-house".to_owned(),
			class_reason: "inline".to_owned(),
			target_status: "inline",
			target_reason: None,
			rel: None,
			script_type: hit.attr("type").map(|t| tpl.restore(t)),
			is_async: hit.has_attr("async"),
			defer: hit.has_attr("defer"),
			inline: None,
			reach: None,
		};
		if hit.kind == Kind::Link {
			record.kind = "link";
			record.rel = hit.attr("rel").map(|r| tpl.restore(r));
		}
		let url = if hit.kind == Kind::Link {
			hit.attr("href")
		} else {
			hit.attr("src")
		};
		if let Some(url) = url {
			let src = resolve(url, tpl, ctx.cfg, &ctx.vars, ctx.file);
			let (class, reason) = classify(&src, ctx.cfg);
			record.route_note.clone_from(&src.note);
			record.target_status = src.target;
			record.target_reason.clone_from(&src.reason);
			record.src = Some(src);
			record.class = class;
			record.class_reason = reason;
		} else if let Some(body) = &hit.body {
			record.route = if route == "tpl_script_tag" {
				"inline_script"
			} else {
				route
			};
			record.inline = Some(inline_of(tpl, body));
		}
		out.push(record);
	};
	for hit in scan_tags(&tpl.text) {
		if hit.kind == Kind::Link && !is_resource_link(&hit) {
			continue;
		}
		push(&hit, route, out);
		if let Some(body) = &hit.body {
			for written in scan_document_write(&tpl.text, body) {
				push(&written, "document_write", out);
			}
		}
	}
}

fn is_call(kind: &str) -> bool {
	matches!(
		kind,
		"function_call_expression"
			| "member_call_expression"
			| "scoped_call_expression"
			| "nullsafe_member_call_expression"
	)
}

fn element_expr(element: Node<'_>) -> Option<Node<'_>> {
	let last = u32::try_from(element.named_child_count())
		.ok()?
		.checked_sub(1)?;
	element.named_child(last)
}

/// `$_header['js'][] = ...` and `$_header['js'] = array(...)`: the expressions that are pushed.
fn pushed_exprs<'t>(assign: Node<'t>, src: &str) -> Vec<Node<'t>> {
	let Some(left) = assign.child_by_field_name("left") else {
		return Vec::new();
	};
	let left_text: String = src[left.byte_range()]
		.chars()
		.filter(|c| !c.is_whitespace())
		.collect();
	// only the header array: `$response['js'] = ...` is not a tag
	let left_text = left_text.replace('"', "'");
	let push = left_text == "$_header['js'][]";
	let whole = left_text == "$_header['js']";
	let Some(right) = assign.child_by_field_name("right") else {
		return Vec::new();
	};
	if push {
		vec![right]
	} else if whole && right.kind() == "array_creation_expression" {
		let mut cursor = right.walk();
		right
			.named_children(&mut cursor)
			.filter(|c| c.kind() == "array_element_initializer")
			.filter_map(element_expr)
			.collect()
	} else if whole {
		vec![right]
	} else {
		Vec::new()
	}
}

fn call_name<'a>(node: Node, src: &'a str) -> &'a str {
	["name", "function"]
		.iter()
		.find_map(|f| node.child_by_field_name(f))
		.map_or("", |n| &src[n.byte_range()])
}

fn parse_php(src: &str) -> Option<Tree> {
	let mut parser = Parser::new();
	let language: Language = tree_sitter_php::LANGUAGE_PHP.into();
	parser.set_language(&language).ok()?;
	parser.parse(src, None)
}

fn scan_header_pushes(ctx: &Ctx, src: &str, tree: &Tree, out: &mut Vec<Record>) {
	let mut stack = vec![tree.root_node()];
	while let Some(node) = stack.pop() {
		if node.kind() == "assignment_expression" {
			for expr in pushed_exprs(node, src) {
				let mut tpl = Template::default();
				eval_expr(expr, src, &mut tpl);
				if tpl.text.trim().is_empty() {
					continue; // `$_header['js'][] = '';`
				}
				let pos = expr.start_position();
				let before = out.len();
				records_of(
					ctx,
					&tpl,
					&Place::Expr(pos.row + 1, pos.column + 1),
					"header_js_array",
					out,
				);
				if out.len() == before {
					out.push(unresolved(ctx, expr, src));
				}
			}
		}
		let mut cursor = node.walk();
		let mut children: Vec<Node> = node.children(&mut cursor).collect();
		children.reverse();
		stack.extend(children);
	}
}

/// A push that has no tag in its text: a helper that returns the tag, or an expression that cannot be read.
fn unresolved(ctx: &Ctx, expr: Node, src: &str) -> Record {
	let pos = expr.start_position();
	let text = src[expr.byte_range()].to_owned();
	let (route, note, keys) = if is_call(expr.kind()) {
		let name = call_name(expr, src);
		(
			"helper_returns_tag",
			Some(format!("returned by {name}()")),
			vec![name.to_owned()],
		)
	} else {
		(
			"header_js_array",
			Some("no script tag in the pushed expression".to_owned()),
			Vec::new(),
		)
	};
	let call_detail = keys.first().cloned().unwrap_or_default();
	Record {
		file: ctx.file.to_owned(),
		line: pos.row + 1,
		col: pos.column + 1,
		route,
		site_scope: "product",
		route_note: note,
		kind: "script",
		src: Some(Src {
			raw: text,
			search_keys: keys,
			confidence: "fuzzy",
			..Src::default()
		}),
		class: "unknown".to_owned(),
		class_reason: if route == "helper_returns_tag" {
			"helper_call"
		} else {
			"unreadable"
		}
		.to_owned(),
		target_status: "unresolved",
		target_reason: Some(Reason {
			code: if route == "helper_returns_tag" {
				"helper_call"
			} else {
				"no_tag_in_expression"
			},
			detail: if route == "helper_returns_tag" {
				call_detail
			} else {
				"the pushed expression holds no script tag".to_owned()
			},
		}),
		rel: None,
		script_type: None,
		is_async: false,
		defer: false,
		inline: None,
		reach: None,
	}
}

/// The tags of one file; `rel` is the repository-relative path.
#[must_use]
pub fn scan_file(cfg: &Config, rel: &str) -> Vec<Record> {
	let Ok(bytes) = fs::read(Path::new(&cfg.root).join(rel)) else {
		return Vec::new();
	};
	scan_source(cfg, rel, &String::from_utf8_lossy(&bytes))
}

/// The tags of a file whose text is already read.
#[must_use]
pub fn scan_source(cfg: &Config, rel: &str, src: &str) -> Vec<Record> {
	let src = src.to_owned();
	let ctx = Ctx {
		cfg,
		file: rel,
		vars: cfg.vars_for(rel),
	};
	let mut out = Vec::new();
	let lower = src.to_ascii_lowercase();
	let has_tags = lower.contains("<script") || lower.contains("<link");
	let has_pushes = src.contains("'js'") || src.contains("\"js\"");
	if !has_tags && !has_pushes {
		return out;
	}
	// parsed once: the HTML of the file and the strings pushed onto `$_header['js']` both come from this tree
	let tree = parse_php(&src);
	if has_tags {
		let starts = line_starts(&src);
		let tpl = html_template(&src, tree.as_ref());
		records_of(
			&ctx,
			&tpl,
			&Place::Source(&starts),
			"tpl_script_tag",
			&mut out,
		);
	}
	if has_pushes && let Some(tree) = &tree {
		scan_header_pushes(&ctx, &src, tree, &mut out);
	}
	if cfg.is_sample(rel) {
		for record in &mut out {
			record.site_scope = "sample";
		}
	}
	out.sort_by_key(|r| (r.line, r.col));
	out
}

/// Where a piece of JavaScript of a template is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
	/// the body of `<script>` without `src`
	Inline,
	/// the value of `onclick="..."` and the like; HTML entities (`&quot;`) are not decoded in the range
	EventAttribute,
	/// the code of `href="javascript:..."`
	JavascriptUrl,
}

/// A piece of JavaScript of a file, as byte ranges of the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineScript {
	pub kind: ScriptKind,
	/// the code: between `<script ...>` and `</script>`, the value of the attribute, the code after `javascript:`
	pub body: Range<usize>,
	/// the PHP islands in the body, in order
	pub islands: Vec<Island>,
}

/// The inline scripts and the event attributes of a `.tpl` / `.php` file, in order of their place.
/// What is only written by a PHP string (`$_header['js'][] = '<script>...'`) is not found here.
#[must_use]
pub fn inline_scripts(src: &str) -> Vec<InlineScript> {
	let lower = src.to_ascii_lowercase();
	if !(lower.contains("<script") || lower.contains(" on") || lower.contains("javascript:")) {
		return Vec::new();
	}
	let tree = parse_php(src);
	let tpl = html_template(src, tree.as_ref());
	let islands_in = |range: &Range<usize>| -> Vec<Island> {
		tpl.text[range.clone()]
			.match_indices(template::OPEN)
			.filter_map(|(at, _)| {
				let number: String = tpl.text[range.start + at + 1..]
					.chars()
					.take_while(|&c| c != template::CLOSE)
					.collect();
				number.parse::<usize>().ok()
			})
			.filter_map(|i| tpl.islands.get(i).cloned())
			.collect()
	};
	let mut scripts = Vec::new();
	for hit in scan_tags(&tpl.text) {
		let Some(body) = hit.body else { continue };
		scripts.push(InlineScript {
			kind: ScriptKind::Inline,
			islands: islands_in(&body),
			body: tpl.source_offset(body.start)..tpl.source_offset(body.end),
		});
	}
	for attr in scan_code_attributes(&tpl.text) {
		scripts.push(InlineScript {
			kind: if attr.name == "href" {
				ScriptKind::JavascriptUrl
			} else {
				ScriptKind::EventAttribute
			},
			islands: islands_in(&attr.code),
			body: tpl.source_offset(attr.code.start)..tpl.source_offset(attr.code.end),
		});
	}
	scripts.sort_by_key(|s| s.body.start);
	scripts
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn event_attributes_and_javascript_urls_are_scripts_too() {
		let src = "<a href=\"javascript:go(<?php echo $id; ?>);\" onclick=\"show('x'); return false;\" class=\"c\">y</a>\n<script>var a;</script>\n<input onchange='f(&quot;z&quot;)'>";
		let scripts = inline_scripts(src);
		let found: Vec<(ScriptKind, &str)> = scripts
			.iter()
			.map(|s| (s.kind, &src[s.body.clone()]))
			.collect();
		assert_eq!(
			found,
			[
				(ScriptKind::JavascriptUrl, "go(<?php echo $id; ?>);"),
				(ScriptKind::EventAttribute, "show('x'); return false;"),
				(ScriptKind::Inline, "var a;"),
				(ScriptKind::EventAttribute, "f(&quot;z&quot;)"),
			]
		);
		assert_eq!(scripts[0].islands.len(), 1);
	}

	#[test]
	fn inline_scripts_are_found_with_their_php_islands() {
		let src = "<p>x</p>\n<script type=\"text/javascript\">\nvar a = <?php echo json_encode($x); ?>;\n<?php if ($y) { ?>b();<?php } ?>\n</script>\n<script src=\"/a.js\"></script>";
		let scripts = inline_scripts(src);
		assert_eq!(scripts.len(), 1);
		assert_eq!(scripts[0].kind, ScriptKind::Inline);
		let body = &src[scripts[0].body.clone()];
		assert!(body.starts_with("\nvar a = <?php"), "{body:?}");
		assert!(body.ends_with("<?php } ?>\n"), "{body:?}");
		let islands: Vec<(&str, bool)> = scripts[0]
			.islands
			.iter()
			.map(|i| (&src[i.range.clone()], i.prints))
			.collect();
		assert_eq!(
			islands,
			[
				("<?php echo json_encode($x); ?>", true),
				("<?php if ($y) { ?>", false),
				("<?php } ?>", false)
			]
		);
	}
}
