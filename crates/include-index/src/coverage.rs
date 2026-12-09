//! Where a variable is defined, per include context.
//!
//! `Index::classify` / `Index::origin` stop at the first path that defines a variable ("one path is enough"). That hides a
//! template that is included by three files of which only two set `$title`. This module walks the same include flow
//! (the same line-order approximation, the same lazily resolved edges, the same limits on targets) but does not stop: every
//! include context is evaluated on its own, and the result says in how many of them the variable is defined, and which
//! include statements leave it undefined.
//!
//! * A *context* is one route from the file asked about up through the including files: the include statement that pulls the
//!   file in, and, when the includer does not define the variable before that statement, the statement that pulls the includer
//!   in, and so on, until a definition is found or a file without includers (a top-level script) is reached. Two include
//!   statements in one file are two contexts.
//! * An edge has a label (`exact`, `candidate`, `fuzzy`). The label of a route is the weakest label on it. A route whose
//!   labels are not all `exact` may not exist at all, so an undefined end of it is only *possibly* undefined
//!   (`undefined_confirmed` counts the routes of exact edges). A definition found through a weak edge counts as a definition,
//!   as it does for `classify` (errors lean toward hiding a diagnostic).
//! * A route that cannot be judged is *unknown*, never undefined: an include with an unknown target before the point (an
//!   unmapped constant, a vague pattern, a file that does not exist), a file with more includers than the limit, a cycle, the
//!   depth limit, and the budget of nodes. `complete` is false when there is one.
//! * Which statement defines the variable at run time is not known: this is the line-order approximation of the rest of the
//!   index (no control flow, conditional includes count as includes). "Defined" means that a definition precedes the include
//!   statement in the text, not that the variable is set when the code runs.
//!
//! The results of the nodes (file, scope, line) are memoised for one query, and the walk has a budget, so a big shared part
//! with many includers cannot blow up. A result that depends on where the walk is (a cycle, a limit) is not memoised.

use std::collections::{HashMap, HashSet};

use include_resolver::Label;

use crate::{Index, MAX_INCLUDERS, MAX_TARGETS, Ref, strength};

/// How many nodes (file, scope, line) one query examines before the rest of the routes are `Unknown(Budget)`.
pub const MAX_NODES: usize = 2000;
/// How many files one route may climb.
pub const MAX_DEPTH: usize = 24;
/// How many routes of each kind a report lists (the counts are always complete).
pub const MAX_ROUTES: usize = 16;

/// The limits of one query (`Limits::default()` for the normal ones).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
	pub nodes: usize,
	pub depth: usize,
	pub includers: usize,
}

impl Default for Limits {
	fn default() -> Self {
		Self {
			nodes: MAX_NODES,
			depth: MAX_DEPTH,
			includers: MAX_INCLUDERS,
		}
	}
}

/// What the routes say together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
	/// inside a function: the includers cannot define a variable of a function (Intelephense's verdict stays)
	NotApplicable,
	/// nothing includes the file (and nothing before the point defines the variable)
	NoIncluders,
	/// every route that could be judged defines it
	AllDefined,
	/// some routes define it and some do not
	Partial,
	/// no route that could be judged defines it
	NoneDefined,
	/// no route could be judged
	Indeterminate,
}

impl State {
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::NotApplicable => "not_applicable",
			Self::NoIncluders => "no_includers",
			Self::AllDefined => "all_defined",
			Self::Partial => "partial",
			Self::NoneDefined => "none_defined",
			Self::Indeterminate => "indeterminate",
		}
	}
}

/// Why a route could not be judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
	/// an include with an unknown target (or one that leads to such an include) comes before the point
	UnresolvedInclude { file: String, line: usize },
	/// the file has more includers than the limit (a shared part)
	TooManyIncluders(usize),
	/// the route came back to a node that is already on it
	Cycle,
	/// the route is longer than the depth limit
	Depth,
	/// the query used up its nodes
	Budget,
}

impl Reason {
	#[must_use]
	pub const fn as_str(&self) -> &'static str {
		match self {
			Self::UnresolvedInclude { .. } => "unresolved_include",
			Self::TooManyIncluders(_) => "too_many_includers",
			Self::Cycle => "cycle",
			Self::Depth => "depth_limit",
			Self::Budget => "budget",
		}
	}
}

/// One include statement of a route: in `file` at `line` / `col` (0-based), reaching the previous file of the route through an
/// edge with this label; `scope` is not 0 when the statement is inside a function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
	pub file: String,
	pub line: usize,
	pub col: usize,
	pub scope: u32,
	pub label: Label,
}

impl Hop {
	fn of(r: &Ref) -> Self {
		Self {
			file: r.src.clone(),
			line: r.inc.line,
			col: r.inc.col,
			scope: r.inc.scope,
			label: r.label,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
	/// a definition precedes the include statement (in `file` at `line`, which may be a file that was included earlier)
	Defined {
		file: String,
		line: usize,
	},
	/// the flow ends without a definition (the last hop is where it ends)
	Undefined,
	Unknown(Reason),
}

/// One include context.
///
/// `hops[0]` is the include statement that pulls the queried file in; the next one pulls the file of the first in, and so on.
/// `hops` is empty when the flow is decided in the queried file itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
	pub hops: Vec<Hop>,
	pub outcome: Outcome,
	/// the weakest label on the hops, and for a definition also the weakest edge between the hops and the definition
	pub label: Label,
}

/// The report of `Index::coverage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coverage {
	pub state: State,
	/// false when a route could not be judged (`unknown > 0`)
	pub complete: bool,
	/// the depth limit or the budget was hit
	pub truncated: bool,
	/// routes that define the variable (counts are exact; the lists below hold the first `MAX_ROUTES`)
	pub defined: usize,
	/// of those, the ones that rely on a candidate or fuzzy edge
	pub defined_possible: usize,
	/// routes that end without a definition
	pub undefined: usize,
	/// of those, the ones made of exact edges only: these are not a guess about which files exist
	pub undefined_confirmed: usize,
	pub unknown: usize,
	pub defined_routes: Vec<Route>,
	/// the routes of exact edges first
	pub undefined_routes: Vec<Route>,
	pub unknown_routes: Vec<Route>,
}

impl Coverage {
	/// How many include contexts were evaluated.
	#[must_use]
	pub const fn total(&self) -> usize {
		self
			.defined
			.saturating_add(self.undefined)
			.saturating_add(self.unknown)
	}

	/// Whether some include context is a confirmed gap while others define the variable: the case worth a warning.
	#[must_use]
	pub const fn has_confirmed_gap(&self) -> bool {
		matches!(self.state, State::Partial) && self.undefined_confirmed > 0
	}

	const fn empty(state: State) -> Self {
		Self {
			state,
			complete: true,
			truncated: false,
			defined: 0,
			defined_possible: 0,
			undefined: 0,
			undefined_confirmed: 0,
			unknown: 0,
			defined_routes: Vec::new(),
			undefined_routes: Vec::new(),
			unknown_routes: Vec::new(),
		}
	}
}

const fn label_of(strength: u8) -> Label {
	match strength {
		2 => Label::Exact,
		1 => Label::Candidate,
		_ => Label::Fuzzy,
	}
}

/// The result of one node, relative to the node: the hops of its routes start at the includers of the node's file.
#[derive(Clone, Default)]
struct Summary {
	/// by strength of the route (0 fuzzy, 1 candidate, 2 exact)
	defined: [usize; 3],
	undefined: [usize; 3],
	unknown: usize,
	defined_routes: Vec<Route>,
	undefined_routes: Vec<Route>,
	unknown_routes: Vec<Route>,
	/// the result depends on the walk (a cycle, a limit): it must not be reused for another node
	volatile: bool,
	/// the depth limit or the budget was hit
	truncated: bool,
}

impl Summary {
	fn defined(file: &str, line: usize, st: u8) -> Self {
		let mut s = Self::default();
		s.defined[usize::from(st)] = 1;
		s.defined_routes.push(Route {
			hops: Vec::new(),
			outcome: Outcome::Defined {
				file: file.to_owned(),
				line,
			},
			label: label_of(st),
		});
		s
	}

	fn undefined() -> Self {
		let mut s = Self::default();
		s.undefined[2] = 1;
		s.undefined_routes.push(Route {
			hops: Vec::new(),
			outcome: Outcome::Undefined,
			label: Label::Exact,
		});
		s
	}

	fn unknown(reason: Reason) -> Self {
		let mut s = Self {
			unknown: 1,
			..Self::default()
		};
		s.unknown_routes.push(Route {
			hops: Vec::new(),
			outcome: Outcome::Unknown(reason),
			label: Label::Exact,
		});
		s
	}

	/// This node as seen from the file it includes: one more hop in front of every route, and no route stronger than the hop.
	fn through(mut self, hop: &Hop) -> Self {
		let cap = usize::from(strength(hop.label));
		let lower = |counts: [usize; 3]| {
			let mut out = [0; 3];
			for (st, n) in counts.into_iter().enumerate() {
				out[st.min(cap)] += n;
			}
			out
		};
		self.defined = lower(self.defined);
		self.undefined = lower(self.undefined);
		for route in self
			.defined_routes
			.iter_mut()
			.chain(&mut self.undefined_routes)
			.chain(&mut self.unknown_routes)
		{
			route.hops.insert(0, hop.clone());
			route.label = label_of(strength(route.label).min(strength(hop.label)));
		}
		self
	}

	fn merge(&mut self, other: Self) {
		for st in 0..3 {
			self.defined[st] = self.defined[st].saturating_add(other.defined[st]);
			self.undefined[st] = self.undefined[st].saturating_add(other.undefined[st]);
		}
		self.unknown = self.unknown.saturating_add(other.unknown);
		self.volatile |= other.volatile;
		self.truncated |= other.truncated;
		Self::keep(&mut self.defined_routes, other.defined_routes);
		Self::keep(&mut self.undefined_routes, other.undefined_routes);
		Self::keep(&mut self.unknown_routes, other.unknown_routes);
	}

	/// Add routes to a list, the stronger ones first, at most `MAX_ROUTES`.
	fn keep(list: &mut Vec<Route>, more: Vec<Route>) {
		list.extend(more);
		list.sort_by_key(|r| std::cmp::Reverse(strength(r.label))); // a stable sort: the order of the walk stays
		list.truncate(MAX_ROUTES);
	}

	const fn volatile(mut self) -> Self {
		self.volatile = true;
		self
	}
}

type Key = (String, u32, usize, bool);

struct Walk<'a> {
	index: &'a Index,
	name: &'a str,
	limits: Limits,
	nodes_left: usize,
	memo: HashMap<Key, Summary>,
	stack: HashSet<Key>,
}

impl Walk<'_> {
	/// The routes of the include contexts of `path`, as far as `name` is concerned at `line` of scope `scope`.
	fn node(&mut self, path: &str, scope: u32, line: usize, own: bool, depth: usize) -> Summary {
		let key: Key = (path.to_owned(), scope, line, own);
		if let Some(done) = self.memo.get(&key) {
			return done.clone();
		}
		if self.stack.contains(&key) {
			return Summary::unknown(Reason::Cycle).volatile();
		}
		if depth >= self.limits.depth {
			let mut s = Summary::unknown(Reason::Depth).volatile();
			s.truncated = true;
			return s;
		}
		if self.nodes_left == 0 {
			let mut s = Summary::unknown(Reason::Budget).volatile();
			s.truncated = true;
			return s;
		}
		self.nodes_left -= 1;
		self.stack.insert(key.clone());
		let summary = self.expand(path, scope, line, own, depth);
		self.stack.remove(&key);
		if !summary.volatile {
			self.memo.insert(key, summary.clone());
		}
		summary
	}

	fn expand(&mut self, path: &str, scope: u32, line: usize, own: bool, depth: usize) -> Summary {
		let index = self.index;
		// 1. a definition before the point in the file itself
		if own
			&& let Some(&l) = index
				.get_parse(path)
				.defs
				.get(&(scope, self.name.to_owned()))
			&& l <= line
		{
			return Summary::defined(path, l, 2);
		}
		// 2. a file included before the point (in the same scope) defines it: every context of this file has it
		let includes = index.includes_of(path);
		for inc in includes.iter() {
			if inc.scope == scope && inc.line <= line {
				for (target, label) in index.targets_of(inc).0.into_iter().take(MAX_TARGETS) {
					if let Some((file, l, st)) = index.included_defines_cached(&target, self.name) {
						return Summary::defined(&file, l, st.min(strength(label)));
					}
				}
			}
		}
		// 3. an include with an unknown target before the point may define it: no verdict
		if let Some(at) = index.first_uncertain_include(path, scope, line) {
			return Summary::unknown(Reason::UnresolvedInclude {
				file: path.to_owned(),
				line: at,
			});
		}
		// 4. a function does not inherit variables from the file that calls it
		if scope != 0 {
			return Summary::undefined();
		}
		// 5. the contexts of the file: one per include statement that pulls it in
		let refs = index.includers_cached(path);
		if refs.len() > self.limits.includers {
			return Summary::unknown(Reason::TooManyIncluders(refs.len()));
		}
		if refs.is_empty() {
			return Summary::undefined(); // a top-level script
		}
		let mut total = Summary::default();
		for r in refs.iter() {
			let sub = self.node(&r.src, r.inc.scope, r.inc.line, true, depth + 1);
			total.merge(sub.through(&Hop::of(r)));
		}
		total
	}
}

impl Index {
	/// Whether `name` is defined at `line` (0-based) of `path` in each of the include contexts of the file, with the normal
	/// limits. `own`: definitions in `path` itself count (true for a question about a file, false for a diagnostic of
	/// Intelephense, which has already looked at them).
	#[must_use]
	pub fn coverage(&self, path: &str, line: usize, name: &str, own: bool) -> Coverage {
		self.coverage_with(path, line, name, own, Limits::default())
	}

	/// `coverage` with other limits.
	#[must_use]
	pub fn coverage_with(
		&self,
		path: &str,
		line: usize,
		name: &str,
		own: bool,
		limits: Limits,
	) -> Coverage {
		let scope = php_scope::scope_at(&self.get_parse(path).scopes, line);
		if scope != 0 {
			return Coverage::empty(State::NotApplicable);
		}
		let mut walk = Walk {
			index: self,
			name,
			limits,
			nodes_left: limits.nodes,
			memo: HashMap::new(),
			stack: HashSet::new(),
		};
		let summary = walk.node(path, scope, line, own, 0);
		let sum = |counts: [usize; 3]| counts.iter().fold(0_usize, |a, n| a.saturating_add(*n));
		let (defined, undefined) = (sum(summary.defined), sum(summary.undefined));
		let top_level = summary.undefined_routes.len() == 1
			&& summary.undefined_routes[0].hops.is_empty()
			&& undefined == 1
			&& summary.unknown == 0
			&& defined == 0;
		let state = if top_level {
			State::NoIncluders
		} else {
			match (defined > 0, undefined > 0) {
				(true, false) => State::AllDefined,
				(true, true) => State::Partial,
				(false, true) => State::NoneDefined,
				(false, false) => State::Indeterminate,
			}
		};
		Coverage {
			state,
			complete: summary.unknown == 0,
			truncated: summary.truncated,
			defined,
			defined_possible: summary.defined[0].saturating_add(summary.defined[1]),
			undefined,
			undefined_confirmed: summary.undefined[2],
			unknown: summary.unknown,
			defined_routes: summary.defined_routes,
			undefined_routes: summary.undefined_routes,
			unknown_routes: summary.unknown_routes,
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{
		fs,
		path::PathBuf,
		sync::atomic::{AtomicUsize, Ordering},
	};

	use super::*;

	static COUNTER: AtomicUsize = AtomicUsize::new(0);

	/// A temporary repository: a mapping file (`ROOT` is the root, and `Finder::get_path` has a mobile alternate), the files,
	/// and an index that has read all of them. The directory is removed when it goes out of scope.
	struct Repo {
		root: PathBuf,
		index: Index,
	}

	impl Repo {
		fn new(files: &[(&str, &str)]) -> Self {
			let base = fs::canonicalize(std::env::temp_dir()).unwrap();
			let root = base.join(format!(
				"include-index-coverage-{}-{}",
				std::process::id(),
				COUNTER.fetch_add(1, Ordering::Relaxed)
			));
			fs::create_dir_all(&root).unwrap();
			fs::write(
				root.join(".intelephense-inject.json"),
				r#"{"constants": {"ROOT": "."}, "wrappers": [{"match": "Finder::get_path", "alternates": [["/tpl/", "/tpl_m/"]]}]}"#,
			)
			.unwrap();
			for (name, text) in files {
				let path = root.join(name);
				fs::create_dir_all(path.parent().unwrap()).unwrap();
				fs::write(path, text).unwrap();
			}
			let mut index = Index::new(root.to_str().unwrap());
			index.build();
			Self { root, index }
		}

		fn path(&self, name: &str) -> String {
			format!("{}/{name}", self.root.display())
		}

		/// The coverage of `$title` at a 1-based line.
		fn cover(&self, name: &str, line: usize) -> Coverage {
			self
				.index
				.coverage(&self.path(name), line - 1, "title", true)
		}

		/// `file:line` (1-based) of the last hop of each route, with the labels, for comparing.
		fn ends(&self, routes: &[Route]) -> Vec<String> {
			let mut out: Vec<String> = routes
				.iter()
				.map(|r| {
					let last = r.hops.last().unwrap();
					format!(
						"{}:{}{}",
						last
							.file
							.strip_prefix(&format!("{}/", self.root.display()))
							.unwrap(),
						last.line + 1,
						if r.label == Label::Exact {
							String::new()
						} else {
							format!(" [{}]", r.label.as_str())
						}
					)
				})
				.collect();
			out.sort();
			out
		}
	}

	impl Drop for Repo {
		fn drop(&mut self) {
			let _ = fs::remove_dir_all(&self.root);
		}
	}

	const COMMON: (&str, &str) = ("common.tpl", "<?php\necho $title;\n");

	fn page(title: bool) -> String {
		let set = if title { "$title = 'x';\n" } else { "" };
		format!("<?php\n{set}include ROOT . '/common.tpl';\n")
	}

	#[test]
	fn all_includers_define_it() {
		let (a, b) = (page(true), page(true));
		let repo = Repo::new(&[("a.php", &a), ("b.php", &b), COMMON]);
		let c = repo.cover("common.tpl", 2);
		assert_eq!(c.state, State::AllDefined);
		assert_eq!((c.defined, c.undefined, c.unknown, c.total()), (2, 0, 0, 2));
		assert!(c.complete && !c.truncated && !c.has_confirmed_gap());
	}

	#[test]
	fn some_includers_define_it() {
		let (a, b, c_) = (page(true), page(true), page(false));
		let repo = Repo::new(&[("a.php", &a), ("b.php", &b), ("c.php", &c_), COMMON]);
		let c = repo.cover("common.tpl", 2);
		assert_eq!(c.state, State::Partial);
		assert_eq!(
			(c.defined, c.undefined, c.undefined_confirmed, c.total()),
			(2, 1, 1, 3)
		);
		assert_eq!(repo.ends(&c.undefined_routes), ["c.php:2"]);
		assert!(c.has_confirmed_gap() && c.complete);
		// what `classify` says is unchanged: one path is enough for it
		assert!(matches!(
			repo.index.classify(&repo.path("common.tpl"), 1, "title"),
			crate::Flow::Inherited(..)
		));
	}

	#[test]
	fn no_includer_defines_it() {
		let (a, b) = (page(false), page(false));
		let repo = Repo::new(&[("a.php", &a), ("b.php", &b), COMMON]);
		let c = repo.cover("common.tpl", 2);
		assert_eq!(c.state, State::NoneDefined);
		assert_eq!((c.defined, c.undefined, c.undefined_confirmed), (0, 2, 2));
		assert_eq!(repo.ends(&c.undefined_routes), ["a.php:2", "b.php:2"]);
	}

	#[test]
	fn a_file_that_nothing_includes() {
		let repo = Repo::new(&[COMMON]);
		assert_eq!(repo.cover("common.tpl", 2).state, State::NoIncluders);
	}

	#[test]
	fn two_include_statements_of_one_file_are_two_contexts() {
		let text =
			"<?php\ninclude ROOT . '/common.tpl';\n$title = 'x';\ninclude ROOT . '/common.tpl';\n";
		let repo = Repo::new(&[("x.php", text), COMMON]);
		let c = repo.cover("common.tpl", 2);
		assert_eq!(c.state, State::Partial);
		assert_eq!((c.defined, c.undefined), (1, 1));
		assert_eq!(repo.ends(&c.undefined_routes), ["x.php:2"]);
		assert_eq!(c.defined_routes[0].hops[0].line, 3); // the second statement defines it (line 4, 0-based 3)
	}

	#[test]
	fn includes_from_functions() {
		let text = "<?php\nfunction f() {\n\t$title = 1;\n\tinclude ROOT . '/common.tpl';\n}\nfunction g() {\n\tinclude ROOT . '/common.tpl';\n}\n";
		let repo = Repo::new(&[("fn.php", text), COMMON]);
		let c = repo.cover("common.tpl", 2);
		// f() has it as a local, g() does not, and nothing flows from the file level into a function
		assert_eq!(c.state, State::Partial);
		assert_eq!(repo.ends(&c.defined_routes), ["fn.php:4"]);
		assert_eq!(repo.ends(&c.undefined_routes), ["fn.php:7"]);
		assert_ne!(c.undefined_routes[0].hops[0].scope, 0);
		// a variable of a function is not the business of the includers
		let inside = repo.index.coverage(&repo.path("fn.php"), 3, "title", true);
		assert_eq!(inside.state, State::NotApplicable);
	}

	#[test]
	fn definitions_are_inherited_through_several_levels() {
		let files = [
			(
				"a.php",
				"<?php\n$title = 'a';\ninclude ROOT . '/mid.tpl';\n",
			),
			("b.php", "<?php\ninclude ROOT . '/mid.tpl';\n"),
			("mid.tpl", "<?php\ninclude ROOT . '/common.tpl';\n"),
			COMMON,
		];
		let repo = Repo::new(&files);
		let c = repo.cover("common.tpl", 2);
		assert_eq!(c.state, State::Partial);
		assert_eq!((c.defined, c.undefined), (1, 1));
		let route = &c.undefined_routes[0];
		let files: Vec<String> = route
			.hops
			.iter()
			.map(|h| h.file.rsplit('/').next().unwrap().to_owned())
			.collect();
		assert_eq!(files, ["mid.tpl", "b.php"]);
		assert_eq!(repo.ends(&c.defined_routes), ["a.php:3"]);
		// when the middle file defines it itself, both of its includers are covered
		let mid = "<?php\n$title = 'mid';\ninclude ROOT . '/common.tpl';\n";
		let repo = Repo::new(&[
			("a.php", "<?php\ninclude ROOT . '/mid.tpl';\n"),
			("mid.tpl", mid),
			COMMON,
		]);
		assert_eq!(repo.cover("common.tpl", 2).state, State::AllDefined);
	}

	#[test]
	fn a_file_included_earlier_defines_it_in_every_context() {
		let files = [
			("defs.php", "<?php\n$title = 'd';\n"),
			(
				"common.tpl",
				"<?php\ninclude ROOT . '/defs.php';\necho $title;\n",
			),
			("a.php", &page(false)),
		];
		let repo = Repo::new(&files);
		// asked about a line after the include: defined in the file itself, whatever the includers do
		let c = repo
			.index
			.coverage(&repo.path("common.tpl"), 2, "title", false);
		assert_eq!(c.state, State::AllDefined);
		assert_eq!(c.defined_routes[0].hops.len(), 0);
	}

	#[test]
	fn weak_edges_are_not_confirmed_gaps() {
		let files = [
			("a.php", page(true)),
			("tpl/x.tpl", "<?php\necho $title;\n".to_owned()),
			// a wrapper with an alternate: the mobile template is reached through a candidate edge
			(
				"m.php",
				"<?php\ninclude Finder::get_path(ROOT . '/tpl/x.tpl');\n".to_owned(),
			),
			("tpl_m/x.tpl", "<?php\necho $title;\n".to_owned()),
			// an include with a variable: a fuzzy edge
			(
				"d.php",
				"<?php\n$page = 'common';\ninclude ROOT . \"/{$page}.tpl\";\n".to_owned(),
			),
			("common.tpl", "<?php\necho $title;\n".to_owned()),
		];
		let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
		let repo = Repo::new(&files);
		// common.tpl: one exact includer that defines it, and one fuzzy includer that does not
		let c = repo.cover("common.tpl", 2);
		assert_eq!(c.state, State::Partial);
		assert_eq!((c.defined, c.undefined, c.undefined_confirmed), (1, 1, 0));
		assert_eq!(repo.ends(&c.undefined_routes), ["d.php:3 [fuzzy]"]);
		assert!(
			!c.has_confirmed_gap(),
			"a route that may not exist is not a confirmed gap"
		);
		// the mobile template: its only includer reaches it through a candidate edge, and does not define it
		let m = repo.cover("tpl_m/x.tpl", 2);
		assert_eq!((m.undefined, m.undefined_confirmed), (1, 0));
		assert_eq!(repo.ends(&m.undefined_routes), ["m.php:2 [candidate]"]);
	}

	#[test]
	fn a_definition_through_a_weak_edge_counts_but_says_so() {
		let files = [
			("a.php", page(true)),
			(
				"d.php",
				"<?php\n$title = 1;\n$page = 'common';\ninclude ROOT . \"/{$page}.tpl\";\n".to_owned(),
			),
			("common.tpl", "<?php\necho $title;\n".to_owned()),
		];
		let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
		let repo = Repo::new(&files);
		let c = repo.cover("common.tpl", 2);
		assert_eq!(c.state, State::AllDefined);
		assert_eq!((c.defined, c.defined_possible), (2, 1));
	}

	#[test]
	fn an_unresolvable_include_is_not_an_undefined_route() {
		let files = [
			("a.php", page(true)),
			// an unmapped constant before the include: the file it pulls in may define the variable
			(
				"c.php",
				"<?php\ninclude UNMAPPED . '/setup.php';\ninclude ROOT . '/common.tpl';\n".to_owned(),
			),
			("common.tpl", "<?php\necho $title;\n".to_owned()),
		];
		let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
		let repo = Repo::new(&files);
		let c = repo.cover("common.tpl", 2);
		assert_eq!(c.state, State::AllDefined);
		assert_eq!((c.defined, c.undefined, c.unknown), (1, 0, 1));
		assert!(!c.complete);
		let Outcome::Unknown(Reason::UnresolvedInclude { file, line }) = &c.unknown_routes[0].outcome
		else {
			panic!("{:?}", c.unknown_routes);
		};
		assert!(file.ends_with("/c.php") && *line == 1, "{file}:{line}");
		// with only that includer nothing can be judged
		let files = [files[1], files[2]];
		let repo = Repo::new(&files);
		assert_eq!(repo.cover("common.tpl", 2).state, State::Indeterminate);
	}

	#[test]
	fn a_cycle_is_cut_and_reported() {
		let files = [
			(
				"a.php",
				"<?php\ninclude ROOT . '/b.php';\ninclude ROOT . '/common.tpl';\n",
			),
			("b.php", "<?php\ninclude ROOT . '/a.php';\n"),
			COMMON,
		];
		let repo = Repo::new(&files);
		let c = repo.cover("common.tpl", 2);
		assert_eq!(c.state, State::Indeterminate);
		assert!(!c.complete && c.unknown >= 1);
		assert!(
			c.unknown_routes
				.iter()
				.all(|r| r.outcome == Outcome::Unknown(Reason::Cycle))
		);
		// a cycle next to a definition: the definition still counts
		let files = [
			(
				"a.php",
				"<?php\n$title = 1;\ninclude ROOT . '/b.php';\ninclude ROOT . '/common.tpl';\n",
			),
			("b.php", "<?php\ninclude ROOT . '/a.php';\n"),
			COMMON,
		];
		let repo = Repo::new(&files);
		assert_eq!(repo.cover("common.tpl", 2).state, State::AllDefined);
	}

	#[test]
	fn the_limits_make_the_answer_incomplete() {
		// common.tpl <- mid1 <- mid2 <- top.php (nobody defines it)
		let files = [
			("top.php", "<?php\ninclude ROOT . '/mid2.tpl';\n"),
			("mid2.tpl", "<?php\ninclude ROOT . '/mid1.tpl';\n"),
			("mid1.tpl", "<?php\ninclude ROOT . '/common.tpl';\n"),
			COMMON,
		];
		let repo = Repo::new(&files);
		let path = repo.path("common.tpl");
		let full = repo.index.coverage(&path, 1, "title", true);
		assert_eq!(
			(full.state, full.undefined, full.complete),
			(State::NoneDefined, 1, true)
		);
		let shallow = repo.index.coverage_with(
			&path,
			1,
			"title",
			true,
			Limits {
				depth: 2,
				..Limits::default()
			},
		);
		assert_eq!(shallow.state, State::Indeterminate);
		assert!(shallow.truncated && !shallow.complete);
		let poor = repo.index.coverage_with(
			&path,
			1,
			"title",
			true,
			Limits {
				nodes: 2,
				..Limits::default()
			},
		);
		assert!(poor.truncated && !poor.complete && poor.undefined == 0);
		assert_eq!(
			poor.unknown_routes[0].outcome,
			Outcome::Unknown(Reason::Budget)
		);
		// a shared part with more includers than the limit
		let few = repo.index.coverage_with(
			&path,
			1,
			"title",
			true,
			Limits {
				includers: 0,
				..Limits::default()
			},
		);
		assert_eq!(few.state, State::Indeterminate);
		assert_eq!(
			few.unknown_routes[0].outcome,
			Outcome::Unknown(Reason::TooManyIncluders(1))
		);
	}

	#[test]
	fn the_counts_are_exact_when_the_list_is_cut() {
		let pages: Vec<(String, String)> = (0..40)
			.map(|i| (format!("p{i}.php"), page(i % 4 != 0)))
			.collect();
		let mut files: Vec<(&str, &str)> = pages
			.iter()
			.map(|(n, t)| (n.as_str(), t.as_str()))
			.collect();
		files.push(COMMON);
		let repo = Repo::new(&files);
		let c = repo.cover("common.tpl", 2);
		assert_eq!((c.defined, c.undefined, c.total()), (30, 10, 40));
		assert_eq!(
			(c.defined_routes.len(), c.undefined_routes.len()),
			(MAX_ROUTES, 10)
		);
	}

	#[test]
	fn routes_through_a_shared_part_are_counted_per_route() {
		// top <- {l, r} <- bottom <- common: two routes meet in the shared part
		let files = [
			(
				"top.php",
				"<?php\ninclude ROOT . '/l.tpl';\ninclude ROOT . '/r.tpl';\n",
			),
			("l.tpl", "<?php\ninclude ROOT . '/bottom.tpl';\n"),
			("r.tpl", "<?php\ninclude ROOT . '/bottom.tpl';\n"),
			("bottom.tpl", "<?php\ninclude ROOT . '/common.tpl';\n"),
			COMMON,
		];
		let repo = Repo::new(&files);
		let c = repo.cover("common.tpl", 2);
		assert_eq!(
			(c.state, c.undefined, c.complete),
			(State::NoneDefined, 2, true)
		);
	}

	#[test]
	fn the_remembered_answers_follow_the_files() {
		let (a, c_) = (page(true), page(false));
		let mut repo = Repo::new(&[("a.php", &a), ("c.php", &c_), COMMON]);
		assert_eq!(repo.cover("common.tpl", 2).state, State::Partial);
		// c.php now sets it: the includers, and what they define, are read again
		fs::write(repo.path("c.php"), page(true)).unwrap();
		repo.index.update(&repo.path("c.php"));
		assert_eq!(repo.cover("common.tpl", 2).state, State::AllDefined);
		// a new includer that does not set it
		fs::write(repo.path("d.php"), page(false)).unwrap();
		repo.index.update(&repo.path("d.php"));
		let c = repo.cover("common.tpl", 2);
		assert_eq!((c.state, c.defined, c.undefined), (State::Partial, 2, 1));
		// a file that an includer pulls in earlier starts to define it
		fs::write(repo.path("pre.php"), "<?php\n$title = 1;\n").unwrap();
		fs::write(
			repo.path("d.php"),
			"<?php\ninclude ROOT . '/pre.php';\ninclude ROOT . '/common.tpl';\n",
		)
		.unwrap();
		repo.index.update(&repo.path("pre.php"));
		repo.index.update(&repo.path("d.php"));
		assert_eq!(repo.cover("common.tpl", 2).state, State::AllDefined);
	}
}
