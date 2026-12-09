//! MCP のツール定義。読み取りだけ（書き換え系のツールは持たない）。

use std::{path::Path, sync::Arc};

use rmcp::{
	ErrorData as McpError, ServerHandler,
	handler::server::{router::tool::ToolRouter, wrapper::Parameters},
	model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use lsp_client::{LspClient, uri_to_path};

use crate::workspaces::{State, Workspaces};

const DEFAULT_LIMIT: usize = 300;

#[derive(Clone)]
pub struct PhpLspServer {
	workspaces: Arc<Workspaces>,
	tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PositionArgs {
	/// ファイルのパス（絶対パス、またはワークスペースからの相対パス）
	file: String,
	/// 行番号（1 始まり）
	line: u32,
	/// 桁番号（1 始まり）
	column: u32,
	/// 対象のワークスペース（ルートのパス、またはディレクトリ名）。省略すると、file のパスで決まる。file も無いときは、最初のワークスペース
	workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReferencesArgs {
	/// シンボル名（関数・クラス・メソッド名）。指定すると、位置の指定は要らない
	symbol: Option<String>,
	/// ファイルのパス（symbol を指定しないとき）
	file: Option<String>,
	/// 行番号（1 始まり。symbol を指定しないとき）
	line: Option<u32>,
	/// 桁番号（1 始まり。symbol を指定しないとき）
	column: Option<u32>,
	/// 返す件数の上限。省略時は 300
	limit: Option<usize>,
	/// 対象のワークスペース（ルートのパス、またはディレクトリ名）。省略すると、file のパスで決まる。file も無いときは、最初のワークスペース
	workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct QueryArgs {
	/// シンボル名（部分一致）
	query: String,
	/// 返す件数の上限。省略時は 300
	limit: Option<usize>,
	/// 対象のワークスペース（ルートのパス、またはディレクトリ名）。省略すると、file のパスで決まる。file も無いときは、最初のワークスペース
	workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FileArgs {
	/// ファイルのパス（絶対パス、またはワークスペースからの相対パス）
	file: String,
	/// 対象のワークスペース（ルートのパス、またはディレクトリ名）。省略すると、file のパスで決まる。file も無いときは、最初のワークスペース
	workspace: Option<String>,
}

fn internal_error(error: impl std::fmt::Display) -> McpError {
	McpError::internal_error(error.to_string(), None)
}

/// A 0-based position as the 1-based number of a request (the largest number when it does not fit).
fn one_based(n: usize) -> u32 {
	u32::try_from(n).map_or(u32::MAX, |n| n.saturating_add(1))
}

fn text_result(text: String) -> CallToolResult {
	CallToolResult::success(vec![ContentBlock::text(text)])
}

const fn kind_name(kind: i64) -> &'static str {
	match kind {
		2 => "namespace",
		5 => "class",
		6 => "method",
		7 => "property",
		8 => "field",
		9 => "constructor",
		10 => "enum",
		11 => "interface",
		12 => "function",
		13 => "variable",
		14 => "constant",
		_ => "symbol",
	}
}

fn relative(path: &str, root: &Path) -> String {
	Path::new(path)
		.strip_prefix(root)
		.map_or_else(|_| path.to_owned(), |p| p.display().to_string())
}

/// Location または `LocationLink` を `相対パス:行:桁` にする。
fn format_location(location: &Value, root: &Path) -> Option<String> {
	let (uri, range) = match location.get("uri") {
		Some(uri) => (uri.as_str()?, location.get("range")?),
		None => (
			location.get("targetUri")?.as_str()?,
			location
				.get("targetSelectionRange")
				.or_else(|| location.get("targetRange"))?,
		),
	};
	let line = range["start"]["line"].as_u64()? + 1;
	let column = range["start"]["character"].as_u64()? + 1;
	Some(format!(
		"{}:{line}:{column}",
		relative(&uri_to_path(uri), root)
	))
}

fn format_locations(value: &Value, root: &Path, limit: usize) -> String {
	let list: Vec<Value> = match value {
		Value::Array(items) => items.clone(),
		Value::Null => vec![],
		other => vec![other.clone()],
	};
	let total = list.len();
	let mut lines: Vec<String> = list
		.iter()
		.filter_map(|l| format_location(l, root))
		.take(limit)
		.collect();
	if total > limit {
		lines.push(format!("（{total} 件のうち、先頭の {limit} 件だけ表示）"));
	}
	if lines.is_empty() {
		return "見つからなかった".to_owned();
	}
	format!("{total} 件\n{}", lines.join("\n"))
}

fn hover_text(value: &Value) -> String {
	fn one(v: &Value) -> String {
		match v {
			Value::String(s) => s.clone(),
			Value::Object(o) => o
				.get("value")
				.and_then(Value::as_str)
				.unwrap_or("")
				.to_owned(),
			Value::Array(items) => items.iter().map(one).collect::<Vec<_>>().join("\n\n"),
			_ => String::new(),
		}
	}
	let text = one(&value["contents"]);
	if text.trim().is_empty() {
		"情報がなかった".to_owned()
	} else {
		text
	}
}

/// ファイルの `line0` 行目（0 始まり）で `name` が始まる桁（0 始まり、UTF-16 の単位）。
async fn name_column(path: &str, line0: usize, name: &str) -> Option<usize> {
	let text = tokio::fs::read_to_string(path).await.ok()?;
	let line = text.lines().nth(line0)?;
	let byte_index = line.find(name)?;
	Some(line[..byte_index].encode_utf16().count())
}

impl PhpLspServer {
	pub fn new(workspaces: Arc<Workspaces>) -> Self {
		Self {
			workspaces,
			tool_router: Self::php_lsp_tool_router(),
		}
	}

	/// The language server of the workspace a question is about (started if need be).
	async fn client_for(
		&self,
		workspace: Option<&str>,
		file: Option<&str>,
	) -> Result<Arc<LspClient>, McpError> {
		let index = self
			.workspaces
			.pick(workspace, file)
			.map_err(|message| McpError::invalid_params(message, None))?;
		self.workspaces.client(index).await.map_err(internal_error)
	}

	fn position_params(uri: &str, line: u32, column: u32) -> Value {
		json!({"textDocument": {"uri": uri}, "position": {"line": line.saturating_sub(1), "character": column.saturating_sub(1)}})
	}
}

#[rmcp::tool_router(router = php_lsp_tool_router, vis = "pub(crate)")]
impl PhpLspServer {
	#[rmcp::tool(
		description = "シンボル（関数・クラス・メソッド）の参照元を返す。symbol に名前を渡すか、file + line + column で位置を渡す（行・桁は 1 始まり）。ファイルの 1 行 1 桁を指すと、そのファイルを include しているファイルの一覧を返す"
	)]
	async fn references(
		&self,
		Parameters(args): Parameters<ReferencesArgs>,
	) -> Result<CallToolResult, McpError> {
		let client = self
			.client_for(args.workspace.as_deref(), args.file.as_deref())
			.await?;
		let limit = args.limit.unwrap_or(DEFAULT_LIMIT);
		client.wait_ready().await;
		let (uri, line, column) = if let Some(symbol) = args.symbol.as_deref() {
			let found = client
				.request("workspace/symbol", json!({"query": symbol}))
				.await
				.map_err(internal_error)?;
			let list = found.as_array().cloned().unwrap_or_default();
			let pick = list
				.iter()
				.find(|s| s["name"].as_str() == Some(symbol))
				.or_else(|| list.first());
			let Some(pick) = pick else {
				return Ok(text_result(format!("シンボルが見つからなかった: {symbol}")));
			};
			let uri = pick["location"]["uri"]
				.as_str()
				.unwrap_or_default()
				.to_owned();
			let start = &pick["location"]["range"]["start"];
			let path = uri_to_path(&uri);
			client
				.ensure_open(Path::new(&path))
				.await
				.map_err(internal_error)?;
			let line0 = usize::try_from(start["line"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
			let start_column =
				usize::try_from(start["character"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
			// シンボルの範囲の開始は `function` などの先頭を指すため、同じ行の中の名前の位置に直す
			let column0 = name_column(&path, line0, symbol)
				.await
				.unwrap_or(start_column);
			(uri, one_based(line0), one_based(column0))
		} else {
			let (Some(file), Some(line), Some(column)) = (args.file.as_deref(), args.line, args.column)
			else {
				return Err(McpError::invalid_params(
					"symbol、または file + line + column を指定する",
					None,
				));
			};
			(
				client
					.ensure_open(Path::new(file))
					.await
					.map_err(internal_error)?,
				line,
				column,
			)
		};
		let mut params = Self::position_params(&uri, line, column);
		params["context"] = json!({"includeDeclaration": true});
		let result = client
			.request("textDocument/references", params)
			.await
			.map_err(internal_error)?;
		Ok(text_result(format_locations(&result, client.root(), limit)))
	}

	#[rmcp::tool(
		description = "シンボルの定義の場所を返す。file + line + column で位置を渡す（行・桁は 1 始まり）"
	)]
	async fn definition(
		&self,
		Parameters(args): Parameters<PositionArgs>,
	) -> Result<CallToolResult, McpError> {
		let client = self
			.client_for(args.workspace.as_deref(), Some(args.file.as_str()))
			.await?;
		client.wait_ready().await;
		let uri = client
			.ensure_open(Path::new(&args.file))
			.await
			.map_err(internal_error)?;
		let result = client
			.request(
				"textDocument/definition",
				Self::position_params(&uri, args.line, args.column),
			)
			.await
			.map_err(internal_error)?;
		Ok(text_result(format_locations(
			&result,
			client.root(),
			DEFAULT_LIMIT,
		)))
	}

	#[rmcp::tool(
		description = "位置にあるシンボルの型・説明を返す。file + line + column で位置を渡す（行・桁は 1 始まり）"
	)]
	async fn hover(
		&self,
		Parameters(args): Parameters<PositionArgs>,
	) -> Result<CallToolResult, McpError> {
		let client = self
			.client_for(args.workspace.as_deref(), Some(args.file.as_str()))
			.await?;
		client.wait_ready().await;
		let uri = client
			.ensure_open(Path::new(&args.file))
			.await
			.map_err(internal_error)?;
		let result = client
			.request(
				"textDocument/hover",
				Self::position_params(&uri, args.line, args.column),
			)
			.await
			.map_err(internal_error)?;
		Ok(text_result(hover_text(&result)))
	}

	#[rmcp::tool(
		description = "ファイルの中のシンボル（関数・クラス・メソッド・定数など）を一覧にする"
	)]
	async fn document_symbols(
		&self,
		Parameters(args): Parameters<FileArgs>,
	) -> Result<CallToolResult, McpError> {
		let client = self
			.client_for(args.workspace.as_deref(), Some(args.file.as_str()))
			.await?;
		client.wait_ready().await;
		let uri = client
			.ensure_open(Path::new(&args.file))
			.await
			.map_err(internal_error)?;
		let result = client
			.request(
				"textDocument/documentSymbol",
				json!({"textDocument": {"uri": uri}}),
			)
			.await
			.map_err(internal_error)?;
		let lines: Vec<String> = result
			.as_array()
			.map(|items| {
				items
					.iter()
					.map(|s| {
						let range = if s.get("location").is_some() {
							&s["location"]["range"]
						} else {
							&s["range"]
						};
						format!(
							"{}:{} {} {}",
							range["start"]["line"].as_u64().unwrap_or(0) + 1,
							range["start"]["character"].as_u64().unwrap_or(0) + 1,
							kind_name(s["kind"].as_i64().unwrap_or(0)),
							s["name"].as_str().unwrap_or("")
						)
					})
					.collect()
			})
			.unwrap_or_default();
		Ok(text_result(if lines.is_empty() {
			"シンボルがなかった".to_owned()
		} else {
			lines.join("\n")
		}))
	}

	#[rmcp::tool(description = "ワークスペース全体から、名前（部分一致）でシンボルを探す")]
	async fn workspace_symbol(
		&self,
		Parameters(args): Parameters<QueryArgs>,
	) -> Result<CallToolResult, McpError> {
		let client = self.client_for(args.workspace.as_deref(), None).await?;
		client.wait_ready().await;
		let limit = args.limit.unwrap_or(DEFAULT_LIMIT);
		let result = client
			.request("workspace/symbol", json!({"query": args.query}))
			.await
			.map_err(internal_error)?;
		let list = result.as_array().cloned().unwrap_or_default();
		let total = list.len();
		let mut lines: Vec<String> = list
			.iter()
			.filter_map(|s| {
				let place = format_location(&s["location"], client.root())?;
				Some(format!(
					"{} {} {place}",
					kind_name(s["kind"].as_i64().unwrap_or(0)),
					s["name"].as_str().unwrap_or("")
				))
			})
			.take(limit)
			.collect();
		if total > limit {
			lines.push(format!("（{total} 件のうち、先頭の {limit} 件だけ表示）"));
		}
		Ok(text_result(if lines.is_empty() {
			"見つからなかった".to_owned()
		} else {
			format!("{total} 件\n{}", lines.join("\n"))
		}))
	}

	#[rmcp::tool(
		description = "このサーバーが扱うワークスペースの一覧と、それぞれの言語サーバーの状態（起動中・停止中）を返す。最初のものが既定"
	)]
	async fn workspaces(&self) -> Result<CallToolResult, McpError> {
		let lines: Vec<String> = self
			.workspaces
			.states()
			.into_iter()
			.enumerate()
			.map(|(index, (name, root, state))| {
				let state = match state {
					State::Stopped => "停止中".to_owned(),
					State::Starting => "起動中".to_owned(),
					State::Running { idle } => format!("動作中（{} 秒前に使った）", idle.as_secs()),
				};
				let default = if index == 0 { "（既定）" } else { "" };
				format!("{name}{default} {} {state}", root.display())
			})
			.collect();
		Ok(text_result(lines.join("\n")))
	}

	#[rmcp::tool(description = "ファイルの診断（警告・エラー）を返す")]
	async fn diagnostics(
		&self,
		Parameters(args): Parameters<FileArgs>,
	) -> Result<CallToolResult, McpError> {
		let client = self
			.client_for(args.workspace.as_deref(), Some(args.file.as_str()))
			.await?;
		let uri = client
			.ensure_open(Path::new(&args.file))
			.await
			.map_err(internal_error)?;
		let result = client.diagnostics(&uri).await;
		let lines: Vec<String> = result
			.as_array()
			.map(|items| {
				items
					.iter()
					.map(|d| {
						format!(
							"{}:{} [{} {}] {}",
							d["range"]["start"]["line"].as_u64().unwrap_or(0) + 1,
							d["range"]["start"]["character"].as_u64().unwrap_or(0) + 1,
							match d["severity"].as_i64() {
								Some(1) => "error",
								Some(2) => "warning",
								Some(3) => "info",
								_ => "hint",
							},
							d["code"]
								.as_str()
								.map(str::to_owned)
								.or_else(|| d["code"].as_i64().map(|c| c.to_string()))
								.unwrap_or_default(),
							d["message"].as_str().unwrap_or("")
						)
					})
					.collect()
			})
			.unwrap_or_default();
		Ok(text_result(if lines.is_empty() {
			"診断はなかった".to_owned()
		} else {
			lines.join("\n")
		}))
	}
}

#[allow(
	clippy::unused_async_trait_impl,
	reason = "the async functions are generated by `rmcp::tool_handler`"
)]
#[rmcp::tool_handler(router = self.tool_router)]
impl ServerHandler for PhpLspServer {
	fn get_info(&self) -> ServerConfig {
		let list: Vec<String> = self
			.workspaces
			.list()
			.into_iter()
			.enumerate()
			.map(|(index, (name, root))| {
				let default = if index == 0 { "・既定" } else { "" };
				format!("{name}（{}{default}）", root.display())
			})
			.collect();
		ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
			.with_instructions(format!("PHP（Intelephense）の定義・参照・型・診断を返す、読み取り専用のサーバー。最初の問い合わせは、索引ができるまで待つので時間がかかる。ワークスペース: {}。ツールの workspace で選ぶ（省略すると、file のパスで決まる）。", list.join("、")))
			.with_server_info(Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")))
	}
}
