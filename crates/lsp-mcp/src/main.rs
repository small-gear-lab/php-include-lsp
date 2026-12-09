#![allow(
	clippy::multiple_crate_versions,
	reason = "rmcp pulls `syn` twice: `tracing-attributes` uses 2, `rmcp-macros` uses 3 (build time only)"
)]

mod server;

use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use clap::Parser;
use rmcp::{ServiceExt, transport::stdio};
use serde_json::{Map, Value};

/// 言語サーバー（Intelephense）を、読み取り専用の MCP サーバーとして見せる。
/// ファイルは、問い合わせがあったものだけを開く。
#[derive(Parser)]
struct Cli {
	/// ワークスペースのルート
	#[arg(long)]
	workspace: PathBuf,
	/// 言語サーバーの起動コマンド
	#[arg(long)]
	lsp_command: String,
	/// Intelephense の索引の保存先（initializationOptions.storagePath）
	#[arg(long)]
	storage_path: Option<String>,
	/// Intelephense のライセンスキー、またはそれを書いたファイルのパス（initializationOptions.licenceKey）
	#[arg(long)]
	licence_key: Option<String>,
	/// 言語サーバーに渡す引数（`--` のあと）
	#[arg(last = true)]
	lsp_args: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
	let cli = Cli::parse();
	let mut options = Map::new();
	if let Some(path) = cli.storage_path {
		options.insert("storagePath".to_owned(), Value::String(path));
	}
	if let Some(key) = cli.licence_key {
		options.insert("licenceKey".to_owned(), Value::String(key));
	}
	let client = lsp_client::LspClient::start(
		cli.workspace.canonicalize()?,
		&cli.lsp_command,
		&cli.lsp_args,
		Value::Object(options),
	)
	.await?;
	let server = server::PhpLspServer::new(Arc::new(client));
	server.serve(stdio()).await?.waiting().await?;
	Ok(())
}
