//! The tools. A tool call waits a little for the index of the file's repository (`ready_wait`); if the index is still being
//! built the answer is provisional, and ends with a note that says so.

use std::{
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
}

#[allow(
	clippy::unused_async_trait_impl,
	reason = "the async functions are generated by `rmcp::tool_handler`"
)]
#[rmcp::tool_handler(router = self.tool_router)]
impl ServerHandler for IncludeServer {
	fn get_info(&self) -> ServerConfig {
		ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
			.with_instructions("The reverse include index of PHP repositories: who includes a file, what an include points to, where a variable comes from through the include flow.")
			.with_server_info(Implementation::new("php-include-lsp", env!("CARGO_PKG_VERSION")))
	}
}
