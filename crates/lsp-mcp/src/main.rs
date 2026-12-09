#![allow(
	clippy::multiple_crate_versions,
	reason = "rmcp pulls `syn` twice: `tracing-attributes` uses 2, `rmcp-macros` uses 3 (build time only)"
)]

mod server;
mod workspaces;

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use rmcp::{ServiceExt, transport::stdio};
use workspaces::{Launch, Workspaces};

/// 言語サーバー（Intelephense）を、読み取り専用の MCP サーバーとして見せる。
/// ファイルは、問い合わせがあったものだけを開く。
/// ワークスペースは複数指定できる。言語サーバーは、そのワークスペースへの問い合わせがあって初めて起動し（最初のものだけは、
/// 起動時に先に起動する）、しばらく使われなければ止める。
#[derive(Parser)]
struct Cli {
	/// ワークスペースのルート。複数指定できる（最初のものが既定）
	#[arg(long, required = true)]
	workspace: Vec<PathBuf>,
	/// 言語サーバーの起動コマンド
	#[arg(long)]
	lsp_command: String,
	/// Intelephense の索引の保存先（initializationOptions.storagePath）。ワークスペースごとに、この下のディレクトリを使う
	#[arg(long)]
	storage_path: Option<String>,
	/// Intelephense のライセンスキー、またはそれを書いたファイルのパス（initializationOptions.licenceKey）
	#[arg(long)]
	licence_key: Option<String>,
	/// 使われていない言語サーバーを止めるまでの秒数（0 なら止めない）
	#[arg(long, default_value_t = 900)]
	idle_secs: u64,
	/// 言語サーバーに渡す引数（`--` のあと）
	#[arg(last = true)]
	lsp_args: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
	let cli = Cli::parse();
	let roots = cli
		.workspace
		.iter()
		.map(|path| {
			path
				.canonicalize()
				.with_context(|| format!("ワークスペースが見つからない: {}", path.display()))
		})
		.collect::<Result<Vec<_>>>()?;
	let workspaces = Arc::new(Workspaces::new(
		roots,
		Launch {
			command: cli.lsp_command,
			args: cli.lsp_args,
			storage_path: cli.storage_path,
			licence_key: cli.licence_key,
		},
	));

	// The default workspace is started at once, so that its index is ready by the first question.
	let warm = Arc::clone(&workspaces);
	tokio::spawn(async move {
		if let Err(error) = warm.client(0).await {
			eprintln!("php-lsp-mcp: cannot start the language server: {error:#}");
		}
	});
	if cli.idle_secs > 0 {
		let idle = Duration::from_secs(cli.idle_secs);
		let every = (idle / 4).clamp(Duration::from_secs(1), Duration::from_secs(60));
		let watch = Arc::clone(&workspaces);
		tokio::spawn(async move {
			loop {
				tokio::time::sleep(every).await;
				watch.stop_idle(idle).await;
			}
		});
	}

	server::PhpLspServer::new(workspaces)
		.serve(stdio())
		.await?
		.waiting()
		.await?;
	Ok(())
}
