//! The js settings of the mapping file (`.intelephense-inject.json`): `jsWebRoot`, `jsOwnHosts`, `jsVars`, `jsClasses`.

use std::collections::HashMap;

use serde_json::Value;

use crate::Rewrites;

/// One rule of `jsClasses`: the first rule whose `host` and `path` both match decides the class.
#[derive(Debug, Clone)]
pub struct Rule {
	pub name: String,
	pub class: String,
	pub host: Option<String>,
	/// prefix of the path relative to the web root (no leading slash)
	pub path: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Config {
	/// absolute path of the repository root
	pub root: String,
	/// the mapping file as it was read (`constants`, `scopes`, `wrappers` resolve the paths of `file_get_contents(...)`)
	pub raw: Value,
	/// repository-relative directory the URL `/` maps to (with a trailing slash, or empty)
	pub web_root: String,
	pub own_hosts: Vec<String>,
	/// PHP variable (canonical form) -> the values it may hold (several candidates are all tried)
	pub vars: HashMap<String, Vec<String>>,
	/// `scopes[].jsVars`: (repository-relative path prefix, variables), overriding `vars` below that prefix
	pub scope_vars: Vec<(String, HashMap<String, Vec<String>>)>,
	pub rules: Vec<Rule>,
	/// repository-relative directories (with a trailing slash) that hold templates and samples the product does not use
	pub sample_paths: Vec<String>,
	/// directories of third-party code that is part of the repository (libraries): `site_scope` is `vendor` (`jsVendorPaths`)
	pub vendor_paths: Vec<String>,
	/// the `RewriteRule`s of the `.htaccess` files (`jsHtaccess`; by default the one of the web root)
	pub rewrites: Rewrites,
	/// URL prefixes (no leading slash) that another system serves, e.g. through a proxy of the web server (`jsProxyPrefixes`)
	pub proxy_prefixes: Vec<String>,
	/// the part of the URL that comes before what `jsWebRoot` holds (`shinchiku/` when the site is served at `/shinchiku/`; empty: the web root is `/`).
	/// A URL of the site that does not start with it is another system's (`jsUrlPrefix`)
	pub url_prefix: String,
	/// the arrays that PHP code collects tags in and a template prints (`jsPushArrays`, e.g. `$_header['js']`): what is pushed onto them
	/// that is not a tag but a call of a helper is recorded as a call (`helper_returns_tag`)
	pub push_arrays: Vec<String>,
}

fn strings(value: Option<&Value>) -> Vec<String> {
	value
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(|v| v.as_str().map(str::to_owned))
		.collect()
}

/// `{"$a['k']": "x", "$b['k']": ["x", "y"]}` -> variable -> values
fn var_map(value: Option<&Value>) -> HashMap<String, Vec<String>> {
	value
		.and_then(Value::as_object)
		.map(|o| {
			o.iter()
				.filter_map(|(k, v)| {
					let values = match v {
						Value::String(s) => vec![s.clone()],
						Value::Array(items) => items
							.iter()
							.filter_map(|i| i.as_str().map(str::to_owned))
							.collect(),
						_ => return None,
					};
					(!values.is_empty()).then(|| (crate::canon(k), values))
				})
				.collect()
		})
		.unwrap_or_default()
}

fn with_slash(path: &str) -> String {
	if path.is_empty() || path.ends_with('/') {
		path.to_owned()
	} else {
		format!("{path}/")
	}
}

impl Config {
	/// Read the settings from the parsed mapping file; `root` is the repository root.
	#[must_use]
	pub fn from_json(root: &str, cfg: &Value) -> Self {
		let rules = cfg
			.get("jsClasses")
			.and_then(Value::as_array)
			.into_iter()
			.flatten()
			.filter_map(|r| {
				let get = |k: &str| r.get(k).and_then(Value::as_str).map(str::to_owned);
				Some(Rule {
					name: get("name").unwrap_or_default(),
					class: get("class")?,
					host: get("host"),
					path: get("path"),
				})
			})
			.collect();
		let scope_vars = cfg
			.get("scopes")
			.and_then(Value::as_array)
			.into_iter()
			.flatten()
			.filter_map(|s| {
				let path = with_slash(s.get("path")?.as_str()?);
				Some((path, var_map(s.get("jsVars"))))
			})
			.collect();
		let web_root = with_slash(cfg.get("jsWebRoot").and_then(Value::as_str).unwrap_or(""));
		let htaccess = if cfg.get("jsHtaccess").is_some() {
			strings(cfg.get("jsHtaccess"))
		} else {
			vec![format!("{web_root}.htaccess")]
		};
		Self {
			root: root.to_owned(),
			raw: cfg.clone(),
			rewrites: Rewrites::load(root, &htaccess),
			push_arrays: strings(cfg.get("jsPushArrays"))
				.iter()
				.map(|a| crate::normalize_array(a))
				.collect(),
			url_prefix: cfg
				.get("jsUrlPrefix")
				.and_then(Value::as_str)
				.map(|p| with_slash(p.trim_matches('/')))
				.filter(|p| p != "/")
				.unwrap_or_default(),
			proxy_prefixes: strings(cfg.get("jsProxyPrefixes"))
				.iter()
				.map(|p| p.trim_start_matches('/').to_owned())
				.collect(),
			web_root,
			own_hosts: strings(cfg.get("jsOwnHosts")),
			vars: var_map(cfg.get("jsVars")),
			scope_vars,
			rules,
			sample_paths: strings(cfg.get("jsSamplePaths"))
				.iter()
				.map(|p| with_slash(p))
				.collect(),
			vendor_paths: strings(cfg.get("jsVendorPaths"))
				.iter()
				.map(|p| with_slash(p))
				.collect(),
		}
	}

	/// The files an expression that is the path of an include (`G_TPL_PATH . 'x.js'`, `Finder::get_path(...)`) points to, as repository-relative
	/// paths of files that exist. The constants and wrappers of the mapping file do the work (as for the includes of the index).
	#[must_use]
	pub fn paths_of(&self, rel_file: &str, expr: &str) -> Vec<String> {
		let file = format!("{}/{rel_file}", self.root);
		let mapping = include_resolver::Mapping {
			root: Some(self.root.clone()),
			constants: include_resolver::constants_for(&self.root, &self.raw, &file),
			wrappers: include_resolver::wrappers_of(&self.raw),
		};
		let prefix = format!("{}/", self.root);
		let mut paths: Vec<String> = Vec::new();
		for statement in include_resolver::scan_line(&file, &format!("include {expr};"), &mapping) {
			for (path, _) in statement.exact {
				if let Some(rel) = path.strip_prefix(&prefix)
					&& std::path::Path::new(&path).is_file()
					&& !paths.iter().any(|p| p == rel)
				{
					paths.push(rel.to_owned());
				}
			}
		}
		paths
	}

	/// The file is under one of the `jsVendorPaths`.
	#[must_use]
	pub fn is_vendor(&self, rel_file: &str) -> bool {
		self
			.vendor_paths
			.iter()
			.any(|prefix| rel_file.starts_with(prefix.as_str()))
	}

	/// The file is under one of the `jsSamplePaths`.
	#[must_use]
	pub fn is_sample(&self, rel_file: &str) -> bool {
		self
			.sample_paths
			.iter()
			.any(|prefix| rel_file.starts_with(prefix.as_str()))
	}

	/// Load the settings that apply to `file_path` (None when there is no mapping file above it).
	#[must_use]
	pub fn load(file_path: &str) -> Option<Self> {
		let (root, cfg) = include_resolver::find_config(file_path)?;
		Some(Self::from_json(&root, &cfg))
	}

	/// The variables for a repository-relative file: the global ones, overridden by the longest matching scope.
	#[must_use]
	pub fn vars_for(&self, rel_file: &str) -> HashMap<String, Vec<String>> {
		let mut vars = self.vars.clone();
		let best = self
			.scope_vars
			.iter()
			.filter(|(prefix, _)| rel_file.starts_with(prefix.as_str()))
			.max_by_key(|(prefix, _)| prefix.len());
		if let Some((_, scoped)) = best {
			vars.extend(scoped.clone());
		}
		vars
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sample_paths_are_prefixes_of_directories() {
		let cfg = Config::from_json(
			"/r",
			&serde_json::json!({"jsSamplePaths": ["web/_sample", "web/tpl/sample/"]}),
		);
		assert!(cfg.is_sample("web/_sample/a.tpl"));
		assert!(cfg.is_sample("web/tpl/sample/x/b.tpl"));
		assert!(!cfg.is_sample("web/_sample_other/a.tpl"));
	}
}
