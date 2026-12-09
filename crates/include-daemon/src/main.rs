//! The resident daemon: owns the reverse include index of every repository, builds it in the background and keeps it
//! current. One daemon is shared by all front-ends (LSP proxy, MCP server, editor clients). It listens on a Unix socket and
//! speaks one JSON object per line (see `handlers`). It is started on demand by a client and exits after
//! `PHP_INCLUDE_LSP_IDLE` seconds without a request.

mod handlers;
mod refine;
mod repo;

use std::{
	fs,
	os::{fd::AsRawFd, unix::fs::PermissionsExt},
	path::PathBuf,
	sync::{Arc, atomic::Ordering},
	time::Duration,
};

use handlers::Daemon;
use tokio::{
	io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
	net::{UnixListener, UnixStream},
};

fn env_seconds(name: &str, default: f64) -> Duration {
	Duration::from_secs_f64(std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default))
}

fn runtime_dir() -> PathBuf {
	let base = std::env::var("XDG_RUNTIME_DIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| format!("/tmp/php-include-lsp-{}-run", unsafe { libc::getuid() }));
	let dir = PathBuf::from(base).join("php-include-lsp");
	let _ = fs::create_dir_all(&dir);
	let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
	dir
}

async fn serve(daemon: Arc<Daemon>, stream: UnixStream) {
	let (reader, mut writer) = stream.into_split();
	let mut lines = BufReader::new(reader).lines();
	while let Ok(Some(line)) = lines.next_line().await {
		let d = Arc::clone(&daemon);
		let reply = tokio::task::spawn_blocking(move || d.respond(&line)).await.unwrap_or_else(|e| format!("{{\"id\":null,\"ok\":false,\"error\":{{\"code\":\"internal\",\"message\":\"{e}\"}}}}"));
		if writer.write_all(reply.as_bytes()).await.is_err() || writer.write_all(b"\n").await.is_err() {
			break;
		}
	}
}

#[tokio::main]
async fn main() {
	let dir = runtime_dir();
	let lock = fs::File::create(dir.join("daemon.lock")).expect("the lock file");
	if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
		return; // another daemon is already running
	}
	let socket = dir.join("daemon.sock");
	let _ = fs::remove_file(&socket);
	let listener = UnixListener::bind(&socket).expect("the socket");
	let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(0o600));
	let daemon = Arc::new(Daemon::new());
	eprintln!("daemon: listening on {} (pid {})", socket.display(), std::process::id());

	let accepting = Arc::clone(&daemon);
	tokio::spawn(async move {
		while let Ok((stream, _)) = listener.accept().await {
			tokio::spawn(serve(Arc::clone(&accepting), stream));
		}
	});

	// The watcher: re-read the files whose mtime changed; every tenth round also look for new files. Also the idle exit.
	let (poll, idle) = (env_seconds("PHP_INCLUDE_LSP_POLL", 3.0), env_seconds("PHP_INCLUDE_LSP_IDLE", 900.0));
	let mut round = 0u64;
	loop {
		tokio::time::sleep(poll).await;
		if daemon.stop.load(Ordering::SeqCst) {
			break;
		}
		round += 1;
		for repo in daemon.repos() {
			if repo.is_ready() {
				let relist = round % 10 == 0;
				let _ = tokio::task::spawn_blocking(move || repo.index.write().unwrap().poll(relist)).await;
			}
		}
		if daemon.idle_for() > idle {
			eprintln!("daemon: idle, exiting");
			break;
		}
	}
	let _ = fs::remove_file(&socket);
}
