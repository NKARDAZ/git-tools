//! Fast, read-only inspection of upstream artifact changes.
//!
//! An unchanged remote revision needs only one `ls-remote`: the lock file already identifies
//! the synchronized state, so no cache repository is opened and no project files are read.
//! Changed revisions are compared with `diff-tree`, using commit and tree objects but no blobs.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::config::{Artifact, Config, Source};
use crate::error::{Error, Result};
use crate::lock::{ArtifactKey, Lock};
use crate::sync::{cache_directory, project_root};
use git_tools_core::error::Error as ToolsError;
use git_tools_core::git::resolve_repository;
use git_tools_core::git::{GitRepo, TreeChange};
use git_tools_core::object::ObjectId;
use git_tools_core::paths;
use git_tools_core::workspace::{ensure_ignored_directory, ensure_real_directory, resolve_path};

/// Options of one `inspect` invocation.
#[derive(Debug, Clone)]
pub struct InspectOptions {
	pub config_path: PathBuf,
	pub lock_path: PathBuf,
	pub source: String,
	/// Select only the artifact mapping with this source path.
	pub source_path: Option<String>,
	/// Select all artifact mappings with this target path.
	pub target_path: Option<String>,
	/// Overrides the configured repository cache directory.
	pub cache_dir: Option<PathBuf>,
}

/// Upstream state of one source and its selected artifact mappings.
#[derive(Debug)]
pub struct InspectReport {
	pub source: String,
	pub revision: String,
	pub resolved_commit: ObjectId,
	pub locked_commit: Option<ObjectId>,
	pub artifacts: Vec<ArtifactInspection>,
}

/// Upstream state of one configured artifact mapping.
#[derive(Debug)]
pub struct ArtifactInspection {
	pub source_path: String,
	pub target_path: String,
	pub line: usize,
	pub base_commit: Option<ObjectId>,
	pub status: ArtifactStatus,
	pub changes: Vec<TreeChange>,
}

/// What is known about upstream changes without inspecting local project files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactStatus {
	/// The artifact has no base in the lock file.
	Unsynchronized,
	/// Its base is the resolved commit.
	UpToDate,
	/// Its base differs from the resolved commit, but the selected subtree is unchanged.
	Unchanged,
	/// The selected subtree differs between its base and the resolved commit.
	Outdated,
	/// The base commit is not available in the cache and could not be fetched.
	BaseUnavailable,
}

impl ArtifactStatus {
	/// The stable name used in text and JSON output.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Unsynchronized => "unsynchronized",
			Self::UpToDate => "up-to-date",
			Self::Unchanged => "unchanged",
			Self::Outdated => "outdated",
			Self::BaseUnavailable => "base-unavailable",
		}
	}
}

/// Inspects upstream changes for all or selected artifacts of one configured source.
pub fn inspect(options: &InspectOptions) -> Result<InspectReport> {
	let config_path = resolve_path(&options.config_path)?;
	let lock_path = resolve_path(&options.lock_path)?;
	let root = ensure_real_directory(&project_root(&config_path))?;
	let config = Config::load(&config_path)?;
	let lock = Lock::load(&lock_path)?;
	let source = config
		.sources
		.get(&options.source)
		.ok_or_else(|| Error::Config(format!("unknown source '{}'", options.source)))?;
	let selected = select_artifacts(&config, options)?;
	let locked_commit = lock.sources.get(&options.source).cloned();
	let url = resolve_repository(&root, &source.repository);
	let resolved_commit = resolve_revision(source, &url)?;
	let cache_dir = cache_directory(&root, &config, options.cache_dir.as_ref())?;
	let mut context = InspectionContext {
		cache_dir: &cache_dir,
		url: &url,
		resolved_commit: &resolved_commit,
		repo: None,
		ensured_commits: BTreeMap::new(),
	};
	let artifacts = selected
		.into_iter()
		.map(|artifact| {
			inspect_artifact(
				&mut context,
				&options.source,
				artifact,
				&lock,
				&resolved_commit,
			)
		})
		.collect::<Result<Vec<_>>>()?;
	Ok(InspectReport {
		source: options.source.clone(),
		revision: source.branch.clone().unwrap_or_else(|| "HEAD".to_owned()),
		resolved_commit,
		locked_commit,
		artifacts,
	})
}

/// Resolves a pinned commit locally; a moving revision needs exactly one remote query.
fn resolve_revision(source: &Source, url: &str) -> Result<ObjectId> {
	match &source.commit {
		Some(commit) => Ok(commit.clone()),
		None => Ok(GitRepo::resolve_remote_revision(
			url,
			source.branch.as_deref().unwrap_or("HEAD"),
		)?),
	}
}

/// Selects mappings by their normalized source or target path, preserving configuration order.
fn select_artifacts<'a>(
	config: &'a Config,
	options: &'a InspectOptions,
) -> Result<Vec<&'a Artifact>> {
	let source_path = options
		.source_path
		.as_deref()
		.map(normalize_source_selector)
		.transpose()?;
	let target_path = options
		.target_path
		.as_deref()
		.map(normalize_target_selector)
		.transpose()?;
	let selected: Vec<_> = config
		.artifacts_of(&options.source)
		.filter(|artifact| {
			source_path.as_ref().is_none_or(|(path, contents)| {
				path == &artifact.remote && (!contents || artifact.remote_contents)
			})
				&& target_path.as_ref().is_none_or(|(path, by_name)| {
					artifact.local == *path || (*by_name && paths::parent(&artifact.local) == *path)
				})
		})
		.collect();
	if selected.is_empty() {
		let selector = match (&options.source_path, &options.target_path) {
			(Some(source), Some(target)) => format!("source path '{source}' and target path '{target}'"),
			(Some(source), None) => format!("source path '{source}'"),
			(None, Some(target)) => format!("target path '{target}'"),
			(None, None) => "any artifacts".to_owned(),
		};
		return Err(Error::Config(format!(
			"source '{}' has no artifact matching {selector}",
			options.source
		)));
	}
	Ok(selected)
}

/// Normalizes a source selector and remembers whether it selected directory contents.
fn normalize_source_selector(source: &str) -> Result<(String, bool)> {
	let contents = source == "*" || source.ends_with("/*");
	let path = source.strip_suffix("/*").unwrap_or(source);
	Ok((paths::normalize_remote(path)?, contents))
}

/// Normalizes a target selector and remembers whether it used the `dir/*` form.
fn normalize_target_selector(target: &str) -> Result<(String, bool)> {
	let unified = target.replace('\\', "/");
	let by_name = unified == "*" || unified.ends_with("/*");
	let path = unified.strip_suffix("/*").unwrap_or(&unified);
	Ok((crate::layout::normalize_local(path)?, by_name))
}

struct InspectionContext<'a> {
	cache_dir: &'a Path,
	url: &'a str,
	resolved_commit: &'a ObjectId,
	repo: Option<GitRepo>,
	ensured_commits: BTreeMap<ObjectId, std::result::Result<(), String>>,
}

impl InspectionContext<'_> {
	fn repo(&mut self, source_name: &str) -> Result<&GitRepo> {
		if self.repo.is_none() {
			ensure_ignored_directory(self.cache_dir)?;
			self.repo = Some(GitRepo::open(
				&self.cache_dir.join(source_name),
				self.url,
				Some(self.resolved_commit),
			)?);
		}
		self.repo.as_ref().ok_or_else(|| {
			Error::from(ToolsError::GitOutput(
				"the source cache was not initialized".to_owned(),
			))
		})
	}

	/// Ensures a commit once per invocation; an unavailable base is reported per artifact.
	fn ensure_commit(&mut self, source_name: &str, commit: &ObjectId) -> Result<()> {
		if let Some(result) = self.ensured_commits.get(commit) {
			return result.clone().map_err(Error::Config);
		}
		let result = self
			.repo(source_name)
			.and_then(|repo| Ok(repo.ensure_commit(commit)?))
			.map_err(|error| error.to_string());
		self.ensured_commits.insert(commit.clone(), result.clone());
		result.map_err(Error::Config)
	}
}

fn inspect_artifact(
	context: &mut InspectionContext<'_>,
	source_name: &str,
	artifact: &Artifact,
	lock: &Lock,
	resolved_commit: &ObjectId,
) -> Result<ArtifactInspection> {
	let key = ArtifactKey::new(source_name, &artifact.remote, &artifact.local);
	let base_commit = lock.artifacts.get(&key).map(|base| base.commit.clone());
	let mut result = ArtifactInspection {
		source_path: artifact.remote.clone(),
		target_path: artifact.local.clone(),
		line: artifact.entry_line,
		base_commit,
		status: ArtifactStatus::Unsynchronized,
		changes: Vec::new(),
	};
	let Some(base) = result.base_commit.clone() else {
		return Ok(result);
	};
	if base == *resolved_commit {
		result.status = ArtifactStatus::UpToDate;
		return Ok(result);
	}
	if let Err(error) = context.ensure_commit(source_name, &base) {
		log::warn!(
			"cannot load the base of '{} -> {}': {error}",
			artifact.remote,
			artifact.local
		);
		result.status = ArtifactStatus::BaseUnavailable;
		return Ok(result);
	}
	context.ensure_commit(source_name, resolved_commit)?;
	let repo = context.repo(source_name)?;
	result.changes = repo.diff_tree(&base, resolved_commit, &artifact.remote)?;
	result.status = if result.changes.is_empty() {
		ArtifactStatus::Unchanged
	} else {
		ArtifactStatus::Outdated
	};
	Ok(result)
}

/// Writes one human-readable line per selected artifact and its changed paths.
pub fn write_text<W: Write>(report: &InspectReport, mut output: W) -> Result<()> {
	writeln!(
		output,
		"{}: {} (locked: {})",
		report.source,
		report.resolved_commit,
		report
			.locked_commit
			.as_ref()
			.map_or("none", ObjectId::as_str)
	)
	.map_err(output_io)?;
	for artifact in &report.artifacts {
		writeln!(
			output,
			"{}\t{} -> {}",
			artifact.status.as_str(),
			artifact.source_path,
			artifact.target_path
		)
		.map_err(output_io)?;
		for change in &artifact.changes {
			writeln!(output, "  {}\t{}", change.status, change.path).map_err(output_io)?;
		}
	}
	Ok(())
}

/// Writes the stable JSON representation for editor integrations and other automation.
pub fn write_json<W: Write>(report: &InspectReport, mut output: W) -> Result<()> {
	write!(output, "{{\n  \"schema_version\": 1,\n  \"source\": ").map_err(output_io)?;
	json_string(&report.source, &mut output)?;
	output
		.write_all(b",\n  \"revision\": ")
		.map_err(output_io)?;
	json_string(&report.revision, &mut output)?;
	output
		.write_all(b",\n  \"resolved_commit\": ")
		.map_err(output_io)?;
	json_string(report.resolved_commit.as_str(), &mut output)?;
	output
		.write_all(b",\n  \"locked_commit\": ")
		.map_err(output_io)?;
	json_optional_id(report.locked_commit.as_ref(), &mut output)?;
	output
		.write_all(b",\n  \"artifacts\": [")
		.map_err(output_io)?;
	for (index, artifact) in report.artifacts.iter().enumerate() {
		if index > 0 {
			output.write_all(b",").map_err(output_io)?;
		}
		write!(output, "\n    {{\n      \"source_path\": ").map_err(output_io)?;
		json_string(&artifact.source_path, &mut output)?;
		output
			.write_all(b",\n      \"target_path\": ")
			.map_err(output_io)?;
		json_string(&artifact.target_path, &mut output)?;
		write!(output, ",\n      \"line\": {}", artifact.line).map_err(output_io)?;
		output
			.write_all(b",\n      \"base_commit\": ")
			.map_err(output_io)?;
		json_optional_id(artifact.base_commit.as_ref(), &mut output)?;
		output
			.write_all(b",\n      \"status\": ")
			.map_err(output_io)?;
		json_string(artifact.status.as_str(), &mut output)?;
		output
			.write_all(b",\n      \"changes\": [")
			.map_err(output_io)?;
		write_changes(&artifact.changes, &mut output)?;
		output.write_all(b"\n    }").map_err(output_io)?;
	}
	if report.artifacts.is_empty() {
		output.write_all(b"]\n}\n").map_err(output_io)
	} else {
		output.write_all(b"\n  ]\n}\n").map_err(output_io)
	}
}

fn write_changes<W: Write>(changes: &[TreeChange], mut output: W) -> Result<()> {
	for (index, change) in changes.iter().enumerate() {
		if index > 0 {
			output.write_all(b",").map_err(output_io)?;
		}
		output
			.write_all(b"\n        {\n          \"path\": ")
			.map_err(output_io)?;
		json_string(&change.path, &mut output)?;
		output
			.write_all(b",\n          \"status\": ")
			.map_err(output_io)?;
		json_string(&change.status, &mut output)?;
		output
			.write_all(b",\n          \"old_mode\": ")
			.map_err(output_io)?;
		json_string(&change.old_mode, &mut output)?;
		output
			.write_all(b",\n          \"new_mode\": ")
			.map_err(output_io)?;
		json_string(&change.new_mode, &mut output)?;
		output
			.write_all(b",\n          \"old_id\": ")
			.map_err(output_io)?;
		json_string(change.old_id.as_str(), &mut output)?;
		output
			.write_all(b",\n          \"new_id\": ")
			.map_err(output_io)?;
		json_string(change.new_id.as_str(), &mut output)?;
		output.write_all(b"\n        }").map_err(output_io)?;
	}
	if !changes.is_empty() {
		output.write_all(b"\n      ").map_err(output_io)?;
	}
	output.write_all(b"]").map_err(output_io)
}

fn json_optional_id<W: Write>(id: Option<&ObjectId>, mut output: W) -> Result<()> {
	match id {
		Some(id) => json_string(id.as_str(), output),
		None => output.write_all(b"null").map_err(output_io),
	}
}

fn output_io(error: io::Error) -> Error {
	Error::from(ToolsError::GitOutput(format!(
		"cannot write the inspection: {error}"
	)))
}

fn json_string<W: Write>(value: &str, mut output: W) -> Result<()> {
	output.write_all(b"\"").map_err(output_io)?;
	for character in value.chars() {
		match character {
			'"' => output.write_all(b"\\\"").map_err(output_io)?,
			'\\' => output.write_all(b"\\\\").map_err(output_io)?,
			'\u{08}' => output.write_all(b"\\b").map_err(output_io)?,
			'\u{0c}' => output.write_all(b"\\f").map_err(output_io)?,
			'\n' => output.write_all(b"\\n").map_err(output_io)?,
			'\r' => output.write_all(b"\\r").map_err(output_io)?,
			'\t' => output.write_all(b"\\t").map_err(output_io)?,
			c if c <= '\u{1f}' => write!(output, "\\u{:04x}", u32::from(c)).map_err(output_io)?,
			c => {
				let mut encoded = [0; 4];
				output
					.write_all(c.encode_utf8(&mut encoded).as_bytes())
					.map_err(output_io)?;
			}
		}
	}
	output.write_all(b"\"").map_err(output_io)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::lock::ArtifactBase;
	use std::fs;
	use std::process::Command;

	struct Fixture {
		#[allow(dead_code, reason = "keeps the fixture directory alive")]
		dir: tempfile::TempDir,
		remote: PathBuf,
		project: PathBuf,
	}

	impl Fixture {
		fn new() -> Self {
			let dir = tempfile::tempdir().unwrap();
			let remote = dir.path().join("remote");
			let project = dir.path().join("project");
			fs::create_dir_all(&remote).unwrap();
			fs::create_dir_all(&project).unwrap();
			git(&remote, &["init", "-q", "-b", "main"]);
			Self {
				dir,
				remote,
				project,
			}
		}

		fn put(&self, path: &str, content: &str) {
			let path = self.remote.join(path);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, content).unwrap();
		}

		fn commit(&self) -> ObjectId {
			git(&self.remote, &["add", "-A"]);
			git(
				&self.remote,
				&["commit", "-q", "--allow-empty", "-m", "inspect"],
			);
			let output = Command::new("git")
				.arg("-C")
				.arg(&self.remote)
				.args(["rev-parse", "HEAD"])
				.output()
				.unwrap();
			assert!(output.status.success());
			ObjectId::parse(&String::from_utf8(output.stdout).unwrap()).unwrap()
		}

		fn configure(&self) {
			let repository = self.remote.to_string_lossy().replace('\\', "/");
			fs::write(
				self.project.join(".gitinter"),
				format!(
					"[source \"up\"]\n repository = \"{repository}\"\n branch = \"main\"\n\n[artifact \"up\"]\n source = \"docs/a.md\"\n source = \"docs/b.md\"\n target = \"vendor/docs/*\"\n mode = mixed\n\n[artifact \"up\"]\n source = \"assets\"\n target = \"vendor/assets\"\n"
				),
			)
			.unwrap();
		}

		fn lock(&self, commit: &ObjectId) {
			let mut lock = Lock::default();
			lock.sources.insert("up".to_owned(), commit.clone());
			lock.artifacts.extend(
				[
					("docs/a.md", "vendor/docs/a.md"),
					("docs/b.md", "vendor/docs/b.md"),
					("assets", "vendor/assets"),
				]
				.map(|(remote, local)| locked_base(commit, remote, local)),
			);
			lock.save(&self.project.join(".gitinter.lock")).unwrap();
		}

		fn inspect(&self, source_path: Option<&str>, target_path: Option<&str>) -> Result<InspectReport> {
			inspect(&InspectOptions {
				config_path: self.project.join(".gitinter"),
				lock_path: self.project.join(".gitinter.lock"),
				source: "up".to_owned(),
				source_path: source_path.map(str::to_owned),
				target_path: target_path.map(str::to_owned),
				cache_dir: None,
			})
		}
	}

	fn locked_base(commit: &ObjectId, remote: &str, local: &str) -> (ArtifactKey, ArtifactBase) {
		(
			ArtifactKey::new("up", remote, local),
			ArtifactBase::at(commit.clone()),
		)
	}

	fn git(dir: &Path, args: &[&str]) {
		let status = Command::new("git")
			.arg("-C")
			.arg(dir)
			.args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
			.args([
				"-c",
				"commit.gpgsign=false",
				"-c",
				"protocol.file.allow=always",
			])
			.args(args)
			.env(
				"GIT_CONFIG_GLOBAL",
				if cfg!(windows) { "NUL" } else { "/dev/null" },
			)
			.env(
				"GIT_CONFIG_SYSTEM",
				if cfg!(windows) { "NUL" } else { "/dev/null" },
			)
			.status()
			.unwrap();
		assert!(status.success(), "git {args:?} failed");
	}

	#[test]
	fn reports_only_the_changed_artifact_subtree() {
		let fx = Fixture::new();
		fx.put("docs/a.md", "a");
		fx.put("docs/b.md", "b");
		fx.put("assets/logo.svg", "svg");
		let old = fx.commit();
		fx.configure();
		fx.lock(&old);
		assert!(
			fx
				.inspect(None, None)
				.unwrap()
				.artifacts
				.iter()
				.all(|artifact| { artifact.status == ArtifactStatus::UpToDate && artifact.changes.is_empty() })
		);
		assert!(!fx.project.join(".git-inter/cache/up").exists());

		fx.put("docs/a.md", "changed");
		let new = fx.commit();
		let report = fx.inspect(None, None).unwrap();
		assert_eq!(report.resolved_commit, new);
		assert_eq!(report.locked_commit, Some(old));
		let statuses: Vec<_> = report
			.artifacts
			.iter()
			.map(|artifact| artifact.status)
			.collect();
		assert_eq!(
			statuses,
			[
				ArtifactStatus::Outdated,
				ArtifactStatus::Unchanged,
				ArtifactStatus::Unchanged
			]
		);
		assert_eq!(report.artifacts.first().unwrap().changes.len(), 1);
		assert_eq!(
			report
				.artifacts
				.first()
				.unwrap()
				.changes
				.first()
				.unwrap()
				.path,
			"docs/a.md"
		);
	}

	#[test]
	fn selects_normalized_source_and_target_paths() {
		let fx = Fixture::new();
		fx.put("docs/a.md", "a");
		fx.put("docs/b.md", "b");
		fx.put("assets/logo.svg", "svg");
		let commit = fx.commit();
		fx.configure();
		fx.lock(&commit);
		let source = fx.inspect(Some("./docs/a.md"), None).unwrap();
		assert_eq!(source.artifacts.len(), 1);
		assert_eq!(
			source.artifacts.first().unwrap().target_path,
			"vendor/docs/a.md"
		);
		let target = fx.inspect(None, Some("vendor/docs/a.md")).unwrap();
		assert_eq!(target.artifacts.len(), 1);
		assert_eq!(target.artifacts.first().unwrap().source_path, "docs/a.md");
		let section = fx.inspect(None, Some("vendor/docs/*")).unwrap();
		assert_eq!(section.artifacts.len(), 2);
		assert!(fx.inspect(Some("missing"), None).is_err());
	}

	#[test]
	fn reports_unsynchronized_artifacts_without_opening_the_cache() {
		let fx = Fixture::new();
		fx.put("docs/a.md", "a");
		fx.commit();
		fx.configure();
		let report = fx.inspect(None, None).unwrap();
		assert!(report.artifacts.iter().all(|artifact| {
			artifact.status == ArtifactStatus::Unsynchronized && artifact.base_commit.is_none()
		}));
		assert!(!fx.project.join(".git-inter/cache/up").exists());
	}

	#[test]
	fn source_wildcards_select_only_content_mappings() {
		let fx = Fixture::new();
		fx.put("docs/a.md", "a");
		fx.put("docs/b.md", "b");
		fx.put("assets/logo.svg", "svg");
		let commit = fx.commit();
		fx.configure();
		fx.lock(&commit);
		assert_eq!(
			fx.inspect(Some("docs/a.md"), None).unwrap().artifacts.len(),
			1
		);
		assert!(fx.inspect(Some("docs/a.md/*"), None).is_err());
	}

	#[test]
	fn content_wildcards_select_the_matching_mapping() {
		let fx = Fixture::new();
		fx.put("docs/a.md", "a");
		fx.put("docs/b.md", "b");
		fx.put("assets/logo.svg", "svg");
		let commit = fx.commit();
		let repository = fx.remote.to_string_lossy().replace('\\', "/");
		fs::write(
			fx.project.join(".gitinter"),
			format!("[source \"up\"]\n repository = \"{repository}\"\n branch = \"main\"\n\n[artifact \"up\"]\n source = \"assets/*\"\n target = \"vendor/assets\"\n"),
		)
		.unwrap();
		let mut lock = Lock::default();
		lock.sources.insert("up".to_owned(), commit.clone());
		lock.artifacts.insert(
			ArtifactKey::new("up", "assets", "vendor/assets"),
			ArtifactBase::at(commit),
		);
		lock.save(&fx.project.join(".gitinter.lock")).unwrap();
		assert_eq!(
			fx.inspect(Some("assets/*"), None).unwrap().artifacts.len(),
			1
		);
		assert_eq!(fx.inspect(Some("assets"), None).unwrap().artifacts.len(), 1);
	}

	#[test]
	fn reports_an_unavailable_base_without_failing_other_artifacts() {
		let fx = Fixture::new();
		fx.put("docs/a.md", "a");
		fx.put("docs/b.md", "b");
		fx.put("assets/logo.svg", "svg");
		let old = fx.commit();
		fx.put("docs/a.md", "changed");
		fx.commit();
		fx.configure();
		fx.lock(&old);
		let missing = ObjectId::parse("1111111111111111111111111111111111111111").unwrap();
		let mut lock = Lock::load(&fx.project.join(".gitinter.lock")).unwrap();
		lock.artifacts.insert(
			ArtifactKey::new("up", "docs/a.md", "vendor/docs/a.md"),
			ArtifactBase::at(missing),
		);
		lock.save(&fx.project.join(".gitinter.lock")).unwrap();

		let report = fx.inspect(None, None).unwrap();
		assert_eq!(
			report.artifacts.first().unwrap().status,
			ArtifactStatus::BaseUnavailable
		);
		assert_eq!(
			report.artifacts.get(1).unwrap().status,
			ArtifactStatus::Unchanged
		);
		assert_eq!(
			report.artifacts.get(2).unwrap().status,
			ArtifactStatus::Unchanged
		);
	}

	#[test]
	fn serializes_inspection_status_and_changes_as_json() {
		let id = ObjectId::parse("78981922613b2afb6025042ff6bd878ac1994e85").unwrap();
		let zero = ObjectId::parse("0000000000000000000000000000000000000000").unwrap();
		let report = InspectReport {
			source: "up".to_owned(),
			revision: "main".to_owned(),
			resolved_commit: id.clone(),
			locked_commit: None,
			artifacts: vec![ArtifactInspection {
				source_path: "docs/a.md".to_owned(),
				target_path: "vendor/docs/a.md".to_owned(),
				line: 8,
				base_commit: Some(zero.clone()),
				status: ArtifactStatus::Outdated,
				changes: vec![TreeChange {
					path: "docs/a.md".to_owned(),
					status: "M".to_owned(),
					old_mode: "100644".to_owned(),
					new_mode: "100755".to_owned(),
					old_id: zero,
					new_id: id,
				}],
			}],
		};
		let mut output = Vec::new();
		write_json(&report, &mut output).unwrap();
		let text = String::from_utf8(output).unwrap();
		assert!(text.contains("\"schema_version\": 1"));
		assert!(text.contains("\"resolved_commit\":"));
		assert!(text.contains("\"locked_commit\": null"));
		assert!(text.contains("\"status\": \"outdated\""));
		assert!(text.contains("\"new_mode\": \"100755\""));
		assert!(text.contains("\"line\": 8"));
	}
}
