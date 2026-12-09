#![allow(
	clippy::multiple_crate_versions,
	reason = "rmcp pulls `syn` twice: `tracing-attributes` uses 2, `rmcp-macros` uses 3 (build time only)"
)]

mod config;
mod server;
mod workspaces;

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use clap::Parser;
use rmcp::{ServiceExt, transport::stdio};
use workspaces::{Launch, Workspaces};

/// 言語サーバー（Intelephense）を、読み取り専用の MCP サーバーとして見せる。
/// ファイルは、問い合わせがあったものだけを開く。
/// ワークスペースは複数指定できる。言語サーバーは、そのワークスペースへの問い合わせがあって初めて起動し（最初のものだけは、
/// 起動時に先に起動する）、しばらく使われなければ止める。
#[derive(Parser)]
struct Cli {
	/// ワークスペースのルート。複数指定できる。設定ファイルのあとに足される（設定ファイルが無ければ、最初のものが既定）
	#[arg(long)]
	workspace: Vec<PathBuf>,
	/// 設定ファイル（名前つきのワークスペースと `idle_secs`）。省略すると、`~/.config/php-include-lsp/workspaces.json` があれば使う
	#[arg(long)]
	config: Option<PathBuf>,
	/// 言語サーバーの起動コマンド
	#[arg(long)]
	lsp_command: String,
	/// Intelephense の索引の保存先（initializationOptions.storagePath）。ワークスペースごとに、この下のディレクトリを使う
	#[arg(long)]
	storage_path: Option<String>,
	/// Intelephense のライセンスキー、またはそれを書いたファイルのパス（initializationOptions.licenceKey）
	#[arg(long)]
	licence_key: Option<String>,
	/// 使われていない言語サーバーを止めるまでの秒数（0 なら止めない。省略すると、設定ファイル、なければ 900）
	#[arg(long)]
	idle_secs: Option<u64>,
	/// 言語サーバーに渡す引数（`--` のあと）
	#[arg(last = true)]
	lsp_args: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
	let cli = Cli::parse();
	let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
	let config_path = cli
		.config
		.clone()
		.or_else(|| Some(config::default_path(&home)).filter(|path| path.is_file()));
	let loaded = config_path
		.map(|path| config::load(&path, &home))
		.transpose()?;
	let idle_secs = cli
		.idle_secs
		.or_else(|| loaded.as_ref().and_then(|c| c.idle_secs))
		.unwrap_or(900);
	let specs = loaded
		.map(|c| c.workspaces)
		.unwrap_or_default()
		.into_iter()
		.chain(
			cli
				.workspace
				.into_iter()
				.map(|root| config::Spec { name: None, root }),
		);
	let mut roots = Vec::new();
	for spec in specs {
		let root = spec
			.root
			.canonicalize()
			.with_context(|| format!("ワークスペースが見つからない: {}", spec.root.display()))?;
		let name = spec.name.unwrap_or_else(|| {
			root.file_name().map_or_else(
				|| root.display().to_string(),
				|n| n.to_string_lossy().into_owned(),
			)
		});
		roots.push((name, root));
	}
	if roots.is_empty() {
		bail!("ワークスペースが無い。--workspace か、設定ファイル（--config）で指定する");
	}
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
	if idle_secs > 0 {
		let idle = Duration::from_secs(idle_secs);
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
