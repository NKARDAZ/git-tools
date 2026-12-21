//! The `.gitinter` configuration file (git-config-like syntax, see [`git_tools_core::gitconfig`]).
//!
//! ```text
//! [settings]                         # optional
//!   on_conflict = reject             # overwrite | preserve | reject
//!   backend = objects                # objects | sparse-checkout
//!   cache_dir = .git-inter/cache
//!
//! [source "graphics"]
//!   repository = "https://github.com/Lampadion/Core"
//!   branch = "main"                  # optional branch or tag, defaults to HEAD
//!   commit = "a1b2c3d4e5f6..."       # optional full hash; wins over `branch`
//!
//! [artifact "graphics"]              # the subsection names the source
//!   source = "path/in/repository"    # a single file or a directory; may be repeated
//!   target = "path/in/project"
//!   on_conflict = preserve           # optional per-artifact override
//!   mode = mixed                     # optional: the target may be shared with other artifacts
//! ```
//!
//! # Wildcards and several sources
//!
//! A trailing `*` is the only wildcard. In `source`, `dir/*` means *everything inside `dir`*
//! (instead of `dir` itself). In `target`, `dir/*` means *inside `dir`, under the own name of
//! the source*:
//!
//! | `source`       | `target`      | result                          |
//! |----------------|---------------|---------------------------------|
//! | `a/b.md`       | `out/c.md`    | `out/c.md`                      |
//! | `a/b.md`       | `out/*`       | `out/b.md`                      |
//! | `a/dir`        | `out/*`       | `out/dir/…`                     |
//! | `a/dir/*`      | `out` / `out/*` | `out/…` (the contents of `dir`) |
//!
//! Repeating `source` copies several elements to the same target; for that the target has to
//! end in `*`, unless every source ends in `*` too. Targets of different artifacts must not
//! overlap, except between artifacts that all declare `mode = mixed`: they may then share a
//! directory and only have to avoid writing the same path.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::error::{Error, Result};
use git_tools_core::gitconfig::{self, Section};
use git_tools_core::object::ObjectId;
use git_tools_core::paths;
use git_tools_core::workspace::source_cache_name;

/// What to do when a local file differs from what the sync would write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
	/// Unconditionally replace the local file with the upstream version.
	Overwrite,
	/// Keep locally modified files untouched.
	Preserve,
	/// Abort the whole sync, before anything is written, if local changes exist.
	#[default]
	Reject,
}

impl FromStr for ConflictPolicy {
	type Err = String;

	fn from_str(text: &str) -> std::result::Result<Self, String> {
		match text.to_ascii_lowercase().as_str() {
			"overwrite" => Ok(Self::Overwrite),
			"preserve" => Ok(Self::Preserve),
			"reject" => Ok(Self::Reject),
			other => Err(format!(
				"unknown conflict policy '{other}' (expected overwrite, preserve or reject)"
			)),
		}
	}
}

/// Strategy used to obtain file contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
	/// Lists the selected paths with `ls-tree` and downloads exactly the needed blobs.
	#[default]
	Objects,
	/// Lets git materialize the selected paths through a sparse checkout in a scratch work tree.
	SparseCheckout,
}

impl FromStr for Backend {
	type Err = String;

	fn from_str(text: &str) -> std::result::Result<Self, String> {
		match text.to_ascii_lowercase().as_str() {
			"objects" => Ok(Self::Objects),
			"sparse-checkout" => Ok(Self::SparseCheckout),
			other => Err(format!(
				"unknown backend '{other}' (expected objects or sparse-checkout)"
			)),
		}
	}
}

/// Global defaults.
#[derive(Debug, Default)]
pub struct Settings {
	pub on_conflict: ConflictPolicy,
	pub backend: Backend,
	pub cache_dir: Option<PathBuf>,
}

/// A remote repository.
#[derive(Debug)]
pub struct Source {
	pub repository: String,
	pub branch: Option<String>,
	pub commit: Option<ObjectId>,
}

/// One file or directory mapping from a source to the project.
#[derive(Debug)]
pub struct Artifact {
	/// Name of the source the artifact is taken from.
	pub source: String,
	/// Path inside the repository; the empty string selects the whole tree.
	pub remote: String,
	/// Destination: the exact file path for files, the target directory for directories.
	pub local: String,
	/// Whether the source selected the directory's contents with a trailing `/*`.
	pub remote_contents: bool,
	pub on_conflict: Option<ConflictPolicy>,
	/// The target may be shared with other artifacts that are `mixed` as well.
	pub mixed: bool,
	/// Line of the section header, for diagnostics.
	pub line: usize,
	/// Line of the `source` entry that produced this mapping.
	pub entry_line: usize,
}

/// Parsed and validated configuration.
#[derive(Debug, Default)]
pub struct Config {
	pub settings: Settings,
	pub sources: BTreeMap<String, Source>,
	pub artifacts: Vec<Artifact>,
}

impl Config {
	/// Reads, parses and validates the configuration file.
	pub fn load(path: &Path) -> Result<Self> {
		let text = fs::read_to_string(path).map_err(Error::io(path))?;
		Self::parse(&text, path)
	}

	/// Parses and validates configuration text; `origin` is only used in error messages.
	pub fn parse(text: &str, origin: &Path) -> Result<Self> {
		let mut config = Self::default();
		let mut settings_seen = false;

		for section in gitconfig::parse(text, origin)? {
			parse_section(&section, &mut config, &mut settings_seen)?;
		}
		config.validate()?;
		Ok(config)
	}

	fn validate(&mut self) -> Result<()> {
		let mut cache_names = std::collections::BTreeMap::new();
		for name in self.sources.keys() {
			validate_cache_identity(name, &mut cache_names)?;
		}
		for artifact in &self.artifacts {
			validate_artifact_source(artifact, &self.sources)?;
		}
		validate_unique_mappings(&self.artifacts)?;
		for (index, first) in self.artifacts.iter().enumerate() {
			validate_target_overlaps(first, self.artifacts.iter().skip(index + 1))?;
		}
		Ok(())
	}

	/// Artifacts that belong to the given source.
	pub fn artifacts_of<'a>(&'a self, source: &'a str) -> impl Iterator<Item = &'a Artifact> {
		self
			.artifacts
			.iter()
			.filter(move |artifact| artifact.source == source)
	}
}

fn parse_section(section: &Section, config: &mut Config, settings_seen: &mut bool) -> Result<()> {
	match (section.name.as_str(), section.subsection.as_deref()) {
		("settings", None) => parse_settings_section(section, config, settings_seen),
		("source", Some(name)) => parse_source_section(section, config, name),
		("artifact", Some(name)) => {
			config.artifacts.extend(parse_artifact(name, section)?);
			Ok(())
		}
		_ => Err(at(
			section,
			"unknown section (expected [settings], [source \"name\"] or [artifact \"name\"])",
		)),
	}
}

fn parse_settings_section(
	section: &Section,
	config: &mut Config,
	settings_seen: &mut bool,
) -> Result<()> {
	if std::mem::replace(settings_seen, true) {
		return Err(at(section, "section [settings] is defined twice"));
	}
	config.settings = parse_settings(section)?;
	Ok(())
}

fn parse_source_section(section: &Section, config: &mut Config, name: &str) -> Result<()> {
	if config.sources.contains_key(name) {
		return Err(at(section, &format!("source '{name}' is defined twice")));
	}
	let source = parse_source(name, section)?;
	config.sources.insert(name.to_owned(), source);
	Ok(())
}

fn validate_cache_identity<'a>(
	name: &'a str,
	cache_names: &mut BTreeMap<String, &'a str>,
) -> Result<()> {
	let cache_name = source_cache_name(name).to_uppercase();
	if let Some(previous) = cache_names.insert(cache_name, name) {
		return Err(Error::Config(format!(
			"sources '{previous}' and '{name}' have colliding cache identities"
		)));
	}
	Ok(())
}

fn validate_artifact_source(artifact: &Artifact, sources: &BTreeMap<String, Source>) -> Result<()> {
	if sources.contains_key(&artifact.source) {
		return Ok(());
	}
	Err(Error::Config(format!(
		"line {}: artifact refers to the unknown source '{}'",
		artifact.line, artifact.source
	)))
}

/// The same repository path mapped to the same project path twice is never intended, even
/// between `mixed` artifacts.
fn validate_unique_mappings(artifacts: &[Artifact]) -> Result<()> {
	let mut seen = BTreeMap::new();
	for artifact in artifacts {
		let key = (&artifact.source, &artifact.remote, &artifact.local);
		if let Some(first) = seen.insert(key, artifact.entry_line) {
			return Err(Error::Config(format!(
				"the source path '{}' of source '{}' is mapped to '{}' twice (lines {first} and {})",
				artifact.remote,
				artifact.source,
				display_local(&artifact.local),
				artifact.entry_line
			)));
		}
	}
	Ok(())
}

fn validate_target_overlaps<'a>(
	first: &Artifact,
	others: impl Iterator<Item = &'a Artifact>,
) -> Result<()> {
	for second in others {
		let shared = first.mixed && second.mixed;
		if paths::overlaps(&first.local, &second.local) && !shared {
			return Err(Error::Config(format!(
				"targets '{}' (line {}) and '{}' (line {}) overlap; artifacts may only share a target when both have `mode = mixed`",
				display_local(&first.local),
				first.entry_line,
				display_local(&second.local),
				second.entry_line
			)));
		}
	}
	Ok(())
}

fn at(section: &Section, message: &str) -> Error {
	Error::Config(format!("line {}: {message}", section.line))
}

fn display_local(local: &str) -> &str {
	if local.is_empty() { "." } else { local }
}

/// Rejects keys that are not in `allowed`.
fn collect_keys(section: &Section, allowed: &[&str]) -> Result<()> {
	match section
		.entries
		.iter()
		.find(|entry| !allowed.contains(&entry.key.as_str()))
	{
		Some(entry) => Err(Error::Config(format!(
			"line {}: unknown key '{}' (allowed: {})",
			entry.line,
			entry.key,
			allowed.join(", ")
		))),
		None => Ok(()),
	}
}

/// Maps the entries of a section to their values, rejecting unknown and repeated keys.
fn collect<'a>(section: &'a Section, allowed: &[&str]) -> Result<BTreeMap<&'a str, &'a str>> {
	let mut values = BTreeMap::new();
	for entry in &section.entries {
		if !allowed.contains(&entry.key.as_str()) {
			return Err(Error::Config(format!(
				"line {}: unknown key '{}' (allowed: {})",
				entry.line,
				entry.key,
				allowed.join(", ")
			)));
		}
		if values
			.insert(entry.key.as_str(), entry.value.as_str())
			.is_some()
		{
			return Err(Error::Config(format!(
				"line {}: key '{}' is set twice",
				entry.line, entry.key
			)));
		}
	}
	Ok(values)
}

fn parse_value<T: FromStr<Err = String>>(section: &Section, key: &str, value: &str) -> Result<T> {
	value.parse().map_err(|message: String| {
		let line = section
			.entries
			.iter()
			.find(|entry| entry.key == key)
			.map_or(section.line, |entry| entry.line);
		Error::Config(format!("line {line}: {message}"))
	})
}

fn parse_settings(section: &Section) -> Result<Settings> {
	let values = collect(section, &["on_conflict", "backend", "cache_dir"])?;
	let mut settings = Settings::default();
	if let Some(value) = values.get("on_conflict") {
		settings.on_conflict = parse_value(section, "on_conflict", value)?;
	}
	if let Some(value) = values.get("backend") {
		settings.backend = parse_value(section, "backend", value)?;
	}
	if let Some(value) = values.get("cache_dir") {
		settings.cache_dir = Some(PathBuf::from(value));
	}
	Ok(settings)
}

fn parse_source(name: &str, section: &Section) -> Result<Source> {
	let name_ok = !name.is_empty()
		&& !name.starts_with('.')
		&& name
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
		&& !name.starts_with(' ')
		&& !name.ends_with([' ', '.'])
		&& !name.chars().any(char::is_control)
		&& {
			let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
			!matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
				&& !stem
					.strip_prefix("COM")
					.or_else(|| stem.strip_prefix("LPT"))
					.is_some_and(|suffix| matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
		};
	if !name_ok {
		return Err(at(
			section,
			&format!(
				"source name '{name}' must consist of ASCII letters, digits, '-', '_', '.' or inner spaces, must not start with '.', and must not be a reserved Windows device name"
			),
		));
	}

	let values = collect(section, &["repository", "branch", "commit"])?;
	let repository = values
		.get("repository")
		.map(|value| value.trim())
		.filter(|value| !value.is_empty())
		.ok_or_else(|| at(section, &format!("source '{name}' needs a 'repository'")))?;
	if repository.starts_with('-') || repository.chars().any(char::is_control) {
		return Err(at(section, "invalid repository location"));
	}

	let branch = values
		.get("branch")
		.map(|value| value.trim())
		.filter(|value| !value.is_empty())
		.map(str::to_owned);
	if let Some(branch) = &branch {
		let bad = branch.starts_with('-')
			|| branch.contains(':')
			|| branch.chars().any(|c| c.is_control() || c.is_whitespace());
		if bad {
			return Err(at(section, &format!("invalid branch '{branch}'")));
		}
	}

	let commit = values
		.get("commit")
		.map(|value| ObjectId::parse(value))
		.transpose()
		.map_err(|error| at(section, &error.to_string()))?;

	Ok(Source {
		repository: repository.to_owned(),
		branch,
		commit,
	})
}

/// Splits a trailing wildcard off a path; `true` means that it was there.
fn strip_wildcard(text: &str) -> Result<(&str, bool)> {
	if text == "*" {
		return Ok(("", true));
	}
	if let Some(base) = text.strip_suffix("/*") {
		return Ok((base, true));
	}
	if text.contains('*') {
		return Err(Error::Config(format!(
			"'{text}': `*` is only supported as the whole last component of a path"
		)));
	}
	Ok((text, false))
}

/// Turns a `source` and a `target` as written in the configuration into the repository path
/// and the project path of one mapping; see the module documentation for the wildcards.
pub fn resolve_mapping(source: &str, target: &str) -> Result<(String, String)> {
	let (remote_text, contents) = strip_wildcard(source)?;
	let unified_target = target.replace('\\', "/");
	let (local_text, by_name) = strip_wildcard(&unified_target)?;
	let remote = paths::normalize_remote(remote_text)?;
	let mut local = crate::layout::normalize_local(local_text)?;
	if by_name && !contents {
		let name = remote.rsplit('/').next().unwrap_or_default();
		if name.is_empty() {
			return Err(Error::Config(
				"the whole repository has no name to place under a `*` target; use `*` as the source to copy its contents"
					.to_owned(),
			));
		}
		local = paths::join(&local, name);
	}
	Ok((remote, local))
}

/// The entry of `key`, which may appear at most once.
fn unique<'a>(section: &'a Section, key: &str) -> Result<Option<&'a gitconfig::Entry>> {
	let mut found = section.entries.iter().filter(|entry| entry.key == key);
	let first = found.next();
	match found.next() {
		Some(second) => Err(Error::Config(format!(
			"line {}: key '{key}' is set twice",
			second.line
		))),
		None => Ok(first),
	}
}

fn parse_mode(entry: Option<&gitconfig::Entry>) -> Result<bool> {
	match entry.map(|entry| (entry.value.as_str(), entry.line)) {
		None => Ok(false),
		Some(("mixed", _)) => Ok(true),
		Some((other, line)) => Err(Error::Config(format!(
			"line {line}: unknown mode '{other}' (expected mixed)"
		))),
	}
}

/// One `[artifact]` section yields one mapping per `source` entry.
fn parse_artifact(name: &str, section: &Section) -> Result<Vec<Artifact>> {
	collect_keys(section, &["source", "target", "on_conflict", "mode"])?;
	let target = unique(section, "target")?
		.ok_or_else(|| at(section, &format!("artifact '{name}' needs a 'target'")))?;
	let on_conflict = unique(section, "on_conflict")?
		.map(|entry| parse_value(section, "on_conflict", &entry.value))
		.transpose()?;
	let mixed = parse_mode(unique(section, "mode")?)?;

	let sources: Vec<&gitconfig::Entry> = section
		.entries
		.iter()
		.filter(|entry| entry.key == "source")
		.collect();
	if sources.is_empty() {
		return Err(at(section, &format!("artifact '{name}' needs a 'source'")));
	}
	let (_, target_by_name) = strip_wildcard(&target.value.replace('\\', "/"))?;
	if sources.len() > 1 && !target_by_name {
		let all_contents = sources
			.iter()
			.all(|entry| strip_wildcard(&entry.value).is_ok_and(|(_, contents)| contents));
		if !all_contents {
			return Err(at(
				section,
				"several sources need a target that ends in `*` (or sources that all end in `*`)",
			));
		}
	}
	sources
		.into_iter()
		.map(|entry| {
			let (_, remote_contents) = strip_wildcard(&entry.value)?;
			let (remote, local) = resolve_mapping(&entry.value, &target.value)
				.map_err(|error| Error::Config(format!("line {}: {error}", entry.line)))?;
			Ok(Artifact {
				source: name.to_owned(),
				remote,
				local,
				remote_contents,
				on_conflict,
				mixed,
				line: section.line,
				entry_line: entry.line,
			})
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	const SAMPLE: &str = r#"
[settings]
  on_conflict = preserve

[source "graphics"]
  repository = "https://github.com/Lampadion/Core"
  branch = "main"
  commit = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678"

[source "another source"]
  repository = "../local-repo"

[artifact "graphics"]
  source = "crates/assets/logo.svg" # single file
  target = "assets/logos/application-logo.svg"

[artifact "graphics"]
  source = "/crates/assets/ui/"     # dir
  target = "assets\\ui"
  on_conflict = overwrite

[artifact "another source"]
  source = ""
  target = "vendor/all"
"#;

	fn parse(text: &str) -> Result<Config> {
		Config::parse(text, Path::new("test"))
	}

	#[test]
	fn parses_the_documented_format() {
		let config = parse(SAMPLE).unwrap();
		assert_eq!(config.settings.on_conflict, ConflictPolicy::Preserve);
		assert_eq!(config.settings.backend, Backend::Objects);
		assert_eq!(config.sources.len(), 2);
		let graphics = config.sources.get("graphics").unwrap();
		assert_eq!(graphics.branch.as_deref(), Some("main"));
		assert!(graphics.commit.is_some());
		assert_eq!(config.artifacts.len(), 3);
		let artifact = config.artifacts.get(1).unwrap();
		assert_eq!(artifact.remote, "crates/assets/ui");
		assert_eq!(artifact.local, "assets/ui");
		assert_eq!(artifact.on_conflict, Some(ConflictPolicy::Overwrite));
		assert_eq!(config.artifacts_of("another source").count(), 1);
	}

	#[test]
	fn defaults_to_reject() {
		assert_eq!(
			parse("").unwrap().settings.on_conflict,
			ConflictPolicy::Reject
		);
	}

	#[test]
	fn rejects_unknown_source_section_and_key() {
		let artifact = "[artifact \"x\"]\n source = a\n target = b\n";
		assert!(matches!(parse(artifact), Err(Error::Config(_))));
		assert!(parse("[bogus]\n").is_err());
		assert!(parse("[settings]\n unknown = 1\n").is_err());
		assert!(parse("[source \"s\"]\n repository = r\n repository = r2\n").is_err());
	}

	#[test]
	fn requires_mandatory_keys() {
		assert!(parse("[source \"s\"]\n branch = main\n").is_err());
		assert!(parse("[source \"s\"]\n repository = r\n[artifact \"s\"]\n source = a\n").is_err());
	}

	#[test]
	fn rejects_duplicate_sources_and_overlapping_targets() {
		let duplicate = "[source \"s\"]\n repository = r\n[source \"s\"]\n repository = r\n";
		assert!(parse(duplicate).is_err());
		let overlap = "[source \"s\"]\n repository = r\n[artifact \"s\"]\n source = a\n target = out\n[artifact \"s\"]\n source = b\n target = out/inner\n";
		assert!(matches!(parse(overlap), Err(Error::Config(_))));
	}

	#[test]
	fn rejects_bad_values() {
		assert!(parse("[source \"s\"]\n repository = r\n branch = --upload-pack=x\n").is_err());
		assert!(parse("[source \"s\"]\n repository = r\n commit = abc\n").is_err());
		assert!(parse("[source \"s\"]\n repository = -x\n").is_err());
		assert!(parse("[settings]\n on_conflict = maybe\n").is_err());
		assert!(parse("[source \"bad.\"]\n repository = r\n").is_err());
		assert!(parse("[source \"CON\"]\n repository = r\n").is_err());
		assert!(
			parse("[source \"Core\"]\n repository = r\n[source \"core\"]\n repository = r2\n").is_err()
		);
	}

	#[test]
	fn accepts_sha256_commits() {
		let text = format!(
			"[source \"s\"]\n repository = r\n commit = {}\n",
			"ab".repeat(32)
		);
		assert!(parse(&text).is_ok());
	}

	fn mapping(source: &str, target: &str) -> (String, String) {
		resolve_mapping(source, target).unwrap()
	}

	fn pair(remote: &str, local: &str) -> (String, String) {
		(remote.to_owned(), local.to_owned())
	}

	#[test]
	fn wildcards_resolve_to_plain_mappings() {
		assert_eq!(mapping("a/b.md", "out/c.md"), pair("a/b.md", "out/c.md"));
		assert_eq!(mapping("a/b.md", "out/*"), pair("a/b.md", "out/b.md"));
		assert_eq!(mapping("a/dir", "out/*"), pair("a/dir", "out/dir"));
		assert_eq!(mapping("a/dir/*", "out"), pair("a/dir", "out"));
		assert_eq!(mapping("a/dir/*", "out/*"), pair("a/dir", "out"));
		assert_eq!(mapping("*", "out/*"), pair("", "out"));
		assert_eq!(mapping("a/b.md", "out\\*"), pair("a/b.md", "out/b.md"));
		assert!(resolve_mapping("", "out/*").is_err());
		assert!(resolve_mapping("a/*/b", "out").is_err());
		assert!(resolve_mapping("*.md", "out").is_err());
		assert!(resolve_mapping("a", "o*t").is_err());
	}

	const MULTI: &str = "[source \"s\"]\n repository = r\n[artifact \"s\"]\n source = a/*\n source = b.md\n source = c/d.md\n target = out/*\n mode = mixed\n";

	#[test]
	fn one_section_may_hold_several_sources() {
		let config = parse(MULTI).unwrap();
		let mappings: Vec<_> = config
			.artifacts
			.iter()
			.map(|artifact| (artifact.remote.as_str(), artifact.local.as_str()))
			.collect();
		assert_eq!(
			mappings,
			vec![("a", "out"), ("b.md", "out/b.md"), ("c/d.md", "out/d.md")]
		);
		assert!(config.artifacts.iter().all(|artifact| artifact.mixed));
		let lines: Vec<_> = config.artifacts.iter().map(|a| a.entry_line).collect();
		assert_eq!(lines, vec![4, 5, 6]);
	}

	#[test]
	fn overlapping_targets_need_mixed_on_both_sides() {
		assert!(parse(&MULTI.replace(" mode = mixed\n", "")).is_err());
		let one_sided = format!("{MULTI}[artifact \"s\"]\n source = x.md\n target = out/x.md\n");
		assert!(parse(&one_sided).is_err());
		let both =
			format!("{MULTI}[artifact \"s\"]\n source = x.md\n target = out/x.md\n mode = mixed\n");
		assert!(parse(&both).is_ok());
	}

	#[test]
	fn several_sources_need_a_target_that_can_hold_them() {
		let head = "[source \"s\"]\n repository = r\n[artifact \"s\"]\n";
		let plain = format!("{head} source = a.md\n source = b.md\n target = out\n mode = mixed\n");
		assert!(parse(&plain).is_err());
		let contents = format!("{head} source = a/*\n source = b/*\n target = out\n mode = mixed\n");
		assert!(parse(&contents).is_ok());
		let unknown = format!("{head} source = a.md\n target = out\n mode = shared\n");
		assert!(parse(&unknown).is_err());
		let twice = format!("{head} source = a.md\n target = o\n target = p\n");
		assert!(parse(&twice).is_err());
	}

	#[test]
	fn the_same_mapping_twice_is_rejected_even_when_mixed() {
		let head = "[source \"s\"]\n repository = r\n[artifact \"s\"]\n";
		let twice = format!("{head} source = a.md\n source = ./a.md\n target = out/*\n mode = mixed\n");
		assert!(parse(&twice).is_err());
		let apart = format!("{head} source = a.md\n source = b.md\n target = out/*\n mode = mixed\n");
		assert!(parse(&apart).is_ok());
	}
}
