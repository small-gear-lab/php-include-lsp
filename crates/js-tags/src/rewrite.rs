//! The `RewriteRule`s of `.htaccess` files: which file serves a URL that is not a file.
//!
//! A legacy site serves scripts that are PHP (`js/tc/tracking.js` is `js/tc/tracking.php`) or that carry a number in the path
//! (`mansion/123/js/index.js` is `mansion/id/js/index.php?id=123`) through such rules. Only what a rule does to the path is
//! read: redirects (`R`), forbidden and gone (`F`, `G`), proxies (`P`) and rules with a `%{...}` in the target are left out, and a rule
//! after a `RewriteCond` is marked as conditional (the condition is not evaluated).

use std::fs;

use fancy_regex::Regex;

/// The characters that end the literal beginning of a pattern.
const META: &str = ".*+?()[]{}|$^";

#[derive(Debug, Clone)]
struct Rule {
	regex: Regex,
	/// the target with `$1`..`$9`, as a path of the web root, without the query
	target: String,
	/// the literal beginning of the pattern (`mansion/` of `^mansion/([0-9]+)/js/index.js$`)
	prefix: String,
	file: String,
	line: usize,
	conditional: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Rewrites {
	rules: Vec<Rule>,
}

/// What a rule does to a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
	/// the path of the web root that serves the URL
	pub target: String,
	/// the file of the rule (as given to `parse`) and its line, 1-based
	pub file: String,
	pub line: usize,
	/// a `RewriteCond` stands before the rule, which is not evaluated: the rule may not apply
	pub conditional: bool,
}

/// The literal beginning of a pattern: after `^`, up to the first character that is not itself.
fn literal_prefix(pattern: &str) -> String {
	let mut out = String::new();
	let mut chars = pattern.trim_start_matches('^').chars();
	while let Some(c) = chars.next() {
		if c == '\\' {
			match chars.next() {
				Some(next) if !next.is_ascii_alphanumeric() => out.push(next),
				_ => break,
			}
		} else if META.contains(c) {
			break;
		} else {
			out.push(c);
		}
	}
	out
}

/// The words of a line, a quoted word as one word without its quotes.
fn words(line: &str) -> Vec<String> {
	let mut out = Vec::new();
	let mut chars = line.chars().peekable();
	while let Some(&c) = chars.peek() {
		if c.is_whitespace() {
			chars.next();
		} else if c == '"' || c == '\'' {
			chars.next();
			out.push(chars.by_ref().take_while(|&d| d != c).collect());
		} else {
			let mut word = String::new();
			while let Some(&d) = chars.peek() {
				if d.is_whitespace() {
					break;
				}
				word.push(d);
				chars.next();
			}
			out.push(word);
		}
	}
	out
}

impl Rewrites {
	/// Read the `.htaccess` files of a repository (`rel_files` are relative to `root`; a file that is not there is skipped).
	#[must_use]
	pub fn load(root: &str, rel_files: &[String]) -> Self {
		let mut rewrites = Self::default();
		for rel in rel_files {
			if let Ok(bytes) = fs::read(format!("{root}/{rel}")) {
				rewrites.parse(&String::from_utf8_lossy(&bytes), rel);
			}
		}
		rewrites
	}

	/// Add the rules of one file.
	pub fn parse(&mut self, text: &str, file: &str) {
		let mut condition_before = false;
		for (number, line) in text.lines().enumerate() {
			let line = line.trim();
			if line.starts_with('#') {
				continue;
			}
			let words = words(line);
			match words.first().map(|w| w.to_ascii_lowercase()).as_deref() {
				Some("rewritecond") => condition_before = true,
				Some("rewriterule") if words.len() >= 3 => {
					let flags = words.get(3).map_or("", |f| f.trim_matches(['[', ']']));
					if let Some(rule) = Self::rule(
						&words[1],
						&words[2],
						flags,
						file,
						number + 1,
						condition_before,
					) {
						self.rules.push(rule);
					}
					condition_before = false;
				}
				_ => {}
			}
		}
	}

	fn rule(
		pattern: &str,
		target: &str,
		flags: &str,
		file: &str,
		line: usize,
		conditional: bool,
	) -> Option<Rule> {
		let flag = |name: &str| {
			flags.split(',').any(|f| {
				f.split('=')
					.next()
					.is_some_and(|f| f.eq_ignore_ascii_case(name))
			})
		};
		if target == "-"
			|| target.starts_with("http")
			|| target.contains("%{")
			|| ["R", "F", "G", "P"].iter().any(|f| flag(f))
		{
			return None;
		}
		let regex = Regex::new(&if flag("NC") {
			format!("(?i){pattern}")
		} else {
			pattern.to_owned()
		})
		.ok()?;
		let path = target.split('?').next().unwrap_or("");
		Some(Rule {
			regex,
			target: path.trim_start_matches('/').to_owned(),
			prefix: literal_prefix(pattern),
			file: file.to_owned(),
			line,
			conditional,
		})
	}

	fn hit(rule: &Rule, groups: &[Option<String>]) -> Hit {
		let mut target = rule.target.clone();
		// a group that did not take part in the match is empty, as in Apache
		for (i, group) in groups.iter().enumerate().rev() {
			target = target.replace(&format!("${}", i + 1), group.as_deref().unwrap_or(""));
		}
		Hit {
			target,
			file: rule.file.clone(),
			line: rule.line,
			conditional: rule.conditional,
		}
	}

	/// The text of the groups `$1`..`$9` of a match; None when the rule does not match, or when a group takes `whole` characters,
	/// that is all of the URL (`^a1/(.*)$` takes anything: that the rule matches says nothing about the URL).
	fn groups(rule: &Rule, text: &str, whole: usize) -> Option<Vec<Option<String>>> {
		let caps = rule.regex.captures(text).ok()??;
		let groups: Vec<Option<String>> = (1..10)
			.map(|n| caps.get(n).map(|m| m.as_str().to_owned()))
			.collect();
		let swallows = groups
			.iter()
			.flatten()
			.any(|g| !g.is_empty() && g.len() + 1 >= whole);
		(!swallows).then_some(groups)
	}

	/// The first rule that takes a path of the web root (no leading slash, no query) to another path.
	#[must_use]
	pub fn apply(&self, web_path: &str) -> Option<Hit> {
		self.rules.iter().find_map(|rule| {
			let hit = Self::hit(rule, &Self::groups(rule, web_path, web_path.len())?);
			(hit.target != web_path).then_some(hit)
		})
	}

	/// The rules that a relative URL can match from some directory: the literal beginning of a rule is tried as that directory.
	/// The page that loads the URL is not known, so these are candidates.
	#[must_use]
	pub fn apply_relative(&self, relative: &str) -> Vec<Hit> {
		let mut hits: Vec<Hit> = Vec::new();
		for rule in &self.rules {
			let candidate = format!("{}{relative}", rule.prefix);
			if let Some(groups) = Self::groups(rule, &candidate, relative.len()) {
				let hit = Self::hit(rule, &groups);
				if hit.target != candidate && !hits.contains(&hit) {
					hits.push(hit);
				}
			}
		}
		hits
	}

	#[must_use]
	pub const fn is_empty(&self) -> bool {
		self.rules.is_empty()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn rewrites() -> Rewrites {
		let mut r = Rewrites::default();
		r.parse(
			"RewriteEngine On\n\
			 # a comment\n\
			 RewriteRule ^js/tc/tracking\\.js$ js/tc/tracking.php [QSA,L]\n\
			 RewriteRule ^mansion/([1-9][0-9]*)/js/index.js$ mansion/id/js/index.php?id=$1 [QSA,L]\n\
			 RewriteRule ^old/(.*)$ /new/$1 [R=301,L]\n\
			 RewriteRule ^(.*)$ https://%{HTTP_HOST}/$1 [R,L]\n\
			 RewriteCond %{HTTP_USER_AGENT} iPhone\n\
			 RewriteRule ^review_station/js(_m)?/form\\.js$ /review_station/js$1/form.php [QSA,L]\n\
			 RewriteRule \"^img/(.*)\\.gif$\" img/$1.png [NC]\n",
			".htaccess",
		);
		r
	}

	#[test]
	fn a_rule_takes_a_path_to_the_file_that_serves_it() {
		let r = rewrites();
		let hit = r.apply("js/tc/tracking.js").unwrap();
		assert_eq!(
			(hit.target.as_str(), hit.line, hit.conditional),
			("js/tc/tracking.php", 3, false)
		);
		let hit = r.apply("mansion/123/js/index.js").unwrap();
		assert_eq!(hit.target, "mansion/id/js/index.php");
		assert!(r.apply("js/other.js").is_none());
	}

	#[test]
	fn redirects_and_conditions_are_told_apart() {
		let r = rewrites();
		assert!(
			r.apply("old/page").is_none(),
			"a redirect does not serve a file"
		);
		let hit = r.apply("review_station/js_m/form.js").unwrap();
		assert_eq!(hit.target, "review_station/js_m/form.php");
		assert!(hit.conditional, "a RewriteCond stands before the rule");
		// the condition is for the next rule only
		assert!(!r.apply("img/a.GIF").unwrap().conditional);
	}

	#[test]
	fn a_relative_url_is_tried_from_the_beginning_of_a_rule() {
		let r = rewrites();
		let hits = r.apply_relative("1/js/index.js");
		assert_eq!(hits.len(), 1);
		assert_eq!(hits[0].target, "mansion/id/js/index.php");
		assert_eq!(r.apply_relative("../js/x.js"), Vec::<Hit>::new());
	}

	#[test]
	fn a_rule_that_takes_anything_says_nothing_about_a_relative_url() {
		let mut r = Rewrites::default();
		r.parse(
			"RewriteRule ^a1/prefecture/(.*)$ a1/search/index.php?url=$1 [QSA,L]\n",
			".htaccess",
		);
		// `a1/prefecture/` is only the beginning that the rule needs; `js/page.js` is swallowed whole by `(.*)`
		assert_eq!(r.apply_relative("js/page.js"), Vec::<Hit>::new());
		// a path that the rule really takes is still taken
		assert_eq!(
			r.apply("a1/prefecture/tokyo/page").unwrap().target,
			"a1/search/index.php"
		);
	}

	#[test]
	fn a_group_that_did_not_match_is_empty() {
		let mut r = Rewrites::default();
		r.parse(
			"RewriteRule ^review_station/js(_m)?/form\\.js$ /review_station/js$1/form.php\n",
			".htaccess",
		);
		assert_eq!(
			r.apply("review_station/js/form.js").unwrap().target,
			"review_station/js/form.php"
		);
		assert_eq!(
			r.apply("review_station/js_m/form.js").unwrap().target,
			"review_station/js_m/form.php"
		);
	}

	#[test]
	fn the_literal_beginning_of_a_pattern() {
		assert_eq!(
			literal_prefix("^mansion/([1-9][0-9]*)/js/index.js$"),
			"mansion/"
		);
		assert_eq!(
			literal_prefix(r"^js/cta-forwarder\.js$"),
			"js/cta-forwarder.js"
		);
	}
}
