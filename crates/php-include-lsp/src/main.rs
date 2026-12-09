//! `php-include-lsp`: an LSP front-end for Intelephense that understands include/require, and the entry point of the tools.
//!
//!   php-include-lsp lsp [args]       LSP proxy for Intelephense (stdio); args go to Intelephense (e.g. --stdio)
//!   php-include-lsp mcp              MCP server (stdio) exposing the include index as tools   (php-include-mcp)
//!   php-include-lsp daemon           the resident daemon (normally started on demand)          (php-include-daemon)
//!   php-include-lsp ensure           make sure an up-to-date daemon is running (for editor clients)
//!   php-include-lsp init [args]      generate the mapping file of a repository (see `init --help`)
//!   php-include-lsp lsp-mcp --workspace DIR [args]
//!                                    read-only MCP server for definition / references / hover / diagnostics (php-lsp-mcp)
//!
//! Without a subcommand the arguments are those of `lsp`, so that a `.lsp.json` that names this binary needs only `--stdio`.

mod init;
mod proxy;

use std::{
	os::unix::process::CommandExt,
	path::{Path, PathBuf},
	process::Command,
};

const USAGE: &str = "php-include-lsp: an LSP front-end for Intelephense that understands include/require.

  php-include-lsp lsp [args]       LSP proxy for Intelephense (stdio); args go to Intelephense (e.g. --stdio)
  php-include-lsp mcp              MCP server (stdio) exposing the include index as tools
  php-include-lsp daemon           the resident daemon (normally started on demand by lsp / mcp)
  php-include-lsp ensure           make sure an up-to-date daemon is running (for editor clients)
  php-include-lsp init [args]      generate the mapping file of a repository (see `init --help`)
  php-include-lsp lsp-mcp --workspace DIR [args]
                                   read-only MCP server (stdio) for definition / references / hover / diagnostics, for clients
                                   without LSP support (Codex). See the README.

Without a subcommand the arguments are those of `lsp` (so that a `.lsp.json` that names this binary needs only `--stdio`).
";

/// A binary that sits next to this one.
fn sibling(name: &str) -> PathBuf {
	std::env::current_exe()
		.ok()
		.and_then(|exe| exe.parent().map(|d| d.join(name)))
		.unwrap_or_else(|| PathBuf::from(name))
}

fn exec(binary: &Path, args: &[String]) -> i32 {
	if !binary.is_file() {
		eprintln!(
			"php-include-lsp: {} is missing; run `cargo build --release`",
			binary.display()
		);
		return 1;
	}
	let error = Command::new(binary).args(args).exec();
	eprintln!(
		"php-include-lsp: cannot start {}: {error}",
		binary.display()
	);
	1
}

/// Start `php-lsp-mcp`, filling in what a client such as Codex does not pass: the Intelephense binary (and its directory in PATH,
/// because the script starts with `#!/usr/bin/env node`), the licence file, a separate index directory and this binary as the
/// language server.
fn lsp_mcp(args: Vec<String>) -> i32 {
	let home = std::env::var("HOME").unwrap_or_default();
	let find = |name: &str| {
		std::env::var_os("PATH").and_then(|p| {
			std::env::split_paths(&p)
				.map(|d| d.join(name))
				.find(|p| p.exists())
		})
	};
	let intelephense = std::env::var_os("INTELEPHENSE_BIN")
		.map(PathBuf::from)
		.or_else(|| find("intelephense"))
		.unwrap_or_else(|| PathBuf::from(&home).join(".npm-global/bin/intelephense"));
	let mut command = Command::new(sibling("php-lsp-mcp"));
	if intelephense.exists() {
		command.env("INTELEPHENSE_BIN", &intelephense);
		if let Some(dir) = intelephense.parent() {
			let mut paths = vec![dir.to_path_buf()];
			paths.extend(std::env::split_paths(
				&std::env::var_os("PATH").unwrap_or_default(),
			));
			if let Ok(joined) = std::env::join_paths(paths) {
				command.env("PATH", joined);
			}
		}
	}
	let split = args.iter().position(|a| a == "--");
	let (mut before, mut after) = match split {
		Some(i) => (args[..i].to_vec(), args[i + 1..].to_vec()),
		None => (args.clone(), Vec::new()),
	};
	let has = |before: &[String], flag: &str| {
		before
			.iter()
			.any(|a| a == flag || a.starts_with(&format!("{flag}=")))
	};
	let licence = PathBuf::from(&home).join(".config/intelephense/licence.txt");
	if !has(&before, "--lsp-command") {
		before.extend([
			"--lsp-command".to_owned(),
			std::env::current_exe()
				.map(|p| p.to_string_lossy().into_owned())
				.unwrap_or_default(),
		]);
	}
	if !has(&before, "--storage-path") {
		before.extend([
			"--storage-path".to_owned(),
			format!("{home}/.cache/php-lsp-mcp"),
		]);
	}
	if !has(&before, "--licence-key") && licence.exists() {
		before.extend([
			"--licence-key".to_owned(),
			licence.to_string_lossy().into_owned(),
		]);
	}
	if after.is_empty() {
		after = vec!["lsp".to_owned(), "--stdio".to_owned()];
	}
	let error = command.args(&before).arg("--").args(&after).exec();
	eprintln!("php-include-lsp: cannot start php-lsp-mcp (run `cargo build --release`): {error}");
	1
}

#[tokio::main]
async fn main() {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let rest = || args.get(1..).unwrap_or_default().to_vec();
	let code = match args.first().map(String::as_str) {
		Some("-h" | "--help" | "help") => {
			print!("{USAGE}");
			0
		}
		Some("mcp") => exec(&sibling("php-include-mcp"), &rest()),
		Some("daemon") => exec(&sibling("php-include-daemon"), &[]),
		Some("lsp-mcp") => lsp_mcp(rest()),
		Some("init") => init::run(rest()),
		Some("ensure") => {
			let client = include_client::Client::new(include_client::Client::default_binary());
			match client.ensure().await {
				Ok(()) => 0,
				Err(e) => {
					eprintln!("php-include-lsp: {e}");
					1
				}
			}
		}
		Some("lsp") => proxy::run(rest()).await,
		_ => proxy::run(args.clone()).await, // no subcommand: the arguments are those of `lsp`
	};
	std::process::exit(code);
}
