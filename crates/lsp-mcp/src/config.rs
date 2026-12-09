//! The configuration file of `php-lsp-mcp`: the workspaces, with names, and how long a language server that nobody asks is kept.
//!
//! ```json
//! {
//!   "idle_secs": 900,
//!   "workspaces": [
//!     {"name": "app", "root": "~/work/app/web", "default": true},
//!     {"root": "/srv/other/web"}
//!   ]
//! }
//! ```
//!
//! A root starts with `~/` for the home directory, or is relative to the directory of the file. A workspace without a name is named
//! after its directory. The one with `"default": true` is the default workspace (else the first one).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// A workspace as it is configured. Without a name, it is named after its directory.
pub struct Spec {
	pub name: Option<String>,
	pub root: PathBuf,
}

pub struct Config {
	pub idle_secs: Option<u64>,
	/// The default workspace comes first.
	pub workspaces: Vec<Spec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
	idle_secs: Option<u64>,
	#[serde(default)]
	workspaces: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
	name: Option<String>,
	root: String,
	#[serde(default)]
	default: bool,
}

/// Where the configuration is looked for when `--config` is not given.
pub fn default_path(home: &Path) -> PathBuf {
	home.join(".config/php-include-lsp/workspaces.json")
}

fn expand(root: &str, home: &Path, base: &Path) -> PathBuf {
	let path = if root == "~" {
		home.to_path_buf()
	} else if let Some(rest) = root.strip_prefix("~/") {
		home.join(rest)
	} else {
		PathBuf::from(root)
	};
	if path.is_absolute() {
		path
	} else {
		base.join(path)
	}
}

/// Read the configuration from its text. `base` is the directory that a relative root is relative to.
///
/// # Errors
///
/// Fails when the text is not a valid configuration: unknown keys, an empty or repeated name, more than one default workspace.
pub fn parse(text: &str, home: &Path, base: &Path) -> Result<Config> {
	let file: File = serde_json::from_str(text).context("設定ファイルの形式が正しくない")?;
	let mut seen: Vec<&str> = Vec::new();
	for name in file.workspaces.iter().filter_map(|e| e.name.as_deref()) {
		if name.is_empty() {
			bail!("設定ファイルの name が空");
		}
		if seen.contains(&name) {
			bail!("設定ファイルの name が重複している: {name}");
		}
		seen.push(name);
	}
	if file.workspaces.iter().filter(|e| e.default).count() > 1 {
		bail!("設定ファイルの default が複数ある");
	}
	let mut workspaces: Vec<Spec> = file
		.workspaces
		.iter()
		.map(|entry| Spec {
			name: entry.name.clone(),
			root: expand(&entry.root, home, base),
		})
		.collect();
	if let Some(index) = file.workspaces.iter().position(|e| e.default) {
		let default = workspaces.remove(index);
		workspaces.insert(0, default);
	}
	Ok(Config {
		idle_secs: file.idle_secs,
		workspaces,
	})
}

/// Read the configuration file.
///
/// # Errors
///
/// Fails when the file cannot be read or is not a valid configuration.
pub fn load(path: &Path, home: &Path) -> Result<Config> {
	let text = std::fs::read_to_string(path)
		.with_context(|| format!("設定ファイルを読めない: {}", path.display()))?;
	let base = path.parent().unwrap_or_else(|| Path::new("."));
	parse(&text, home, base).with_context(|| path.display().to_string())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn roots(config: &Config) -> Vec<String> {
		config
			.workspaces
			.iter()
			.map(|w| w.root.display().to_string())
			.collect()
	}

	#[test]
	fn reads_names_roots_and_the_default() {
		let home = Path::new("/home/me");
		let base = Path::new("/etc/lsp");
		let config = parse(
			r#"{"idle_secs": 60, "workspaces": [
                {"name": "a", "root": "~/work/a"},
                {"root": "/srv/b", "default": true},
                {"name": "c", "root": "rel/c"},
                {"root": "~"}
            ]}"#,
			home,
			base,
		)
		.unwrap();
		assert_eq!(config.idle_secs, Some(60));
		// the default one first; `~` and a relative root are resolved
		assert_eq!(
			roots(&config),
			["/srv/b", "/home/me/work/a", "/etc/lsp/rel/c", "/home/me"]
		);
		assert_eq!(config.workspaces[1].name.as_deref(), Some("a"));
		assert_eq!(config.workspaces[0].name, None);
	}

	#[test]
	fn nothing_is_needed_but_the_roots() {
		let config = parse(
			r#"{"workspaces": [{"root": "/x"}]}"#,
			Path::new("/h"),
			Path::new("/b"),
		)
		.unwrap();
		assert_eq!(config.idle_secs, None);
		assert_eq!(roots(&config), ["/x"]);
		assert!(
			parse("{}", Path::new("/h"), Path::new("/b"))
				.unwrap()
				.workspaces
				.is_empty()
		);
	}

	#[test]
	fn rejects_what_would_be_confusing() {
		let parse = |text: &str| {
			parse(text, Path::new("/h"), Path::new("/b"))
				.err()
				.map(|e| format!("{e:#}"))
		};
		let two_defaults = parse(
			r#"{"workspaces": [{"root": "/a", "default": true}, {"root": "/b", "default": true}]}"#,
		);
		assert!(two_defaults.unwrap().contains("default が複数"));
		let twice =
			parse(r#"{"workspaces": [{"name": "x", "root": "/a"}, {"name": "x", "root": "/b"}]}"#);
		assert!(twice.unwrap().contains("重複"));
		assert!(
			parse(r#"{"workspaces": [{"name": "", "root": "/a"}]}"#)
				.unwrap()
				.contains("空")
		);
		// a typo in a key is not silently ignored
		assert!(parse(r#"{"workspace": []}"#).is_some());
		assert!(parse(r#"{"workspaces": [{"root": "/a", "defalt": true}]}"#).is_some());
		assert!(parse(r#"{"workspaces": [{"name": "a"}]}"#).is_some());
	}

	#[test]
	fn the_default_path_is_below_the_home_directory() {
		assert_eq!(
			default_path(Path::new("/home/me")),
			Path::new("/home/me/.config/php-include-lsp/workspaces.json")
		);
	}
}
