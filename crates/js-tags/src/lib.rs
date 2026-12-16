//! The script tags of a PHP repository: where each is written, where it loads from, who wrote it (see `docs/js-tags.md`).
//!
//! The index holds static facts of the current tree only. It knows nothing about git history.

mod config;
mod helper;
mod jsfacts;
mod page;
mod query;
mod reach;
mod resolve;
mod rewrite;
mod store;
mod suggest;
mod tag;
mod template;

use std::{fs, ops::Range, path::Path};

use serde_json::{Value, json};
use tree_sitter::{Language, Node, Parser, Tree};

pub use config::{Config, Rule};
pub use helper::{Forward, HelperIndex, HelperTag};
pub use include_index::Index;
pub use jsfacts::JsFacts;
pub use page::{PageCache, PageSet};
pub use query::{
	Annotator, Find, PagesOf, entries_of, file_tags, find_tags, page_scripts, pages_of, who_loads,
};
pub use reach::{Reach, ReachCache};
pub use resolve::Reason;
use resolve::{Src, classify, resolve};
pub use rewrite::Rewrites;
pub use store::{FileScan, Store};
pub use suggest::{find_htaccess, suggest};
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

/// The text of an array that tags are pushed onto, written the same way whatever the spaces and the quotes:
/// `$_header [ "js" ][]` is `$_header['js']`. The `[]` of a push is left out.
pub(crate) fn normalize_array(expr: &str) -> String {
	let flat: String = expr
		.chars()
		.filter(|c| !c.is_whitespace())
		.collect::<String>()
		.replace('"', "'");
	flat.strip_suffix("[]").unwrap_or(&flat).to_owned()
}

/// A template that prints an array that tags are pushed onto (`foreach ($tags as $tag) { echo $tag; }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Printer {
	pub file: String,
	pub line: usize,
}

/// A loop over one of the arrays of `jsPushArrays`: the file reads the array, to print it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reader {
	/// the array, written as `normalize_array` writes it
	pub array: String,
	pub line: usize,
}

/// What is read from one file: the tags, and the loops that print the arrays of `jsPushArrays`.
#[derive(Debug, Default)]
pub struct Analysis {
	pub records: Vec<Record>,
	pub readers: Vec<Reader>,
	/// the functions the functions of the file call (for the helpers that return what another helper returns)
	pub forwards: Vec<Forward>,
	/// whether the file has inline scripts or event attributes
	pub has_inline: bool,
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
	/// the function or method whose body writes the tag (`php_string_tag`)
	pub function: Option<String>,
	/// the array the tag is pushed onto (`php_array_push`, and the calls of helpers pushed onto a `jsPushArrays`)
	pub push_target: Option<String>,
	/// the templates that print the array the tag is pushed onto, in the pages the file belongs to (see `Annotator`)
	pub emitted_by: Vec<Printer>,
	/// for `helper_returns_tag`: the tags of the function that is called (see `HelperIndex::link`)
	pub helper_tags: Vec<HelperTag>,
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
	/// the URLs in the strings of the script, the globals it defines and the names it calls (see `jsfacts`)
	pub facts: JsFacts,
}

impl Inline {
	/// Strings to give to `git log -S` / `rg`: the URLs as they are written (no scheme, no query) and the globals.
	#[must_use]
	pub fn search_keys(&self) -> Vec<String> {
		let mut keys: Vec<String> = Vec::new();
		for url in &self.facts.urls {
			let bare = url
				.split_once("//")
				.map_or(url.as_str(), |(_, rest)| rest)
				.split('?')
				.next()
				.unwrap_or("");
			if !bare.is_empty() && !keys.iter().any(|k| k == bare) {
				keys.push(bare.to_owned());
			}
		}
		for name in &self.facts.globals {
			if name.len() >= 4 && !keys.contains(name) {
				keys.push(name.clone());
			}
		}
		keys
	}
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
			"function": self.function,
			"push_target": self.push_target,
			"helper_tags": (self.route == "helper_returns_tag").then(|| self.helper_tags.iter().map(HelperTag::to_json).collect::<Vec<_>>()),
			"kind": self.kind,
			"src": src,
			"class": self.class,
			"class_reason": self.class_reason,
			"target_status": self.target_status,
			"target_reason": self.target_reason.as_ref().map(|r| json!({"code": r.code, "detail": r.detail})),
			"attrs": attrs,
			"inline": self.inline.as_ref().map(|i| json!({
				"bytes": i.bytes, "has_php": i.has_php, "php_exprs": i.php_exprs,
				"urls": i.facts.urls, "hosts": i.facts.hosts, "globals": i.facts.globals, "calls": i.facts.calls,
				"search_keys": i.search_keys(),
			})),
			"emitted_by": (!self.emitted_by.is_empty()).then(|| self.emitted_by.iter().map(|p| json!({"file": p.file, "line": p.line})).collect::<Vec<_>>()),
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
		facts: jsfacts::facts(text),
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
			function: None,
			push_target: None,
			helper_tags: Vec::new(),
			emitted_by: Vec::new(),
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
		if hit.kind == Kind::Pixel {
			record.kind = "beacon-pixel";
			if route == "tpl_script_tag" {
				record.route = "tpl_beacon_pixel";
			}
		}
		let url = if hit.kind == Kind::Link {
			hit.attr("href")
		} else {
			hit.attr("src")
		};
		if let Some(url) = url {
			let src = resolve(url, tpl, ctx.cfg, &ctx.vars, ctx.file);
			// a 1x1 image of this site is a spacer, not a measurement: only what another host serves (or what is not known) is kept
			if hit.kind == Kind::Pixel
				&& (src.own || !matches!(src.target, "external" | "unresolved" | "partial"))
			{
				return;
			}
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

/// What an assignment pushes onto an array: the array (`$x['k'][] = ...` and `$x['k'] = ...` are both `$x['k']`) and, for a
/// push, the value; for `= array(...)` each element.
fn assigned_array<'t>(assign: Node<'t>, src: &str) -> Option<(String, Vec<Node<'t>>)> {
	let left = assign.child_by_field_name("left")?;
	if left.kind() != "subscript_expression" {
		return None;
	}
	let left_text = &src[left.byte_range()];
	let target = normalize_array(left_text);
	let right = assign.child_by_field_name("right")?;
	let push = left_text.trim_end().ends_with("[]");
	let values = if !push && right.kind() == "array_creation_expression" {
		let mut cursor = right.walk();
		right
			.named_children(&mut cursor)
			.filter(|c| c.kind() == "array_element_initializer")
			.filter_map(element_expr)
			.collect()
	} else {
		vec![right]
	};
	Some((target, values))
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

/// The arguments of the calls of `file_get_contents(...)` in an expression: the file is read and put into the page.
fn file_get_contents_args(expr: Node, src: &str) -> Vec<String> {
	let mut found = Vec::new();
	let mut stack = vec![expr];
	while let Some(node) = stack.pop() {
		if node.kind() == "function_call_expression"
			&& node
				.child_by_field_name("function")
				.is_some_and(|f| src[f.byte_range()].eq_ignore_ascii_case("file_get_contents"))
			&& let Some(arguments) = node.child_by_field_name("arguments")
			&& let Some(first) = arguments.named_child(0)
		{
			found.push(src[first.byte_range()].trim().to_owned());
		}
		let mut cursor = node.walk();
		let children: Vec<Node> = node.children(&mut cursor).collect();
		stack.extend(children);
	}
	found.reverse();
	found
}

/// A file that PHP reads and puts into the page (`file_get_contents(G_TPL_PATH . 'x.js')` inside a script tag or a push): the file is
/// part of the page, as when it is included.
fn embedded_record(ctx: &Ctx, expr: Node, src: &str, target: &str, arg: &str, rel: &str) -> Record {
	let pos = expr.start_position();
	Record {
		file: ctx.file.to_owned(),
		line: pos.row + 1,
		col: pos.column + 1,
		route: "php_file_contents",
		site_scope: "product",
		route_note: Some(format!("{arg} is read into the page")),
		function: enclosing_function(expr, src),
		push_target: Some(target.to_owned()),
		helper_tags: Vec::new(),
		emitted_by: Vec::new(),
		kind: "script",
		src: Some(Src {
			raw: arg.to_owned(),
			resolved: Some(rel.to_owned()),
			local_path: Some(rel.to_owned()),
			search_keys: rel
				.rsplit('/')
				.next()
				.map(str::to_owned)
				.into_iter()
				.collect(),
			confidence: "exact",
			target: "exists",
			own: true,
			..Src::default()
		}),
		class: "in-house".to_owned(),
		class_reason: "embedded_file".to_owned(),
		target_status: "exists",
		target_reason: None,
		rel: None,
		script_type: None,
		is_async: false,
		defer: false,
		inline: None,
		reach: None,
	}
}

/// Reads what is pushed onto the arrays the settings name (`jsPushArrays`) when it is not a tag but a call or an expression that cannot
/// be read: a helper that returns the tags (`$tags[] = $widget->getJavaScriptTag()`), or a file that is read into the page
/// (`file_get_contents(...)`). The tags that are written as strings are read by `scan_php_strings`, wherever they are pushed.
fn scan_pushed_calls(ctx: &Ctx, src: &str, tree: &Tree, out: &mut Vec<Record>) {
	let mut stack = vec![tree.root_node()];
	while let Some(node) = stack.pop() {
		if node.kind() == "assignment_expression"
			&& let Some((target, values)) = assigned_array(node, src)
			&& ctx.cfg.push_arrays.contains(&target)
		{
			for expr in values {
				let mut tpl = Template::default();
				eval_expr(expr, src, &mut tpl);
				if tpl.text.trim().is_empty() {
					continue; // nothing is pushed
				}
				let mut explained = false;
				for arg in file_get_contents_args(expr, src) {
					for rel in ctx.cfg.paths_of(ctx.file, &arg) {
						out.push(embedded_record(ctx, expr, src, &target, &arg, &rel));
						explained = true;
					}
				}
				// a string with a tag in the expression (`sprintf('<script>%s</script>', ...)`) is read as a string, and a block of
				// CSS (`<style>`) is neither a script nor a link
				let text = src[expr.byte_range()].to_ascii_lowercase();
				if explained
					|| ["<script", "<link", "<img", "<style"]
						.iter()
						.any(|tag| text.contains(tag))
				{
					continue;
				}
				out.push(unresolved(ctx, expr, src, &target));
			}
		}
		let mut cursor = node.walk();
		let mut children: Vec<Node> = node.children(&mut cursor).collect();
		children.reverse();
		stack.extend(children);
	}
}

/// The loops over the arrays of `jsPushArrays` (`foreach ($_header['js'] as $tag)`): a template that prints what was pushed.
fn scan_readers(cfg: &Config, src: &str, tree: &Tree) -> Vec<Reader> {
	let mut readers = Vec::new();
	let mut stack = vec![tree.root_node()];
	while let Some(node) = stack.pop() {
		if node.kind() == "foreach_statement"
			&& let Some(subject) = node.named_child(0)
		{
			let array = normalize_array(&src[subject.byte_range()]);
			if cfg.push_arrays.contains(&array) {
				readers.push(Reader {
					array,
					line: node.start_position().row + 1,
				});
			}
		}
		let mut cursor = node.walk();
		let children: Vec<Node> = node.children(&mut cursor).collect();
		stack.extend(children);
	}
	readers.sort_by_key(|r| r.line);
	readers
}

/// The calls in the bodies of the functions and methods of a file: who calls whom, by name.
fn scan_forwards(src: &str, tree: &Tree) -> Vec<Forward> {
	let mut forwards: Vec<Forward> = Vec::new();
	let mut seen: std::collections::HashSet<(usize, &str)> = std::collections::HashSet::new();
	// the nodes still to visit, each with the function (an index into `functions`) whose body it is in
	let mut functions: Vec<String> = Vec::new();
	let mut stack: Vec<(Node, Option<usize>)> = vec![(tree.root_node(), None)];
	while let Some((node, mut function)) = stack.pop() {
		if matches!(node.kind(), "function_definition" | "method_declaration")
			&& let Some(name) = node.child_by_field_name("name")
		{
			functions.push(src[name.byte_range()].to_owned());
			function = Some(functions.len() - 1);
		} else if let Some(f) = function
			&& is_call(node.kind())
		{
			let callee = call_name(node, src).trim_start_matches('\\');
			if !callee.is_empty() && functions[f] != callee && seen.insert((f, callee)) {
				forwards.push(Forward {
					function: functions[f].clone(),
					callee: callee.to_owned(),
				});
			}
		}
		let mut cursor = node.walk();
		for child in node.children(&mut cursor) {
			stack.push((child, function));
		}
	}
	forwards
}

/// The name of the function or method whose body holds the node.
fn enclosing_function(node: Node, src: &str) -> Option<String> {
	let mut current = node.parent();
	while let Some(parent) = current {
		if matches!(parent.kind(), "function_definition" | "method_declaration") {
			return parent
				.child_by_field_name("name")
				.map(|n| src[n.byte_range()].to_owned());
		}
		current = parent.parent();
	}
	None
}

/// The array the node is pushed onto, if the node is (a part of) the value of such an assignment (`$x[] = ...`, `$x['k'] = array(...)`).
fn pushed_onto(node: Node, src: &str) -> Option<String> {
	let mut current = node.parent();
	while let Some(parent) = current {
		match parent.kind() {
			"assignment_expression" => return assigned_array(parent, src).map(|(target, _)| target),
			"expression_statement" | "function_definition" | "method_declaration" => return None,
			_ => current = parent.parent(),
		}
	}
	None
}

/// Tags that PHP code writes as strings (`$tags[] = '<script src="' . $base . 'x.js"></script>'`, `echo "<script ...>"`),
/// wherever they are pushed. A concatenation is read as one text; a tag in a function body is noted with the name of the
/// function, so that a call of it can be tied to the tags it writes; a tag pushed onto an array has that array as `push_target`.
fn scan_php_strings(ctx: &Ctx, src: &str, tree: &Tree, out: &mut Vec<Record>) {
	let mut stack = vec![tree.root_node()];
	while let Some(node) = stack.pop() {
		let concatenation = node.kind() == "binary_expression"
			&& node
				.child_by_field_name("operator")
				.is_some_and(|o| &src[o.byte_range()] == ".");
		if matches!(
			node.kind(),
			"string" | "encapsed_string" | "heredoc" | "nowdoc"
		) || concatenation
		{
			let text = src[node.byte_range()].to_ascii_lowercase();
			if text.contains("<script") || text.contains("<link") || text.contains("<img") {
				let mut tpl = Template::default();
				eval_expr(node, src, &mut tpl);
				let pos = node.start_position();
				let before = out.len();
				let target = pushed_onto(node, src);
				let route = if target.is_some() {
					"php_array_push"
				} else {
					"php_string_tag"
				};
				records_of(
					ctx,
					&tpl,
					&Place::Expr(pos.row + 1, pos.column + 1),
					route,
					out,
				);
				let function = enclosing_function(node, src);
				for record in &mut out[before..] {
					record.function.clone_from(&function);
					record.push_target.clone_from(&target);
					if record.route_note.is_none() {
						record.route_note = function
							.as_ref()
							.map(|f| format!("written by the function {f}"));
					}
				}
			}
			continue; // the parts of a string are read with it
		}
		let mut cursor = node.walk();
		let mut children: Vec<Node> = node.children(&mut cursor).collect();
		children.reverse();
		stack.extend(children);
	}
}

/// A push that has no tag in its text: a helper that returns the tag, or an expression that cannot be read.
fn unresolved(ctx: &Ctx, expr: Node, src: &str, target: &str) -> Record {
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
			"php_array_push",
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
		function: None,
		push_target: Some(target.to_owned()),
		helper_tags: Vec::new(),
		emitted_by: Vec::new(),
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
	analyze(cfg, rel, src).records
}

/// The tags of a file whose text is already read, and the loops of it that print the arrays of `jsPushArrays`.
#[must_use]
pub fn analyze(cfg: &Config, rel: &str, src: &str) -> Analysis {
	let src = src.to_owned();
	let ctx = Ctx {
		cfg,
		file: rel,
		vars: cfg.vars_for(rel),
	};
	let mut out = Vec::new();
	let lower = src.to_ascii_lowercase();
	let has_tags = lower.contains("<script") || lower.contains("<link") || lower.contains("<img");
	// the arrays the settings name: the variable (`$_header` of `$_header['js']`) tells whether the file may push onto one
	let has_pushes = ctx
		.cfg
		.push_arrays
		.iter()
		.any(|array| src.contains(array.split('[').next().unwrap_or(array)));
	let may_have_inline = may_have_inline_code(&lower);
	// a function that returns the output captured since a buffer was started is worth reading, though it has no tag itself
	let captures = ["ob_get_clean", "ob_get_contents", "ob_get_flush"]
		.iter()
		.any(|f| lower.contains(f));
	if !has_tags && !has_pushes && !may_have_inline && !captures {
		return Analysis::default();
	}
	// parsed once: the HTML of the file and the strings of the PHP code both come from this tree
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
	let mut readers = Vec::new();
	let mut forwards = Vec::new();
	if let Some(tree) = &tree {
		if src.contains("function") {
			forwards = scan_forwards(&src, tree);
		}
		if has_pushes {
			scan_pushed_calls(&ctx, &src, tree, &mut out);
			readers = scan_readers(cfg, &src, tree);
		}
		if has_tags {
			scan_php_strings(&ctx, &src, tree, &mut out);
		}
	}
	let scope = if cfg.is_sample(rel) {
		"sample"
	} else if cfg.is_vendor(rel) {
		"vendor"
	} else {
		"product"
	};
	for record in &mut out {
		record.site_scope = scope;
	}
	out.sort_by_key(|r| (r.line, r.col));
	Analysis {
		records: out,
		readers,
		forwards,
		has_inline: may_have_inline && !inline_scripts_in(&src, tree.as_ref()).is_empty(),
	}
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
	if !may_have_inline_code(&src.to_ascii_lowercase()) {
		return Vec::new();
	}
	inline_scripts_in(src, parse_php(src).as_ref())
}

/// Whether a file (its text in lower case) can have inline scripts, event attributes or `javascript:` URLs: worth a parse.
fn may_have_inline_code(lower: &str) -> bool {
	lower.contains("<script") || lower.contains("javascript:") || has_event_attribute(lower)
}

/// ` onclick=`, ` onchange =`: a space, `on`, letters, optional spaces, `=`. Text that only has ` on ` in it does not count.
fn has_event_attribute(lower: &str) -> bool {
	let bytes = lower.as_bytes();
	let mut from = 0;
	while let Some(at) = lower[from..].find(" on") {
		let mut i = from + at + 3;
		let letters = i;
		while i < bytes.len() && bytes[i].is_ascii_lowercase() {
			i += 1;
		}
		if i > letters {
			while i < bytes.len() && bytes[i] == b' ' {
				i += 1;
			}
			if bytes.get(i) == Some(&b'=') {
				return true;
			}
		}
		from += at + 3;
	}
	false
}

/// The inline scripts and event attributes of a file whose syntax tree is already there (see `inline_scripts`).
fn inline_scripts_in(src: &str, tree: Option<&Tree>) -> Vec<InlineScript> {
	let tpl = html_template(src, tree);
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

	fn php(src: &str) -> Vec<Record> {
		let cfg = Config::from_json(
			"/nonexistent",
			&serde_json::json!({"jsVendorPaths": ["libs"], "jsSamplePaths": ["sample"]}),
		);
		scan_source(&cfg, "page.php", src)
	}

	#[test]
	fn a_measurement_pixel_is_a_record_of_its_own_kind_and_a_spacer_is_not() {
		let records = php(
			"<img src=\"https://t.example/p.gif?x=1\" width=\"1\" height=\"1\" alt=\"\">\n\
			 <img src=\"/img/spacer.gif\" width=\"1\" height=\"1\">\n\
			 <img src=\"https://t.example/photo.jpg\" width=\"300\" height=\"200\">\n",
		);
		let found: Vec<(&str, &str, Option<&str>, Vec<String>)> = records
			.iter()
			.map(|r| {
				let src = r.src.as_ref().unwrap();
				(
					r.kind,
					r.route,
					src.host.as_deref(),
					src.search_keys.clone(),
				)
			})
			.collect();
		assert_eq!(
			found,
			[(
				"beacon-pixel",
				"tpl_beacon_pixel",
				Some("t.example"),
				vec!["t.example/p.gif".to_owned()]
			)]
		);
	}

	#[test]
	fn tags_written_as_php_strings_are_found_with_the_function_that_writes_them() {
		let records = php(
			"<?php\nfunction tags($v) {\n\treturn '<script src=\"/js/a.js\"></script>' . \"\\n\" . '<script src=\"/js/' . $v . '.js\"></script>';\n}\n\
			 echo \"<script src='/js/top.js'></script>\";\n\
			 $_header['style'][] = '<link rel=\"stylesheet\" href=\"/css/a.css\">';\n\
			 $_header['js'][] = '<script src=\"/js/pushed.js\"></script>';\n",
		);
		let found: Vec<(&str, Option<&str>, String, Option<&str>)> = records
			.iter()
			.map(|r| {
				(
					r.route,
					r.function.as_deref(),
					r.src.as_ref().map_or_else(String::new, |s| s.raw.clone()),
					r.push_target.as_deref(),
				)
			})
			.collect();
		assert_eq!(
			found,
			[
				("php_string_tag", Some("tags"), "/js/a.js".to_owned(), None),
				(
					"php_string_tag",
					Some("tags"),
					"/js/<?= $v ?>.js".to_owned(),
					None
				),
				("php_string_tag", None, "/js/top.js".to_owned(), None),
				// whatever the array is called: the array is data, not something the tool knows
				(
					"php_array_push",
					None,
					"/css/a.css".to_owned(),
					Some("$_header['style']")
				),
				(
					"php_array_push",
					None,
					"/js/pushed.js".to_owned(),
					Some("$_header['js']")
				),
			]
		);
	}

	#[test]
	fn a_call_pushed_onto_an_array_is_only_a_helper_call_when_the_settings_name_the_array() {
		let src =
			"<?php\n$_header['js'][] = $w->getJavaScriptTag();\n$other[] = $w->getJavaScriptTag();\n";
		let with = |arrays: serde_json::Value| {
			let cfg = Config::from_json("/nonexistent", &serde_json::json!({"jsPushArrays": arrays}));
			scan_source(&cfg, "page.php", src)
		};
		assert_eq!(
			with(serde_json::json!([])).len(),
			0,
			"nothing is known about the arrays"
		);
		let named = with(serde_json::json!(["$_header[\"js\"] [] "]));
		assert_eq!(named.len(), 1);
		assert_eq!(named[0].route, "helper_returns_tag");
		assert_eq!(named[0].push_target.as_deref(), Some("$_header['js']"));
		assert_eq!(named[0].line, 2);
	}

	#[test]
	fn raw_is_the_php_of_the_tag_as_it_is_written() {
		let cfg = Config::default();
		let src = "<script src=\"<?php echo $a['u']; ?>js/a.js\"></script>\n<script src=\"<?= $_root[url] ?>js/b.js\"></script>\n";
		let records = scan_source(&cfg, "a.tpl", src);
		let raw: Vec<&str> = records
			.iter()
			.filter_map(|r| r.src.as_ref().map(|s| s.raw.as_str()))
			.collect();
		assert_eq!(
			raw,
			["<?php echo $a['u']; ?>js/a.js", "<?= $_root[url] ?>js/b.js"]
		);
	}

	#[test]
	fn third_party_code_and_samples_have_a_scope_of_their_own() {
		let cfg = Config::from_json(
			"/nonexistent",
			&serde_json::json!({"jsVendorPaths": ["libs"], "jsSamplePaths": ["sample"]}),
		);
		let tag = "<script src=\"/js/a.js\"></script>";
		let scope = |file: &str| scan_source(&cfg, file, tag)[0].site_scope;
		assert_eq!(scope("libs/x.tpl"), "vendor");
		assert_eq!(scope("sample/x.tpl"), "sample");
		assert_eq!(scope("tpl/x.tpl"), "product");
	}

	#[test]
	fn only_text_that_looks_like_an_event_attribute_is_worth_a_parse() {
		assert!(has_event_attribute("<a onclick=\"x()\">"));
		assert!(has_event_attribute("<input type=text onchange = 'f()'>"));
		// ` on ` in a comment or a sentence is not an attribute
		assert!(!has_event_attribute(
			"// the check runs on every page, on top of the rest\n$on = 1; $o on"
		));
		assert!(!has_event_attribute(" on"));
	}

	#[test]
	fn a_file_says_whether_it_has_inline_code() {
		let cfg = Config::from_json("/nonexistent", &serde_json::json!({}));
		assert!(analyze(&cfg, "a.tpl", "<a onclick=\"go()\">x</a>").has_inline);
		assert!(analyze(&cfg, "b.tpl", "<script>var a;</script>").has_inline);
		assert!(!analyze(&cfg, "c.tpl", "<script src=\"/a.js\"></script>").has_inline);
		assert!(!analyze(&cfg, "d.php", "<?php // it runs on every page\n$x = 1;\n").has_inline);
	}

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
