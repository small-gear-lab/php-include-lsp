//! Variable scopes, variable definitions and include statements of a PHP file, read from its tree-sitter syntax tree.
//!
//! A port of `bin/scope_ts.py` (the regex fallback `bin/scope.py` is not ported: the grammar is compiled in).
//! One tree-sitter query finds the interesting nodes; they are sorted by position while tracking which function each is in.
//! Lines are 0-based, variable names do not include the `$`. Scope 0 is the file level.

use std::{cell::RefCell, collections::HashMap, sync::LazyLock};

use streaming_iterator::StreamingIterator;
use tree_sitter::{Language, Node, Parser, Query, QueryCursor, Tree};

static LANGUAGE: LazyLock<Language> = LazyLock::new(|| tree_sitter_php::LANGUAGE_PHP.into());
static QUERY: LazyLock<Query> = LazyLock::new(|| {
	Query::new(
		&LANGUAGE,
		r"
[(function_definition) (method_declaration) (anonymous_function) (arrow_function)] @func
(assignment_expression left: (_) @assign)
(augmented_assignment_expression left: (_) @assign)
(reference_assignment_expression left: (_) @assign)
(foreach_statement) @foreach
(global_declaration) @global
(static_variable_declaration name: (variable_name) @static)
(catch_clause name: (variable_name) @catch)
(arguments (argument (variable_name) @argvar))
[(include_expression) (include_once_expression) (require_expression) (require_once_expression)] @include
",
	)
	.expect("the query is valid")
});

const SUPER: [&str; 10] = [
	"this", "GLOBALS", "_GET", "_POST", "_SERVER", "_COOKIE", "_FILES", "_ENV", "_REQUEST",
	"_SESSION",
];
const ACCESS: [&str; 3] = [
	"subscript_expression",
	"member_access_expression",
	"nullsafe_member_access_expression",
];
const PARAMS: [&str; 3] = [
	"simple_parameter",
	"variadic_parameter",
	"property_promotion_parameter",
];

thread_local! {
	static PARSER: RefCell<Parser> = RefCell::new({
		let mut parser = Parser::new();
		parser.set_language(&LANGUAGE).expect("the grammar loads");
		parser
	});
}

/// What `parse` returns.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Parsed {
	/// `(id, start line, end line)` of the bodies of functions, methods and closures (in order of appearance)
	pub scopes: Vec<(u32, usize, usize)>,
	/// `(scope id, variable name)` -> the first line where it is defined
	pub defs: HashMap<(u32, String), usize>,
	/// `(line, column in characters, scope id)` of each include / require statement (the position of the keyword)
	pub includes: Vec<(usize, usize, u32)>,
}

/// The id of the innermost function scope containing `line` (0 if none).
#[must_use]
pub fn scope_at(scopes: &[(u32, usize, usize)], line: usize) -> u32 {
	let mut best: Option<(u32, usize)> = None;
	for &(id, start, end) in scopes {
		if start <= line && line <= end && best.is_none_or(|(_, best_start)| start >= best_start) {
			best = Some((id, start));
		}
	}
	best.map_or(0, |(id, _)| id)
}

fn variable_name(node: Node, data: &[u8]) -> String {
	let text = String::from_utf8_lossy(&data[node.start_byte()..node.end_byte()]).into_owned();
	text.chars().skip(1).collect() // drop the $
}

/// The variable an assignment target ultimately writes to ($a, $a[...], $a->b ...).
fn base_var(mut node: Node) -> Option<Node> {
	while ACCESS.contains(&node.kind()) {
		node = node.named_child(0)?;
	}
	(node.kind() == "variable_name").then_some(node)
}

/// Every `variable_name` in the subtree (destructuring targets, foreach targets).
fn all_vars(node: Node) -> Vec<Node> {
	let mut out = Vec::new();
	let mut stack = vec![node];
	while let Some(n) = stack.pop() {
		if n.kind() == "variable_name" {
			out.push(n);
		} else {
			let mut cursor = n.walk();
			stack.extend(n.children(&mut cursor));
		}
	}
	out
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
	Func,
	Assign,
	Foreach,
	Global,
	Static,
	Catch,
	ArgVar,
	Include,
}

/// The nodes the query found, as events sorted by position; a function comes before anything that starts at the same byte.
fn collect_events<'t>(tree: &'t Tree, data: &[u8]) -> Vec<(usize, u8, Kind, Node<'t>)> {
	let mut events: Vec<(usize, u8, Kind, Node)> = Vec::new();
	let mut cursor = QueryCursor::new();
	let mut captures = cursor.captures(&QUERY, tree.root_node(), data);
	let names = QUERY.capture_names();
	let mut by_kind: HashMap<&str, Vec<Node>> = HashMap::new();
	while let Some((m, index)) = captures.next() {
		let capture = m.captures()[*index];
		by_kind
			.entry(names[capture.index as usize])
			.or_default()
			.push(capture.node);
	}
	for node in by_kind.get("func").into_iter().flatten() {
		if node.kind() == "method_declaration" && node.child_by_field_name("body").is_none() {
			continue; // abstract / interface method: no body, no scope
		}
		events.push((node.start_byte(), 0, Kind::Func, *node));
	}
	for (name, kind) in [
		("assign", Kind::Assign),
		("foreach", Kind::Foreach),
		("global", Kind::Global),
		("static", Kind::Static),
		("catch", Kind::Catch),
		("argvar", Kind::ArgVar),
		("include", Kind::Include),
	] {
		for node in by_kind.get(name).into_iter().flatten() {
			events.push((node.start_byte(), 1, kind, *node));
		}
	}
	events.sort_by_key(|e| (e.0, e.1)); // stable, like Python's sort
	events
}

/// Define the variable `node` names in `scope`; the first line it is seen on is kept.
fn define(data: &[u8], node: Node, scope: u32, result: &mut Parsed) {
	let name = variable_name(node, data);
	if SUPER.contains(&name.as_str()) {
		return;
	}
	let row = node.start_position().row;
	let slot = result.defs.entry((scope, name)).or_insert(row);
	if row < *slot {
		*slot = row;
	}
}

/// A function opens the scope `id`: its parameters and the variables of a `use` clause belong to it (`use (&$x)` can also create
/// `$x` in the enclosing scope).
fn open_function(data: &[u8], node: Node, enclosing: u32, id: u32, result: &mut Parsed) {
	result
		.scopes
		.push((id, node.start_position().row, node.end_position().row));
	if let Some(params) = node.child_by_field_name("parameters") {
		let mut c = params.walk();
		for p in params.named_children(&mut c) {
			if PARAMS.contains(&p.kind())
				&& let Some(v) = p.child_by_field_name("name")
			{
				define(data, v, id, result);
			}
		}
	}
	let mut c = node.walk();
	for child in node.children(&mut c) {
		if child.kind() == "anonymous_function_use_clause" {
			let mut c2 = child.walk();
			for item in child.children(&mut c2) {
				let by_ref = item.kind() == "by_ref";
				for v in all_vars(item) {
					define(data, v, id, result);
					if by_ref {
						define(data, v, enclosing, result);
					}
				}
			}
		}
	}
}

/// The variables a `foreach` assigns: what comes after `as`, up to the closing parenthesis.
fn define_foreach(data: &[u8], node: Node, scope: u32, result: &mut Parsed) {
	let mut after = false;
	let mut c = node.walk();
	for child in node.children(&mut c) {
		if child.kind() == "as" {
			after = true;
		} else if child.kind() == ")" {
			break;
		} else if after {
			for v in all_vars(child) {
				define(data, v, scope, result);
			}
		}
	}
}

/// Whether the variable is an argument of `isset`, `empty` or `unset`: those do not define it.
fn is_probe_argument(node: Node, data: &[u8]) -> bool {
	let call = node
		.parent()
		.and_then(|p| p.parent())
		.and_then(|p| p.parent());
	let function = call
		.filter(|c| c.kind() == "function_call_expression")
		.and_then(|c| c.child_by_field_name("function"));
	function.is_some_and(|f| {
		let text = data[f.start_byte()..f.end_byte()].to_ascii_lowercase();
		matches!(text.as_slice(), b"isset" | b"empty" | b"unset")
	})
}

#[must_use]
pub fn parse(data: &[u8]) -> Parsed {
	let Some(tree) = PARSER.with(|parser| parser.borrow_mut().parse(data, None)) else {
		return Parsed::default();
	};
	let mut result = Parsed::default();
	let mut stack: Vec<(usize, u32)> = Vec::new(); // (end byte, scope id) of the functions that contain the current position
	let mut next_id = 0u32;
	let mut lines: Option<Vec<&[u8]>> = None;
	for (start, _, kind, node) in collect_events(&tree, data) {
		while stack.last().is_some_and(|&(end, _)| end <= start) {
			stack.pop();
		}
		let scope = stack.last().map_or(0, |&(_, id)| id);
		match kind {
			Kind::Func => {
				next_id += 1;
				open_function(data, node, scope, next_id, &mut result);
				stack.push((node.end_byte(), next_id));
			}
			Kind::Assign => {
				if matches!(node.kind(), "list_literal" | "array_creation_expression") {
					for v in all_vars(node) {
						define(data, v, scope, &mut result);
					}
				} else if let Some(v) = base_var(node) {
					define(data, v, scope, &mut result);
				}
			}
			Kind::Foreach => define_foreach(data, node, scope, &mut result),
			Kind::Global => {
				let mut c = node.walk();
				for child in node.children(&mut c) {
					if child.kind() == "variable_name" {
						define(data, child, scope, &mut result);
					}
				}
			}
			Kind::ArgVar => {
				if !is_probe_argument(node, data) {
					define(data, node, scope, &mut result); // a variable passed directly to a call may be defined by reference
				}
			}
			Kind::Static | Kind::Catch => define(data, node, scope, &mut result),
			Kind::Include => {
				let lines = lines.get_or_insert_with(|| data.split(|&b| b == b'\n').collect());
				let (row, col) = (node.start_position().row, node.start_position().column);
				let line = lines.get(row).copied().unwrap_or_default();
				let col_chars = String::from_utf8_lossy(&line[..col.min(line.len())])
					.chars()
					.count();
				result.includes.push((row, col_chars, scope));
			}
		}
	}
	result
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn scopes_definitions_and_includes() {
		let src = "<html>\n<?php\n$a = 1;\nforeach ($rows as $k => $v) { $b[] = $v; }\nlist($x, $y) = foo();\ninclude 'a.php';\nfunction f($arg) {\n    $loc = 1;\n    include 'b.php';\n}\n?>\n";
		let r = parse(src.as_bytes());
		assert_eq!(r.defs.get(&(0, "a".to_owned())), Some(&2));
		assert_eq!(r.defs.get(&(0, "k".to_owned())), Some(&3));
		assert_eq!(r.defs.get(&(0, "x".to_owned())), Some(&4));
		assert_eq!(r.defs.get(&(1, "arg".to_owned())), Some(&6));
		assert_eq!(r.defs.get(&(1, "loc".to_owned())), Some(&7));
		assert_eq!(r.includes, vec![(5, 0, 0), (8, 4, 1)]);
		assert_eq!(r.scopes, vec![(1, 6, 9)]);
		assert_eq!(scope_at(&r.scopes, 7), 1);
		assert_eq!(scope_at(&r.scopes, 2), 0);
	}
}
