//! `js-lsp-proxy [--server CMD] [--server-arg ARG ...] [--mirror DIR] [--pages | --preload PATH ...]`
//!
//! A language server for the inline scripts of templates and for the scripts of a PHP repository, spoken on stdin and stdout.
//! It starts a JavaScript language server (default: `tsc --lsp --stdio`) and stands between it and the client.
//!
//! * `--server CMD`, `--server-arg ARG`: the command of the language server and its arguments (repeat `--server-arg`)
//! * `--mirror DIR`: the mirror workspace (default: a directory of the temporary directory, removed at the end)
//! * `--pages`: one project for each page (the entry point and the scripts of everything it includes), made from the include
//!   graph of the repository; the client can choose the page with the command `js-lsp-proxy.setPage`
//! * `--preload PATH`: instead of pages, JavaScript files or directories (relative to the repository) that the server is shown
//!   at the start, as one project, so that it knows the globals they define (repeat for more)

use std::{
	io::{BufReader, Stdout},
	path::PathBuf,
	process::{ChildStdin, Command, Stdio},
	sync::{Arc, Mutex},
	thread,
};

use js_lsp_proxy::{
	framing::{read_message, write_message},
	pages::RepoPages,
	proxy::{Out, Proxy},
};

struct Wires {
	server: Mutex<ChildStdin>,
	client: Mutex<Stdout>,
}

impl Wires {
	fn send(&self, out: Out) {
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
	let wires = Arc::new(Wires {
		server: Mutex::new(server_in),
		client: Mutex::new(std::io::stdout()),
	});
	let proxy = Arc::new(Mutex::new(Proxy::new(
		mirror_root.clone(),
		preload,
		with_pages.then(|| Box::new(RepoPages::new()) as Box<dyn js_lsp_proxy::proxy::Pages>),
	)));
	let child = Arc::new(Mutex::new(child));

	{
		let (wires, proxy, child) = (Arc::clone(&wires), Arc::clone(&proxy), Arc::clone(&child));
		thread::spawn(move || {
			let mut input = BufReader::new(std::io::stdin().lock());
			while let Ok(Some(message)) = read_message(&mut input) {
				let out = proxy
					.lock()
					.map(|mut p| p.from_client(message))
					.unwrap_or_default();
				wires.send(out);
			}
			// the client is gone
			if let Ok(mut child) = child.lock() {
				let _ = child.kill();
			}
		});
	}
	let mut server_out = BufReader::new(server_out);
	while let Ok(Some(message)) = read_message(&mut server_out) {
		let out = proxy
			.lock()
			.map(|mut p| p.from_server(message))
			.unwrap_or_default();
		wires.send(out);
	}
	if own_mirror {
		let _ = std::fs::remove_dir_all(&mirror_root);
	}
}
