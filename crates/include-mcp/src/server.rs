//! The tools. A tool call waits a little for the index of the file's repository (`ready_wait`); if the index is still being
//! built the answer is provisional, and ends with a note that says so.

use std::{
	fmt::Write as _,
	future::Future,
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use include_client::{Client, Error, Reply};
use include_resolver::relpath;
use rmcp::{
	ErrorData as McpError, ServerHandler,
	handler::server::{router::tool::ToolRouter, wrapper::Parameters},
	model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone)]
pub struct IncludeServer {
	client: Arc<Client>,
	ready_wait: Duration,
	tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FileArgs {
	/// PHP / template file, absolute or relative to the working directory
	file: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FindArgs {
	/// any file of the repository (its directory is searched), absolute or relative to the working directory
	file: String,
	/// a host (`taboola.com`), a global of an inline script (`_taboola`), a path or any text; matched without case
	query: String,
	/// `product` (default), `sample`, `vendor` or `any`
	scope: Option<String>,
	/// `in-house`, `library`, `third-party` or `unknown`
	class: Option<String>,
	/// how many matches are listed (default 100); the count is of all of them
	limit: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PagesArgs {
	/// the template or PHP file whose pages are wanted, absolute or relative to the working directory
	file: String,
	/// only the pages whose path has this text in it (without case)
	contains: Option<String>,
	/// only the pages whose path starts with this text
	prefix: Option<String>,
	/// the `next cursor` of the last answer (the path of its last page): lists the pages after it
	cursor: Option<String>,
	/// how many pages are listed (default 200)
	limit: Option<i64>,
	/// list the pages that are reached only through includes with variables (default: those reached through exact and candidate edges)
	fuzzy: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LineArgs {
	/// PHP / template file, absolute or relative to the working directory
	file: String,
	/// 1-based line number
	line: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OriginArgs {
	/// PHP / template file, absolute or relative to the working directory
	file: String,
	/// 1-based line number
	line: i64,
	/// variable name, with or without $
	name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TreeArgs {
	/// PHP / template file, absolute or relative to the working directory
	file: String,
	/// default 2, at most 5
	depth: Option<i64>,
}

/// A failure that is told to the caller as the text of the answer (`isError`).
struct ToolError(String);

impl From<Error> for ToolError {
	fn from(e: Error) -> Self {
		match e {
			Error::Daemon { code, .. } if code == "no_mapping_file" => Self(
				"No .intelephense-inject.json was found at or above this file, so there is no include index for it (create one with `php-include-lsp init`)."
					.to_owned(),
			),
			other => Self(other.to_string()),
		}
	}
}

/// The absolute path of `file` (`~` expanded, relative to the working directory), with symlinks resolved when it exists.
fn real_path(file: &str) -> String {
	let home = std::env::var("HOME").unwrap_or_default();
	let expanded = match file.strip_prefix("~/") {
		Some(rest) => format!("{home}/{rest}"),
		None if file == "~" => home,
		None => file.to_owned(),
	};
	let path = Path::new(&expanded);
	let absolute: PathBuf = if path.is_absolute() {
		path.to_path_buf()
	} else {
		std::env::current_dir().unwrap_or_default().join(path)
	};
	std::fs::canonicalize(&absolute)
		.unwrap_or(absolute)
		.to_string_lossy()
		.into_owned()
}

fn rel(root: &str, path: &str) -> String {
	relpath(path, root)
}

fn line_index(line: i64) -> Result<usize, ToolError> {
	if line < 1 {
		return Err(ToolError("`line` must be a 1-based integer".to_owned()));
	}
	usize::try_from(line - 1).map_err(|_| ToolError("`line` is too large".to_owned()))
}

fn provisional_note(reply: &Reply) -> String {
	let (done, total) = reply.progress();
	format!(
		"\n\n[provisional: the include index is still being built ({done} of {total} files read), so includers and include flows may be missing from this answer; ask again shortly]"
	)
}

impl IncludeServer {
	pub fn new(client: Arc<Client>, ready_wait: Duration) -> Self {
		Self {
			client,
			ready_wait,
			tool_router: Self::include_tool_router(),
		}
	}

	/// A request to the daemon, after waiting a little for the index of the file's repository.
	async fn ask(&self, method: &str, params: Value) -> Result<Reply, ToolError> {
		let wait = json!({"path": params["path"], "timeout": self.ready_wait.as_secs_f64()});
		self
			.client
			.call("wait", wait, self.ready_wait + Duration::from_secs(10))
			.await?;
		Ok(
			self
				.client
				.call(method, params, Duration::from_secs(120))
				.await?,
		)
	}

	/// Turn what a tool computed into the answer: the text, with the note when the index was still being built.
	async fn answer(
		&self,
		work: impl Future<Output = Result<(String, Reply), ToolError>>,
	) -> Result<CallToolResult, McpError> {
		Ok(match work.await {
			Ok((mut text, reply)) => {
				if reply.provisional() {
					text.push_str(&provisional_note(&reply));
				}
				CallToolResult::success(vec![ContentBlock::text(text)])
			}
			Err(ToolError(text)) => CallToolResult::error(vec![ContentBlock::text(text)]),
		})
	}
}

fn render(root: &str, node: &Value, indent: usize, out: &mut Vec<String>) {
	let pad = "  ".repeat(indent);
	for child in node["children"].as_array().into_iter().flatten() {
		out.push(format!(
			"{pad}{}:{} [{}]",
			rel(root, child["file"].as_str().unwrap_or("")),
			child["line"].as_u64().map_or(0, |l| l + 1),
			child["label"].as_str().unwrap_or("")
		));
		render(root, child, indent + 1, out);
	}
	let more = node["more"].as_u64().unwrap_or(0);
	if more > 0 {
		out.push(format!("{pad}... {more} more"));
	}
}

/// `file:line` where a route of `variable_coverage` ends, with the statements it came through (1-based lines).
fn route_line(root: &str, route: &Value) -> String {
	let hops = route["hops"].as_array().cloned().unwrap_or_default();
	let at = |h: &Value| {
		format!(
			"{}:{}",
			rel(root, h["file"].as_str().unwrap_or("")),
			h["line"].as_u64().unwrap_or(0) + 1
		)
	};
	let Some(last) = hops.last() else {
		return "the file itself".to_owned();
	};
	let mut text = at(last);
	if last["scope"].as_u64().unwrap_or(0) != 0 {
		text.push_str(" (inside a function)");
	}
	if hops.len() > 1 {
		let via: Vec<String> = hops[..hops.len() - 1].iter().map(at).collect();
		let _ = write!(text, " via {}", via.join(", "));
	}
	let label = route["label"].as_str().unwrap_or("exact");
	if label != "exact" {
		let _ = write!(text, " [{label} edge]");
	}
	text
}

/// The text of a `variable_coverage` answer.
fn coverage_text(root: &str, where_: &str, name: &str, result: &Value) -> String {
	let n = |key: &str| result["contexts"][key].as_u64().unwrap_or(0);
	let list = |kind: &str, shown: usize, total: u64| -> String {
		let routes = result[kind].as_array().cloned().unwrap_or_default();
		let mut lines: Vec<String> = routes
			.iter()
			.map(|r| {
				let extra = r["detail"]["reason"]
					.as_str()
					.map_or_else(String::new, |reason| {
						format!(" ({})", reason.replace('_', " "))
					});
				format!("  {}{extra}", route_line(root, r))
			})
			.collect();
		let hidden = total.saturating_sub(u64::try_from(shown.min(lines.len())).unwrap_or(0));
		if hidden > 0 {
			lines.push(format!("  ... and {hidden} more"));
		}
		lines.join("\n")
	};
	let total = n("total");
	let state = result["state"].as_str().unwrap_or("");
	let mut out = vec![match state {
		"not_applicable" => format!(
			"${name} at {where_} is inside a function: the including files cannot define a variable of a function, so there are no include contexts to compare."
		),
		"no_includers" => format!(
			"${name} at {where_}: nothing includes this file, so there is only one context, and it does not define the variable."
		),
		"all_defined" => format!(
			"${name} at {where_} is defined in all {} analysed include context(s), as far as line order tells.",
			n("defined")
		),
		"partial" => format!(
			"${name} at {where_} is defined in {} of {total} include contexts; the others leave it undefined (as far as line order tells).",
			n("defined")
		),
		"none_defined" => format!(
			"${name} at {where_} is not defined in any of the {} analysed include context(s).",
			n("undefined")
		),
		_ => format!(
			"${name} at {where_}: no include context could be analysed, so it is not known whether the variable is defined."
		),
	}];
	if n("undefined") > 0 {
		let confirmed = n("undefined_confirmed");
		out.push(format!(
			"Left undefined when included from ({confirmed} through exact edges only, {} through a candidate or fuzzy edge that may not exist):\n{}",
			n("undefined") - confirmed,
			list("undefined", 16, n("undefined"))
		));
	}
	if n("defined") > 0 {
		let possible = n("defined_possible");
		let note = if possible > 0 {
			format!(" ({possible} of them only through a candidate or fuzzy edge)")
		} else {
			String::new()
		};
		out.push(format!(
			"Defined when included from{note}:\n{}",
			list("defined", 16, n("defined"))
		));
	}
	if n("unknown") > 0 {
		out.push(format!(
			"{} context(s) could not be analysed, and are not counted as undefined:\n{}",
			n("unknown"),
			list("unknown", 16, n("unknown"))
		));
	}
	if result["truncated"].as_bool().unwrap_or(false) {
		out.push(
			"The search hit its limit (depth or number of files), so the answer is incomplete."
				.to_owned(),
		);
	}
	out.push("Contexts are counted per include statement and route, by line order (no control flow; conditional includes count); it does not guarantee that the variable is set at run time.".to_owned());
	out.join("\n")
}

/// How many tags and loaders the text of an answer lists, and how many pages.
const LISTED: usize = 60;
const LISTED_FOUND: usize = 200;
const PAGES_SHOWN: usize = 8;

fn page_list(reach: &Value) -> String {
	let pages = reach["pages"].as_u64().unwrap_or(0);
	let fuzzy = reach["fuzzy_pages"].as_u64().unwrap_or(0);
	let entries: Vec<&str> = reach["entries"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.take(PAGES_SHOWN)
		.collect();
	let mut text = format!("{pages} page(s)");
	if fuzzy > 0 {
		let _ = write!(
			text,
			" (+{fuzzy} more only through includes with variables)"
		);
	}
	if !entries.is_empty() {
		let _ = write!(text, ": {}", entries.join(", "));
		if usize::try_from(pages).unwrap_or(0) > entries.len() {
			text.push_str(", ...");
		}
	}
	text
}

/// What a tag loads (the URL and the file it resolves to), or the size and the PHP expressions of an inline script.
fn tag_what(tag: &Value) -> String {
	if let Some(src) = tag["src"].as_object() {
		let shown = src
			.get("resolved")
			.and_then(Value::as_str)
			.or_else(|| src.get("raw").and_then(Value::as_str))
			.unwrap_or("");
		let local = src
			.get("local_path")
			.and_then(Value::as_str)
			.map_or_else(String::new, |p| format!(" -> {p}"));
		return format!(
			"{shown}{local} ({})",
			src.get("confidence").and_then(Value::as_str).unwrap_or("")
		);
	}
	if let Some(inline) = tag["inline"].as_object() {
		let exprs: Vec<&str> = inline
			.get("php_exprs")
			.and_then(Value::as_array)
			.into_iter()
			.flatten()
			.filter_map(Value::as_str)
			.take(3)
			.collect();
		let php = if exprs.is_empty() {
			String::new()
		} else {
			format!(", PHP: {}", exprs.join("; "))
		};
		return format!(
			"inline, {} bytes{php}",
			inline.get("bytes").and_then(Value::as_u64).unwrap_or(0)
		);
	}
	String::new()
}

/// The text of a `js_tags` answer: one line for each tag of the file.
fn tags_text(file: &str, result: &Value) -> String {
	let tags = result["tags"].as_array().cloned().unwrap_or_default();
	if tags.is_empty() {
		return format!("No script or link tags are written in {file}.");
	}
	let mut out = vec![format!(
		"{} tag(s) in {file}; the file belongs to {}.",
		tags.len(),
		page_list(&tags[0]["reach"])
	)];
	for tag in tags.iter().take(LISTED) {
		let scope = if tag["site_scope"] == "sample" {
			" sample"
		} else {
			""
		};
		let what = tag_what(tag);
		let note = tag["route_note"]
			.as_str()
			.map_or_else(String::new, |n| format!("  [{n}]"));
		// a call of a helper function: the tags of the function
		let helped = tag["helper_tags"]
			.as_array()
			.filter(|tags| !tags.is_empty())
			.map_or_else(String::new, |tags| {
				let shown: Vec<&str> = tags
					.iter()
					.filter_map(|t| t["resolved"].as_str().or_else(|| t["local_path"].as_str()))
					.take(4)
					.collect();
				let more = if tags.len() > shown.len() {
					", ..."
				} else {
					""
				};
				format!(
					"  => the function writes {} tag(s): {}{more}",
					tags.len(),
					shown.join(", ")
				)
			});
		let why = tag["target_reason"]["code"]
			.as_str()
			.map_or_else(String::new, |code| {
				tag["target_reason"]["detail"]
					.as_str()
					.filter(|d| !d.is_empty())
					.map_or_else(
						|| format!("  <{code}>"),
						|detail| format!("  <{code}: {detail}>"),
					)
			});
		out.push(format!(
			"  L{:<5} {:<19} {}{scope} / {:<10} {what}{note}{why}{helped}",
			tag["site"]["line"].as_u64().unwrap_or(0),
			tag["route"].as_str().unwrap_or(""),
			tag["class"].as_str().unwrap_or(""),
			tag["target_status"].as_str().unwrap_or(""),
		));
	}
	if tags.len() > LISTED {
		out.push(format!("  ... {} more", tags.len() - LISTED));
	}
	out.join("\n")
}

/// The text of a `pages_of` answer.
fn pages_text(result: &Value) -> String {
	let file = result["file"].as_str().unwrap_or("");
	let fuzzy = result["fuzzy"].as_bool().unwrap_or(false);
	let (kind, count, other) = if fuzzy {
		(
			"through includes with variables only",
			result["fuzzy_pages"].as_u64().unwrap_or(0),
			result["pages"].as_u64().unwrap_or(0),
		)
	} else {
		(
			"through exact and candidate includes",
			result["pages"].as_u64().unwrap_or(0),
			result["fuzzy_pages"].as_u64().unwrap_or(0),
		)
	};
	let entries: Vec<&str> = result["entries"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.collect();
	let mut out = vec![format!(
		"{file}: {count} page(s) {kind}; {} match the filter, {} listed ({other} more of the other kind):",
		result["matching"].as_u64().unwrap_or(0),
		entries.len()
	)];
	out.extend(entries.iter().map(|e| format!("  {e}")));
	if let Some(next) = result["next_cursor"].as_str() {
		out.push(format!(
			"  ... {} more: ask again with cursor \"{next}\"",
			result["remaining"].as_u64().unwrap_or(0)
		));
	}
	out.join("\n")
}

/// The text of a `find_js_tags` answer.
fn found_text(result: &Value) -> String {
	let query = result["query"].as_str().unwrap_or("");
	let count = result["count"].as_u64().unwrap_or(0);
	if count == 0 {
		return format!(
			"No tag matches \"{query}\" (scope {}{}).",
			result["scope"].as_str().unwrap_or("product"),
			result["class"]
				.as_str()
				.map_or_else(String::new, |c| format!(", class {c}"))
		);
	}
	let mut out = vec![format!(
		"{count} tag(s) match \"{query}\" in {} file(s) (scope {}{}):",
		result["files"].as_u64().unwrap_or(0),
		result["scope"].as_str().unwrap_or("product"),
		result["class"]
			.as_str()
			.map_or_else(String::new, |c| format!(", class {c}"))
	)];
	for m in result["matches"]
		.as_array()
		.into_iter()
		.flatten()
		.take(LISTED_FOUND)
	{
		let matched: Vec<String> = m["matched"]
			.as_array()
			.into_iter()
			.flatten()
			.map(|f| {
				format!(
					"{}={}",
					f["field"].as_str().unwrap_or(""),
					f["value"].as_str().unwrap_or("")
				)
			})
			.collect();
		let size = m["inline_bytes"]
			.as_u64()
			.map_or_else(String::new, |b| format!(" inline {b}B"));
		let scope = if m["site_scope"] == "product" {
			String::new()
		} else {
			format!(" [{}]", m["site_scope"].as_str().unwrap_or(""))
		};
		out.push(format!(
			"  {}:{}  {} ({} / {}){scope}{size}  {}",
			m["file"].as_str().unwrap_or(""),
			m["line"].as_u64().unwrap_or(0),
			m["route"].as_str().unwrap_or(""),
			m["class"].as_str().unwrap_or(""),
			m["target_status"].as_str().unwrap_or(""),
			matched.join(", ")
		));
		let pages = m["reach"]["pages"].as_u64().unwrap_or(0);
		let fuzzy = m["reach"]["fuzzy_pages"].as_u64().unwrap_or(0);
		if pages > 0 {
			// few matches: every page that is listed; many: the first ones
			let shown = if count <= 10 { usize::MAX } else { 3 };
			let entries: Vec<&str> = m["reach"]["entries"]
				.as_array()
				.into_iter()
				.flatten()
				.filter_map(Value::as_str)
				.take(shown)
				.collect();
			let more = if (entries.len() as u64) < pages {
				", ..."
			} else {
				""
			};
			out.push(format!(
				"      on {pages} page(s): {}{more}",
				entries.join(", ")
			));
		} else if fuzzy > 0 {
			out.push(format!(
				"      no page includes it exactly; {fuzzy} page(s) through includes with variables"
			));
		} else {
			out.push("      nothing includes it: it is its own page".to_owned());
		}
	}
	if result["truncated"].as_bool().unwrap_or(false) {
		out.push("  ... more (raise `limit`); the files with the most matches:".to_owned());
		for f in result["by_file"].as_array().into_iter().flatten().take(10) {
			out.push(format!(
				"    {} ({})",
				f["file"].as_str().unwrap_or(""),
				f["count"].as_u64().unwrap_or(0)
			));
		}
	}
	out.join("\n")
}

/// The text of a `who_loads_js` answer.
fn loaders_text(result: &Value) -> String {
	let script = result["script"].as_str().unwrap_or("");
	let loaders = result["loaders"].as_array().cloned().unwrap_or_default();
	let pages = &result["pages"];
	let exists = if result["exists"].as_bool().unwrap_or(false) {
		String::new()
	} else {
		result["note"].as_str().map_or_else(
			|| " (this file does not exist in the repository)".to_owned(),
			|note| format!(" ({note})"),
		)
	};
	if loaders.is_empty() {
		return format!(
			"Nothing loads {script}{exists}: no script tag points to it and no PHP include puts it into a page."
		);
	}
	let entries: Vec<&str> = pages["entries"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.take(PAGES_SHOWN)
		.collect();
	let mut out = vec![format!(
		"{script}{exists} is loaded from {} place(s), on {} page(s){}:",
		loaders.len(),
		pages["count"].as_u64().unwrap_or(0),
		if entries.is_empty() {
			String::new()
		} else {
			format!(": {}", entries.join(", "))
		}
	)];
	for loader in loaders.iter().take(LISTED) {
		let class = loader["class"]
			.as_str()
			.or_else(|| loader["label"].as_str())
			.unwrap_or("");
		let scope = if loader["site_scope"] == "sample" {
			" sample"
		} else {
			""
		};
		out.push(format!(
			"  {}:{}  {} ({class}{scope})",
			loader["file"].as_str().unwrap_or(""),
			loader["line"].as_u64().unwrap_or(0),
			loader["route"].as_str().unwrap_or(""),
		));
	}
	if loaders.len() > LISTED {
		out.push(format!("  ... {} more", loaders.len() - LISTED));
	}
	if usize::try_from(pages["count"].as_u64().unwrap_or(0)).unwrap_or(0) > entries.len() {
		out.push(format!("(only the first {PAGES_SHOWN} pages are listed)"));
	}
	out.join("\n")
}

/// The text of a `page_scripts` answer.
fn page_text(result: &Value) -> String {
	let list = |key: &str| -> Vec<String> {
		result[key]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|v| v.as_str().map(|s| format!("  {s}")))
			.collect()
	};
	let (scripts, templates) = (list("scripts"), list("templates"));
	let mut out = vec![format!(
		"Page {}: {} file(s) are included, {} script(s) are loaded, {} file(s) have inline scripts or event attributes.",
		result["entry"].as_str().unwrap_or(""),
		result["files"].as_u64().unwrap_or(0),
		scripts.len(),
		templates.len()
	)];
	out.push("Scripts:".to_owned());
	out.extend(if scripts.is_empty() {
		vec!["  (none)".to_owned()]
	} else {
		scripts
	});
	out.push("Files with inline scripts or event attributes:".to_owned());
	out.extend(if templates.is_empty() {
		vec!["  (none)".to_owned()]
	} else {
		templates
	});
	let skipped = result["fuzzy_skipped"].as_u64().unwrap_or(0);
	if skipped > 0 {
		out.push(format!(
			"{skipped} include(s) with a variable were not followed, so the page may have more files."
		));
	}
	out.push("Every include is followed, also those in the branches of an `if`: the page may get more scripts than it runs.".to_owned());
	out.join("\n")
}

#[rmcp::tool_router(router = include_tool_router, vis = "pub(crate)")]
impl IncludeServer {
	#[rmcp::tool(
		description = "Files that include the given file (reverse include index). Each includer has a label: exact (static include), candidate (a same-named file reached through a wrapper alternate) or fuzzy (an include with variables whose pattern matches)."
	)]
	async fn who_includes(
		&self,
		Parameters(args): Parameters<FileArgs>,
	) -> Result<CallToolResult, McpError> {
		self
			.answer(async {
				let path = real_path(&args.file);
				let reply = self.ask("includers", json!({"path": path})).await?;
				let root = reply.root().unwrap_or("").to_owned();
				let refs = reply.result["includers"]
					.as_array()
					.cloned()
					.unwrap_or_default();
				if refs.is_empty() {
					return Ok((format!("No file includes {}.", rel(&root, &path)), reply));
				}
				let lines: Vec<String> = refs
					.iter()
					.map(|x| {
						let inside = if x["scope"].as_u64().unwrap_or(0) == 0 {
							""
						} else {
							"  (inside a function)"
						};
						format!(
							"{:<9} {}:{}{inside}",
							x["label"].as_str().unwrap_or(""),
							rel(&root, x["src"].as_str().unwrap_or("")),
							x["line"].as_u64().unwrap_or(0) + 1
						)
					})
					.collect();
				let sure = refs
					.iter()
					.filter(|x| x["label"].as_str() != Some("fuzzy"))
					.count();
				let text = format!(
					"{} include statement(s) reach {} ({sure} exact/candidate, {} fuzzy):\n{}",
					refs.len(),
					rel(&root, &path),
					refs.len() - sure,
					lines.join("\n")
				);
				Ok((text, reply))
			})
			.await
	}

	#[rmcp::tool(
		description = "The files that the include/require statement(s) on a line point to (constants resolved through the repository mapping file)."
	)]
	async fn resolve_include(
		&self,
		Parameters(args): Parameters<LineArgs>,
	) -> Result<CallToolResult, McpError> {
		self.answer(async {
			let (path, line) = (real_path(&args.file), line_index(args.line)?);
			let reply = self.ask("resolve_include", json!({"path": path, "line": line})).await?;
			let root = reply.root().unwrap_or("").to_owned();
			let includes = reply.result["includes"].as_array().cloned().unwrap_or_default();
			if includes.is_empty() {
				return Ok((format!("No include statement on {}:{}.", rel(&root, &path), line + 1), reply));
			}
			let out: Vec<String> = includes
				.iter()
				.map(|i| {
					let head = format!("include at column {}", i["col"].as_u64().unwrap_or(0) + 1);
					let targets = i["targets"].as_array().cloned().unwrap_or_default();
					if !i["known"].as_bool().unwrap_or(false) {
						format!("{head}: target unknown (an unmapped constant, only variables, or a file that does not exist)")
					} else if i["vague"].as_bool().unwrap_or(false) {
						format!("{head}: pattern too vague (matches more than 30 files)")
					} else if targets.is_empty() {
						format!("{head}: matches no existing file")
					} else {
						let lines: Vec<String> = targets.iter().map(|t| format!("  {:<9} {}", t["label"].as_str().unwrap_or(""), rel(&root, t["file"].as_str().unwrap_or("")))).collect();
						format!("{head}:\n{}", lines.join("\n"))
					}
				})
				.collect();
			Ok((out.join("\n"), reply))
		})
		.await
	}

	#[rmcp::tool(
		description = "Where a variable comes from at a line, through the include flow (earlier definitions in the file, files included earlier, and the including files up to their include line), and how reliable the path is (exact edges are statically resolved; that is a statement about the include edges, not a guarantee that the variable is set at run time)."
	)]
	async fn variable_origin(
		&self,
		Parameters(args): Parameters<OriginArgs>,
	) -> Result<CallToolResult, McpError> {
		self.answer(async {
			let (path, line) = (real_path(&args.file), line_index(args.line)?);
			let name = args.name.trim_start_matches('$').to_owned();
			if name.is_empty() {
				return Err(ToolError("`name` is required".to_owned()));
			}
			let reply = self.ask("variable_origin", json!({"path": path, "line": line, "name": name})).await?;
			let root = reply.root().unwrap_or("").to_owned();
			let (kind, info) = (reply.result["kind"].as_str().unwrap_or("").to_owned(), reply.result["info"].clone());
			let where_ = format!("${name} at {}:{}", rel(&root, &path), line + 1);
			let at = format!("{}:{}", rel(&root, info["file"].as_str().unwrap_or("")), info["line"].as_u64().unwrap_or(0) + 1);
			let text = match kind.as_str() {
				"own" => format!("{where_} is defined earlier in the same file (line {}).", info["line"].as_u64().unwrap_or(0) + 1),
				"inherited" => format!("{where_} is defined in {at}, reached through exact include edges only (statically resolved; not a guarantee that it is set at run time)."),
				"maybe" => format!("{where_} may be defined in {at}, but only through a candidate or fuzzy include edge (less reliable)."),
				"missing" => format!("{where_} is not defined in any of the {} includers.", info.as_u64().unwrap_or(0)),
				"undefined" => format!("{where_} is not defined in this function (functions do not inherit variables through includes)."),
				_ => format!("{where_}: the include flow cannot be followed (no includers, or an include with an unknown target), so the origin is unknown."),
			};
			Ok((text, reply))
		})
		.await
	}

	#[rmcp::tool(
		description = "Whether a variable is defined in each include context of a file: for every include statement that pulls the file in (and, when the includer does not define the variable before that statement, the statements that pull the includer in), is there a definition before it? Reports the state (all_defined, partial, none_defined, indeterminate, ...), how many contexts define it, and the includers (file:line) that leave it undefined. Unlike variable_origin, which stops at the first definition, this finds a template whose variable is set by some includers and not by others. Routes through candidate or fuzzy edges are marked and are not confirmed gaps; contexts that cannot be analysed (an include with an unknown target, a cycle, a limit) are never reported as undefined."
	)]
	async fn variable_coverage(
		&self,
		Parameters(args): Parameters<OriginArgs>,
	) -> Result<CallToolResult, McpError> {
		self
			.answer(async {
				let (path, line) = (real_path(&args.file), line_index(args.line)?);
				let name = args.name.trim_start_matches('$').to_owned();
				if name.is_empty() {
					return Err(ToolError("`name` is required".to_owned()));
				}
				let reply = self
					.ask(
						"variable_coverage",
						json!({"path": path, "line": line, "name": name}),
					)
					.await?;
				let root = reply.root().unwrap_or("").to_owned();
				let where_ = format!("{}:{}", rel(&root, &path), line + 1);
				let text = coverage_text(&root, &where_, &name, &reply.result);
				Ok((text, reply))
			})
			.await
	}

	#[rmcp::tool(
		description = "What a file includes and what includes it, as trees of the given depth (default 2)."
	)]
	async fn include_tree(
		&self,
		Parameters(args): Parameters<TreeArgs>,
	) -> Result<CallToolResult, McpError> {
		self
			.answer(async {
				let path = real_path(&args.file);
				let depth = args.depth.filter(|d| *d != 0).unwrap_or(2).clamp(1, 5);
				let reply = self
					.ask("include_tree", json!({"path": path, "depth": depth}))
					.await?;
				let root = reply.root().unwrap_or("").to_owned();
				let tree = &reply.result["tree"];
				let mut out = vec!["Includes:".to_owned()];
				render(&root, &tree["includes"], 1, &mut out);
				if out.len() == 1 {
					out.push("  (nothing)".to_owned());
				}
				out.push("Included by:".to_owned());
				let before = out.len();
				render(&root, &tree["included_by"], 1, &mut out);
				if out.len() == before {
					out.push("  (nothing)".to_owned());
				}
				Ok((out.join("\n"), reply.clone()))
			})
			.await
	}

	#[rmcp::tool(
		description = "The <script> and <link> tags written in a template or PHP file: where each is, how it gets into the page (route), where it loads from, who wrote it (in-house / library / third-party), whether the file exists (target_status), and the pages the file belongs to. Inline scripts are listed with their size and PHP expressions. Facts of the current tree only; no history."
	)]
	async fn js_tags(
		&self,
		Parameters(args): Parameters<FileArgs>,
	) -> Result<CallToolResult, McpError> {
		self
			.answer(async {
				let path = real_path(&args.file);
				let reply = self.ask("js_tags", json!({"path": path})).await?;
				let root = reply.root().unwrap_or("").to_owned();
				let text = tags_text(&rel(&root, &path), &reply.result);
				Ok((text, reply))
			})
			.await
	}

	#[rmcp::tool(
		description = "Who loads a JavaScript file: the script tags that point to it (also those that PHP pushes onto an array a template prints), the PHP includes that put it into an inline script, and the pages they belong to. The file must be in the repository."
	)]
	async fn who_loads_js(
		&self,
		Parameters(args): Parameters<FileArgs>,
	) -> Result<CallToolResult, McpError> {
		self
			.answer(async {
				let path = real_path(&args.file);
				let reply = self.ask("who_loads_js", json!({"path": path})).await?;
				let text = loaders_text(&reply.result);
				Ok((text, reply))
			})
			.await
	}

	#[rmcp::tool(
		description = "Where the tags of a host, a global or a path are: every <script> / <link> tag of the repository whose URL, host or search key, or whose inline script (the URLs in its strings, the globals it defines, the functions it calls at the top level: `window.twq`, `_taboola`, `yads_ad_ds`), has the text in it, with the file, the line, what matched, the class and whether the target exists. Filter by class (third-party) and scope (product by default). Facts of the current tree only; the history of a tag is a question for `git log -S` on its search keys."
	)]
	async fn find_js_tags(
		&self,
		Parameters(args): Parameters<FindArgs>,
	) -> Result<CallToolResult, McpError> {
		self
			.answer(async {
				let path = real_path(&args.file);
				let reply = self
					.ask(
						"find_js_tags",
						json!({"path": path, "query": args.query, "scope": args.scope, "class": args.class, "limit": args.limit}),
					)
					.await?;
				let text = found_text(&reply.result);
				Ok((text, reply))
			})
			.await
	}

	#[rmcp::tool(
		description = "Every page (entry point: a file that nothing includes) that a template or PHP file belongs to, sorted by path and without the limit of ten of `js_tags`: the pages a tag of that file shows on. Filter by `contains` or `prefix` of the path; a long list continues with `cursor` (the path of the last page of the answer before; the same list whatever changes between two questions). `fuzzy` lists the pages that are reached only through includes with variables."
	)]
	async fn pages_of(
		&self,
		Parameters(args): Parameters<PagesArgs>,
	) -> Result<CallToolResult, McpError> {
		self
			.answer(async {
				let path = real_path(&args.file);
				let reply = self
					.ask(
						"pages_of",
						json!({"path": path, "contains": args.contains, "prefix": args.prefix, "cursor": args.cursor, "limit": args.limit, "fuzzy": args.fuzzy}),
					)
					.await?;
				let text = pages_text(&reply.result);
				Ok((text, reply))
			})
			.await
	}

	#[rmcp::tool(
		description = "The scripts of one page: for an entry point (a file that nothing includes), the scripts loaded by everything it includes, and the files that have inline scripts or event attributes. The globals of a legacy page are one scope, so this is the set of files a JavaScript symbol of the page is resolved in."
	)]
	async fn page_scripts(
		&self,
		Parameters(args): Parameters<FileArgs>,
	) -> Result<CallToolResult, McpError> {
		self
			.answer(async {
				let path = real_path(&args.file);
				let reply = self.ask("page_scripts", json!({"path": path})).await?;
				let text = page_text(&reply.result);
				Ok((text, reply))
			})
			.await
	}
}

#[allow(
	clippy::unused_async_trait_impl,
	reason = "the async functions are generated by `rmcp::tool_handler`"
)]
#[rmcp::tool_handler(router = self.tool_router)]
impl ServerHandler for IncludeServer {
	fn get_info(&self) -> ServerConfig {
		ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
			.with_instructions("The reverse include index of PHP repositories: who includes a file, what an include points to, where a variable comes from through the include flow; and the script tags of the pages: what a file loads, who loads a script, the scripts of a page.")
			.with_server_info(Implementation::new("php-include-lsp", env!("CARGO_PKG_VERSION")))
	}
}
