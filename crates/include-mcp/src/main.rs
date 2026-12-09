//! MCP server (stdio) exposing the include index of the resident daemon as tools: `who_includes`, `resolve_include`,
//! `variable_origin`, `variable_coverage`, `include_tree`. The index itself lives in the daemon (see `include-daemon`).
#![allow(
	clippy::multiple_crate_versions,
	reason = "rmcp pulls `syn` twice: `tracing-attributes` uses 2, `rmcp-macros` uses 3 (build time only)"
)]

mod server;

use std::{sync::Arc, time::Duration};

use include_client::Client;
use rmcp::{ServiceExt, transport::stdio};
use serde_json::json;
use server::IncludeServer;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
	let client = Arc::new(Client::new(Client::default_binary()));

	// Start indexing the working directory right away, so that the first tool call finds the index (nearly) ready; then
	// keep the daemon from exiting as idle while this server is alive.
	let background = Arc::clone(&client);
	tokio::spawn(async move {
		if let Ok(folder) = std::env::current_dir()
			&& let Err(e) = background
				.call("open", json!({"folder": folder}), Duration::from_secs(30))
				.await
		{
			eprintln!("php-include-mcp: {e}");
		}
		loop {
			tokio::time::sleep(Duration::from_secs(300)).await;
			let _ = background
				.call("ping", json!({}), Duration::from_secs(10))
				.await;
		}
	});

	let ready_wait = std::env::var("PHP_INCLUDE_LSP_READY_WAIT")
		.ok()
		.and_then(|v| v.parse::<f64>().ok())
		.unwrap_or(20.0);
	IncludeServer::new(client, Duration::from_secs_f64(ready_wait))
		.serve(stdio())
		.await?
		.waiting()
		.await?;
	Ok(())
}
