//! `js-lsp-proxy [--server CMD] [--server-arg ARG ...] [--mirror DIR] [--pages | --preload PATH ...]`
//!
//! A language server for the inline scripts of templates and for the scripts of a PHP repository, spoken on stdin and stdout.
//! It starts a JavaScript language server (default: `tsc --lsp --stdio`) and stands between it and the client.
//!
//! * `--server CMD`, `--server-arg ARG`: the command of the language server and its arguments (repeat `--server-arg`)
//! * `--mirror DIR`: the mirror workspace (default: a directory of the temporary directory, removed at the end)
//! * `--pages`: one project for each page (the entry point and the scripts of everything it includes), made from the include
//!   graph of the repository, which the resident daemon of php-include-lsp builds (it is started on demand); the client can choose
//!   the page with the command `js-lsp-proxy.setPage`. While the daemon is still building the index the pages are provisional: the
//!   diagnostics of the documents carry a hint that says so, and they are made again when the index is ready.
//!   `JS_LSP_PROXY_READY_WAIT` (seconds, default 1) is how long a question waits for an index that is being built.
//! * `--preload PATH`: instead of pages, JavaScript files or directories (relative to the repository) that the server is shown
//!   at the start, as one project, so that it knows the globals they define (repeat for more)

use std::{
	io::{BufReader, Stdout},
	path::PathBuf,
	process::{ChildStdin, Command, Stdio},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	thread,
	time::Duration,
};

use include_client::Client;
use js_lsp_proxy::{
	framing::{read_message, write_message},
	pages::{READY_WAIT, RepoPages},
	proxy::{Out, Proxy},
};
use serde_json::json;
use tokio::runtime::Builder;

/// Everything the two threads (client to server, server to client) and the thread that waits for the index share.
struct Hub {
	server: Mutex<ChildStdin>,
	client: Mutex<Stdout>,
	proxy: Mutex<Proxy>,
	daemon: Arc<Client>,
	/// a thread waits for the include index already
	waiting: AtomicBool,
}

impl Hub {
	fn send(self: &Arc<Self>, out: Out) {
		for message in out.to_server {
			if let Ok(mut server) = self.server.lock() {
				let _ = write_message(&mut *server, &message);
			}
		}
		for message in out.to_client {
			if let Ok(mut client) = self.client.lock() {
				let _ = write_message(&mut *client, &message);
			}
		}
		if out.wait_ready && !self.waiting.swap(true, Ordering::SeqCst) {
			self.wait_for_index();
		}
	}

	/// When the daemon has built the include index, make the provisional pages again.
	fn wait_for_index(self: &Arc<Self>) {
		let hub = Arc::clone(self);
		thread::spawn(move || {
			let Ok(runtime) = Builder::new_current_thread().enable_all().build() else {
				return;
			};
			let repo = hub
				.proxy
				.lock()
				.ok()
				.and_then(|p| p.repo().map(std::path::Path::to_path_buf));
			let folder = repo.map_or_else(String::new, |r| r.to_string_lossy().into_owned());
			loop {
				let asked = runtime.block_on(hub.daemon.call(
					"wait",
					json!({"root": folder, "timeout": 30}),
					Duration::from_secs(60),
				));
				match asked {
					Ok(reply) if reply.result["ready"].as_bool().unwrap_or(false) => break,
					Ok(_) => {}
					Err(_) => thread::sleep(Duration::from_secs(2)),
				}
			}
			hub.waiting.store(false, Ordering::SeqCst);
			let out = hub
				.proxy
				.lock()
				.map(|mut p| p.index_ready())
				.unwrap_or_default();
			hub.send(out);
		});
	}
}

fn main() {
	let mut args = std::env::args().skip(1);
	let mut server = "tsc".to_owned();
	let mut server_args: Vec<String> = Vec::new();
	let mut mirror: Option<PathBuf> = None;
	let mut preload: Vec<PathBuf> = Vec::new();
	let mut with_pages = false;
	while let Some(arg) = args.next() {
		let mut value = |name: &str| {
			args
				.next()
				.unwrap_or_else(|| panic!("{name} needs a value"))
		};
		match arg.as_str() {
			"--server" => server = value("--server"),
			"--server-arg" => server_args.push(value("--server-arg")),
			"--mirror" => mirror = Some(PathBuf::from(value("--mirror"))),
			"--preload" => preload.push(PathBuf::from(value("--preload"))),
			"--pages" => with_pages = true,
			other => {
				eprintln!("js-lsp-proxy: unknown argument {other}");
				std::process::exit(2);
			}
		}
	}
	if server_args.is_empty() {
		server_args = vec!["--lsp".to_owned(), "--stdio".to_owned()];
	}
	let own_mirror = mirror.is_none();
	let mirror_root = mirror
		.unwrap_or_else(|| std::env::temp_dir().join(format!("js-lsp-proxy-{}", std::process::id())));

	let mut child = match Command::new(&server)
		.args(&server_args)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::inherit())
		.spawn()
	{
		Ok(child) => child,
		Err(e) => {
			eprintln!("js-lsp-proxy: cannot start {server}: {e}");
			std::process::exit(1);
		}
	};
	let (Some(server_in), Some(server_out)) = (child.stdin.take(), child.stdout.take()) else {
		eprintln!("js-lsp-proxy: the language server has no stdin or stdout");
		std::process::exit(1);
	};
	let daemon = Arc::new(Client::new(Client::default_binary()));
	let ready_wait = std::env::var("JS_LSP_PROXY_READY_WAIT")
		.ok()
		.and_then(|v| v.parse::<f64>().ok())
		.map_or(READY_WAIT, Duration::from_secs_f64);
	let pages = with_pages.then(|| {
		Box::new(RepoPages::new(Arc::clone(&daemon), ready_wait)) as Box<dyn js_lsp_proxy::proxy::Pages>
	});
	let hub = Arc::new(Hub {
		server: Mutex::new(server_in),
		client: Mutex::new(std::io::stdout()),
		proxy: Mutex::new(Proxy::new(mirror_root.clone(), preload, pages)),
		daemon,
		waiting: AtomicBool::new(false),
	});
	let child = Arc::new(Mutex::new(child));

	{
		let (hub, child) = (Arc::clone(&hub), Arc::clone(&child));
		thread::spawn(move || {
			let mut input = BufReader::new(std::io::stdin().lock());
			while let Ok(Some(message)) = read_message(&mut input) {
				let out = hub
					.proxy
					.lock()
					.map(|mut p| p.from_client(message))
					.unwrap_or_default();
				hub.send(out);
			}
			// the client is gone
			if let Ok(mut child) = child.lock() {
				let _ = child.kill();
			}
		});
	}
	let mut server_out = BufReader::new(server_out);
	while let Ok(Some(message)) = read_message(&mut server_out) {
		let out = hub
			.proxy
			.lock()
			.map(|mut p| p.from_server(message))
			.unwrap_or_default();
		hub.send(out);
	}
	if own_mirror {
		let _ = std::fs::remove_dir_all(&mirror_root);
	}
}
