//! Editing of the configuration file: adding and removing sources and artifacts.
//!
//! The file is edited textually, so comments and formatting that the user wrote stay intact.
//! Every result is parsed and validated again before it replaces the original file.
//!
//! Every edit holds the project-wide lock of a synchronization and first recovers an
//! interrupted run, so edits can neither race with a sync nor with each other. Edits that change
//! the configuration *and* the lock file go through the recovery journal and are all or nothing.

use std::fs;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config::{Config, resolve_mapping};
use crate::error::{Error, Result};
use crate::layout::STATE;
use crate::lock::{ArtifactKey, Lock};
use git_tools_core::gitconfig::{self, Section};
use git_tools_core::journal::{ActiveJournal, Journal, RunLock};
use git_tools_core::object::ObjectId;
use git_tools_core::workspace::{create_temporary_file, replace_file, resolve_path};

/// Arguments of `source` without `--remove`.
#[derive(Debug, Clone, Copy)]
pub struct SourceRequest<'a> {
	pub name: &'a str,
	pub repository: &'a str,
	pub branch: Option<&'a str>,
	pub commit: Option<&'a str>,
}

/// Arguments of `artifact` without `--remove` or `--add-source`.
#[derive(Debug, Clone, Copy)]
pub struct ArtifactRequest<'a> {
	pub source_name: &'a str,
	/// Path of a file or directory inside the repository; may end in `*`.
	pub source_path: &'a str,
	/// Destination inside the project; may end in `*`.
	pub target_path: &'a str,
	/// Declare the artifact as `mode = mixed`, so that its target may be shared.
	pub mixed: bool,
}

/// Arguments for creating an artifact with several source entries.
#[derive(Debug, Clone, Copy)]
pub struct ArtifactSourcesRequest<'a> {
	pub source_name: &'a str,
	/// Paths of files or directories inside the repository; may end in `*`.
	pub source_paths: &'a [&'a str],
	/// Destination inside the project; may end in `*`.
	pub target_path: &'a str,
	/// Declare the artifact as `mode = mixed`, so that its target may be shared.
	pub mixed: bool,
}

/// Arguments of `artifact --add-source`.
#[derive(Debug, Clone, Copy)]
pub struct AddArtifactSourceRequest<'a> {
	pub source_name: &'a str,
	/// New path to insert into an existing artifact.
	pub source_path: &'a str,
	/// Existing source path after which the new path is inserted.
	pub anchor_source_path: &'a str,
	/// Target of the anchor, needed when its source path is not unique.
	pub anchor_target_path: Option<&'a str>,
}

/// What `source --remove` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveSourceOutcome {
	pub artifacts_removed: usize,
}

/// An editing session: resolved paths and the project-wide lock.
struct Session {
	config_path: PathBuf,
	lock_path: PathBuf,
	root: PathBuf,
	_guard: RunLock,
}

impl Session {
	fn open(config_path: &Path, lock_path: &Path) -> Result<Self> {
		let config_path = resolve_path(config_path)?;
		let lock_path = resolve_path(lock_path)?;
		let root = config_path
			.parent()
			.ok_or_else(|| Error::io(&config_path)(io::ErrorKind::NotFound.into()))?
			.to_path_buf();
		if !root.is_dir() {
			return Err(Error::io(&root)(io::ErrorKind::NotFound.into()));
		}
		let guard = RunLock::acquire(&root, STATE)?;
		Journal::recover_interrupted(&root, STATE, &lock_path)?;
		Ok(Self {
			config_path,
			lock_path,
			root,
			_guard: guard,
		})
	}

	fn read_config(&self) -> Result<String> {
		fs::read_to_string(&self.config_path).map_err(Error::io(&self.config_path))
	}

	/// Replaces the configuration and the lock file as one unit: either both change or neither.
	fn write_config_and_lock(&self, text: &str, lock: &Lock) -> Result<()> {
		let name = self
			.config_path
			.file_name()
			.and_then(|name| name.to_str())
			.ok_or_else(|| Error::Config("the configuration file name is not valid UTF-8".to_owned()))?;
		let journal = Journal::begin(&self.root, STATE, &self.lock_path)?;
		journal.save_project_path(name)?;
		journal.save_lock()?;
		let journal = journal.activate()?;
		let written = write_atomic(&self.config_path, text).and_then(|()| lock.save(&self.lock_path));
		match written {
			Ok(()) => Ok(journal.commit()?),
			Err(error) => Err(abort_keeping(journal, error)),
		}
	}
}

/// Rolls the journal back and hands the original failure on; a failed rollback is only logged.
fn abort_keeping(journal: ActiveJournal, error: Error) -> Error {
	if let Err(rollback_error) = journal.abort() {
		log::error!("rollback failed: {rollback_error}; run sync again to recover");
	}
	error
}

/// Adds a named source to the configuration.
pub fn add_source(config_path: &Path, lock_path: &Path, request: &SourceRequest<'_>) -> Result<()> {
	let session = Session::open(config_path, lock_path)?;
	let config_path = session.config_path.as_path();
	let text = read_or_empty(config_path)?;
	let config = Config::parse(&text, config_path)?;
	if config.sources.contains_key(request.name) {
		return Err(Error::Config(format!(
			"source '{}' is already defined",
			request.name
		)));
	}

	let repository = request.repository.trim();
	let branch = non_empty(request.branch);
	let commit = non_empty(request.commit).map(ObjectId::parse).transpose()?;
	let mut entries = vec![("repository", repository)];
	if let Some(branch) = branch {
		entries.push(("branch", branch));
	}
	if let Some(commit) = &commit {
		entries.push(("commit", commit.as_str()));
	}

	let mut block = String::new();
	gitconfig::write_section(&mut block, "source", Some(request.name), &entries);
	let updated = append_section(&text, &block);
	Config::parse(&updated, config_path)?;
	write_atomic(config_path, &updated)
}

/// Adds an artifact that references an existing source.
pub fn add_artifact(
	config_path: &Path,
	lock_path: &Path,
	request: &ArtifactRequest<'_>,
) -> Result<()> {
	add_artifact_sources(
		config_path,
		lock_path,
		&ArtifactSourcesRequest {
			source_name: request.source_name,
			source_paths: &[request.source_path],
			target_path: request.target_path,
			mixed: request.mixed,
		},
	)
}

/// Adds one artifact with one or more source entries that share a target.
pub fn add_artifact_sources(
	config_path: &Path,
	lock_path: &Path,
	request: &ArtifactSourcesRequest<'_>,
) -> Result<()> {
	let session = Session::open(config_path, lock_path)?;
	let config_path = session.config_path.as_path();
	let text = session.read_config()?;
	let config = Config::parse(&text, config_path)?;
	if !config.sources.contains_key(request.source_name) {
		return Err(Error::Config(format!(
			"source '{}' is not defined; add it with `git-inter source` first",
			request.source_name
		)));
	}

	if request.source_paths.is_empty() {
		return Err(Error::Config(
			"an artifact needs at least one source path".to_owned(),
		));
	}
	let mut entries = Vec::with_capacity(request.source_paths.len() + 2);
	for &source_path in request.source_paths {
		entries.push(("source", source_path));
	}
	entries.push(("target", request.target_path));
	if request.mixed {
		entries.push(("mode", "mixed"));
	}
	let mut block = String::new();
	gitconfig::write_section(&mut block, "artifact", Some(request.source_name), &entries);
	let updated = append_section(&text, &block);
	Config::parse(&updated, config_path)?;
	write_atomic(config_path, &updated)
}

/// Adds a source entry immediately after an existing source entry in an artifact section.
///
/// The source path alone identifies the anchor when it is unique for the named source. If it
/// occurs in more than one artifact, the target path is required to select one of them.
pub fn add_artifact_source(
	config_path: &Path,
	lock_path: &Path,
	request: &AddArtifactSourceRequest<'_>,
) -> Result<()> {
	let session = Session::open(config_path, lock_path)?;
	let config_path = session.config_path.as_path();
	let text = session.read_config()?;
	let config = Config::parse(&text, config_path)?;
	if !config.sources.contains_key(request.source_name) {
		return Err(Error::Config(format!(
			"source '{}' is not defined; add it with `git-inter source` first",
			request.source_name
		)));
	}

	let anchor_identity = source_identity(request.anchor_source_path)?;
	let anchor_mapping = request
		.anchor_target_path
		.map(|target| resolve_mapping(request.anchor_source_path, target))
		.transpose()?;
	let sections = gitconfig::parse(&text, config_path)?;
	let mut matches = Vec::new();

	for section in sections.iter().filter(|section| {
		section.name == "artifact" && section.subsection.as_deref() == Some(request.source_name)
	}) {
		let Some(target) = section.entries.iter().find(|entry| entry.key == "target") else {
			continue;
		};
		matches.extend(matching_source_lines(
			section,
			&target.value,
			&anchor_identity,
			anchor_mapping.as_ref(),
		)?);
	}

	let anchor_line = match matches.as_slice() {
		[] => {
			let target = request
				.anchor_target_path
				.map_or_else(String::new, |target| format!(" and target path '{target}'"));
			return Err(Error::Config(format!(
				"no artifact of source '{}' matches source path '{}'{target}",
				request.source_name, request.anchor_source_path
			)));
		}
		[line] => *line,
		_ if request.anchor_target_path.is_none() => {
			return Err(Error::Config(format!(
				"source path '{}' occurs more than once in source '{}'; specify the existing artifact's target path",
				request.anchor_source_path, request.source_name
			)));
		}
		_ => {
			return Err(Error::Config(format!(
				"source path '{}' and target path '{}' do not identify one source entry in source '{}'",
				request.anchor_source_path,
				request.anchor_target_path.unwrap_or_default(),
				request.source_name
			)));
		}
	};

	let updated = insert_source_after(&text, anchor_line, request.source_path)?;
	Config::parse(&updated, config_path)?;
	write_atomic(config_path, &updated)
}

/// Finds source entries in one section that match the normalized anchor and optional mapping.
fn matching_source_lines(
	section: &Section,
	target: &str,
	anchor_identity: &(String, bool),
	anchor_mapping: Option<&(String, String)>,
) -> Result<Vec<usize>> {
	let mut matches = Vec::new();
	for entry in section.entries.iter().filter(|entry| entry.key == "source") {
		if source_identity(&entry.value)? != *anchor_identity {
			continue;
		}
		let candidate_mapping = anchor_mapping
			.map(|_| resolve_mapping(&entry.value, target))
			.transpose()?;
		if candidate_mapping.as_ref() != anchor_mapping {
			continue;
		}
		matches.push(entry.line);
	}
	Ok(matches)
}

/// Returns the normalized repository path and whether the source selects its contents.
fn source_identity(source: &str) -> Result<(String, bool)> {
	let contents = source == "*" || source.ends_with("/*");
	let (remote, _) = resolve_mapping(source, "")?;
	Ok((remote, contents))
}

/// Inserts a serialized source entry after a 1-based line number, retaining its indentation.
fn insert_source_after(text: &str, line: usize, source_path: &str) -> Result<String> {
	let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
	let anchor = lines
		.get(line.saturating_sub(1))
		.ok_or_else(|| Error::Config("the source anchor line is outside the configuration".to_owned()))?;
	let indentation: String = anchor
		.chars()
		.take_while(|character| matches!(character, ' ' | '\t'))
		.collect();
	let newline = if anchor.ends_with("\r\n") {
		"\r\n"
	} else {
		"\n"
	};
	let mut entry = String::new();
	gitconfig::write_entry(&mut entry, "source", source_path);
	let entry = format!("{indentation}{entry}{newline}");
	if let Some(anchor) = lines.get_mut(line.saturating_sub(1))
		&& !anchor.ends_with('\n')
	{
		anchor.push_str(newline);
	}
	lines.insert(line, entry);
	Ok(lines.concat())
}

/// Removes the artifact mapping that the source name and both paths describe, exactly after
/// normalization and wildcard expansion. When the section has other `source` entries only the
/// matching one is removed. The source and files that were already synchronized stay untouched.
pub fn remove_artifact(
	config_path: &Path,
	lock_path: &Path,
	source_name: &str,
	source_path: &str,
	target_path: &str,
) -> Result<()> {
	let session = Session::open(config_path, lock_path)?;
	let config_path = session.config_path.as_path();
	let text = session.read_config()?;
	let config = Config::parse(&text, config_path)?;
	let (remote, local) = resolve_mapping(source_path, target_path)?;

	let artifact = config
		.artifacts
		.iter()
		.find(|artifact| {
			artifact.source == source_name && artifact.remote == remote && artifact.local == local
		})
		.ok_or_else(|| {
			Error::Config(format!(
				"no artifact matches source '{source_name}', source path '{source_path}' and target '{target_path}'"
			))
		})?;

	let siblings = config
		.artifacts
		.iter()
		.filter(|other| other.line == artifact.line)
		.count();
	let updated = if siblings > 1 {
		delete_lines(&text, &[artifact.entry_line])
	} else {
		let sections = gitconfig::parse(&text, config_path)?;
		let doomed: Vec<&Section> = sections
			.iter()
			.filter(|section| section.line == artifact.line)
			.collect();
		delete_sections(&text, &doomed)
	};
	Config::parse(&updated, config_path)?;

	// The base of a removed artifact is forgotten, so that adding it again starts clean.
	let mut lock = Lock::load(&session.lock_path)?;
	lock
		.artifacts
		.remove(&ArtifactKey::new(source_name, &remote, &local));
	session.write_config_and_lock(&updated, &lock)
}

/// Removes a source, all its artifacts and its lock entries. Synchronized files stay untouched.
pub fn remove_source(
	config_path: &Path,
	lock_path: &Path,
	source_name: &str,
) -> Result<RemoveSourceOutcome> {
	let session = Session::open(config_path, lock_path)?;
	let config_path = session.config_path.as_path();
	let text = session.read_config()?;
	let config = Config::parse(&text, config_path)?;
	if !config.sources.contains_key(source_name) {
		return Err(Error::Config(format!(
			"source '{source_name}' is not defined"
		)));
	}
	let artifacts_removed = config.artifacts_of(source_name).count();

	let sections = gitconfig::parse(&text, config_path)?;
	let doomed: Vec<&Section> = sections
		.iter()
		.filter(|section| {
			section.subsection.as_deref() == Some(source_name)
				&& matches!(section.name.as_str(), "source" | "artifact")
		})
		.collect();
	let updated = delete_sections(&text, &doomed);
	Config::parse(&updated, config_path)?;

	// The lock is read before anything is written, so that a broken lock changes nothing.
	let mut lock = Lock::load(&session.lock_path)?;
	lock.sources.remove(source_name);
	lock.artifacts.retain(|key, _| key.source != source_name);
	session.write_config_and_lock(&updated, &lock)?;
	Ok(RemoveSourceOutcome { artifacts_removed })
}

/// Removes single lines (1-based) of the text.
fn delete_lines(text: &str, lines: &[usize]) -> String {
	text
		.split_inclusive('\n')
		.enumerate()
		.filter(|(index, _)| !lines.contains(&(index + 1)))
		.map(|(_, line)| line)
		.collect()
}

fn append_section(text: &str, section: &str) -> String {
	let mut updated = text.trim_end().to_owned();
	if !updated.is_empty() {
		updated.push_str("\n\n");
	}
	updated.push_str(section);
	updated
}

fn non_empty(value: Option<&str>) -> Option<&str> {
	value.map(str::trim).filter(|value| !value.is_empty())
}

/// Removes the header and entry lines of the given sections, plus one blank line after each.
fn delete_sections(text: &str, sections: &[&Section]) -> String {
	let lines: Vec<&str> = text.split_inclusive('\n').collect();
	let mut deleted = vec![false; lines.len()];

	for section in sections {
		let last = section
			.entries
			.last()
			.map_or(section.line, |entry| entry.line);
		deleted
			.iter_mut()
			.take(last)
			.skip(section.line.saturating_sub(1))
			.for_each(|flag| *flag = true);
		if lines.get(last).is_some_and(|next| next.trim().is_empty())
			&& let Some(flag) = deleted.get_mut(last)
		{
			*flag = true;
		}
	}

	lines
		.iter()
		.zip(&deleted)
		.filter(|(_, deleted)| !**deleted)
		.map(|(line, _)| *line)
		.collect()
}

fn read_or_empty(path: &Path) -> Result<String> {
	match fs::read_to_string(path) {
		Ok(text) => Ok(text),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
		Err(error) => Err(Error::io(path)(error)),
	}
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
	let mut content = text.trim_end().to_owned();
	content.push('\n');
	let permissions = fs::metadata(path)
		.ok()
		.map(|metadata| metadata.permissions());
	let (temporary, mut file) = create_temporary_file(path)?;
	file
		.write_all(content.as_bytes())
		.map_err(Error::io(&temporary))?;
	file.sync_all().map_err(Error::io(&temporary))?;
	drop(file);
	if let Some(permissions) = permissions {
		fs::set_permissions(&temporary, permissions).map_err(Error::io(&temporary))?;
	}
	Ok(replace_file(&temporary, path)?)
}

#[cfg(test)]
mod tests {
	use super::*;
	use git_tools_core::error::Error as ToolsError;
	use std::path::PathBuf;

	const COMMIT: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

	struct Fixture {
		dir: tempfile::TempDir,
	}

	impl Fixture {
		fn new() -> Self {
			Self {
				dir: tempfile::tempdir().unwrap(),
			}
		}

		fn config(&self) -> PathBuf {
			self.dir.path().join(".gitinter")
		}

		fn lock(&self) -> PathBuf {
			self.dir.path().join(".gitinter.lock")
		}

		fn text(&self) -> String {
			fs::read_to_string(self.config()).unwrap()
		}

		fn source(
			&self,
			name: &str,
			repository: &str,
			branch: Option<&str>,
			commit: Option<&str>,
		) -> Result<()> {
			add_source(
				&self.config(),
				&self.lock(),
				&SourceRequest {
					name,
					repository,
					branch,
					commit,
				},
			)
		}

		fn artifact(&self, source_name: &str, source: &str, target: &str) -> Result<()> {
			add_artifact(
				&self.config(),
				&self.lock(),
				&ArtifactRequest {
					source_name,
					source_path: source,
					target_path: target,
					mixed: false,
				},
			)
		}
	}

	#[test]
	fn creates_a_source_and_an_artifact() {
		let fx = Fixture::new();
		fx
			.source(
				"Core",
				"https://github.com/Lampadion/Core.git",
				Some("main"),
				None,
			)
			.unwrap();
		fx.artifact("Core", "assets/ui", "assets/ui").unwrap();

		let config = Config::load(&fx.config()).unwrap();
		assert_eq!(
			config.sources.get("Core").unwrap().branch.as_deref(),
			Some("main")
		);
		assert_eq!(config.artifacts.len(), 1);
		assert_eq!(config.artifacts.first().unwrap().remote, "assets/ui");
	}

	#[test]
	fn creates_an_artifact_with_several_sources() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		add_artifact_sources(
			&fx.config(),
			&fx.lock(),
			&ArtifactSourcesRequest {
				source_name: "Core",
				source_paths: &["instructions/rust/*", "instructions/global.md", "LICENSE"],
				target_path: ".github/*",
				mixed: true,
			},
		)
		.unwrap();

		let text = fx.text();
		let artifact = text.split("[artifact \"Core\"]").nth(1).unwrap();
		let sources: Vec<_> = artifact
			.lines()
			.filter(|line| line.trim_start().starts_with("source ="))
			.collect();
		assert_eq!(sources.len(), 3);
		assert!(sources.first().unwrap().contains("instructions/rust/*"));
		assert!(sources.get(1).unwrap().contains("instructions/global.md"));
		assert!(sources.get(2).unwrap().contains("LICENSE"));
		assert_eq!(Config::load(&fx.config()).unwrap().artifacts.len(), 3);
	}

	#[test]
	fn adding_an_artifact_keeps_source_comments() {
		let fx = Fixture::new();
		fs::write(
            fx.config(),
            "# my comment\n[source \"Core\"]\n  repository = \"https://x/Core\"   # trailing\n  branch = main\n",
        )
        .unwrap();

		fx.artifact("Core", "a.txt", "out/a.txt").unwrap();

		let text = fx.text();
		assert!(text.starts_with("# my comment\n[source \"Core\"]"));
		assert!(text.contains("# trailing"));
		assert_eq!(Config::load(&fx.config()).unwrap().artifacts.len(), 1);
	}

	#[cfg(unix)]
	#[test]
	fn adding_a_source_replaces_a_symlink_without_touching_its_target() {
		let fx = Fixture::new();
		let target = fx.dir.path().join("outside");
		let original = "[source \"Old\"]\n  repository = \"https://x/Old\"\n";
		fs::write(&target, original).unwrap();
		std::os::unix::fs::symlink(&target, fx.config()).unwrap();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		assert_eq!(fs::read_to_string(&target).unwrap(), original);
		let config = Config::load(&fx.config()).unwrap();
		assert!(config.sources.contains_key("Core") && config.sources.contains_key("Old"));
		assert!(!fs::symlink_metadata(fx.config()).unwrap().is_symlink());
	}

	#[test]
	fn rejects_duplicate_sources_and_unknown_artifact_sources() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		let before = fx.text();

		assert!(fx.source("Core", "https://x/Other", None, None).is_err());
		assert!(fx.artifact("Other", "a", "one").is_err());
		assert_eq!(fx.text(), before);
	}

	#[test]
	fn rejects_invalid_input_without_touching_the_file() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		fx.artifact("Core", "a", "one").unwrap();
		let before = fx.text();

		assert!(fx.artifact("Core", "b", "one/inner").is_err());
		assert!(fx.artifact("Core", "b", "../escape").is_err());
		assert!(
			fx
				.source("Other", "https://x/Other", None, Some("abc"))
				.is_err()
		);
		assert!(
			fx
				.source("Other", "https://x/Other", Some("--bad"), None)
				.is_err()
		);
		assert_eq!(fx.text(), before);
	}

	#[test]
	fn empty_branch_and_commit_count_as_omitted() {
		let fx = Fixture::new();
		fx
			.source("Core", "https://x/Core", Some(""), Some(" "))
			.unwrap();
		let config = Config::load(&fx.config()).unwrap();
		let source = config.sources.get("Core").unwrap();
		assert!(source.branch.is_none());
		assert!(source.commit.is_none());
	}

	#[test]
	fn stores_the_commit() {
		let fx = Fixture::new();
		fx
			.source("Core", "https://x/Core", Some("main"), Some(COMMIT))
			.unwrap();
		let config = Config::load(&fx.config()).unwrap();
		assert_eq!(
			config
				.sources
				.get("Core")
				.unwrap()
				.commit
				.as_ref()
				.unwrap()
				.as_str(),
			COMMIT
		);
	}

	#[test]
	fn removes_one_artifact_and_keeps_its_source_and_the_rest() {
		let fx = Fixture::new();
		fs::write(
            fx.config(),
            "# header\n[source \"Core\"]\n  repository = r\n\n[artifact \"Core\"]\n  source = a\n  target = one\n\n# about two\n[artifact \"Core\"]\n  source = b\n  target = two   # keep me\n",
        )
        .unwrap();

		remove_artifact(&fx.config(), &fx.lock(), "Core", "/a/", "./one/").unwrap();

		let text = fx.text();
		assert!(text.contains("# header"));
		assert!(text.contains("# about two"));
		assert!(text.contains("# keep me"));
		assert!(!text.contains("target = one"));
		let config = Config::load(&fx.config()).unwrap();
		assert!(config.sources.contains_key("Core"));
		assert_eq!(config.artifacts.len(), 1);
		assert_eq!(config.artifacts.first().unwrap().local, "two");
	}

	#[test]
	fn removing_a_source_drops_its_artifacts_and_lock_entry() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		fx.source("Other", "https://y/Other", None, None).unwrap();
		fx.artifact("Core", "a", "one").unwrap();
		fx.artifact("Core", "b", "two").unwrap();
		fx.artifact("Other", "c", "three").unwrap();
		let mut lock = Lock::default();
		lock
			.sources
			.insert("Core".to_owned(), ObjectId::parse(COMMIT).unwrap());
		lock
			.sources
			.insert("Other".to_owned(), ObjectId::parse(COMMIT).unwrap());
		lock.save(&fx.lock()).unwrap();

		let outcome = remove_source(&fx.config(), &fx.lock(), "Core").unwrap();

		assert_eq!(outcome.artifacts_removed, 2);
		let config = Config::load(&fx.config()).unwrap();
		assert!(!config.sources.contains_key("Core"));
		assert!(config.sources.contains_key("Other"));
		assert_eq!(config.artifacts.len(), 1);
		assert_eq!(config.artifacts.first().unwrap().source, "Other");
		let lock = Lock::load(&fx.lock()).unwrap();
		assert!(!lock.sources.contains_key("Core"));
		assert!(lock.sources.contains_key("Other"));
	}

	#[test]
	fn source_removal_validates_lock_before_changing_config() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		fx.artifact("Core", "a", "one").unwrap();
		let before = fx.text();
		fs::write(fx.lock(), "not a valid lock").unwrap();
		assert!(remove_source(&fx.config(), &fx.lock(), "Core").is_err());
		assert_eq!(fx.text(), before);
	}

	#[test]
	fn removing_an_unknown_source_or_mismatched_artifact_fails() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		fx.artifact("Core", "a", "one").unwrap();
		let before = fx.text();

		assert!(matches!(
			remove_source(&fx.config(), &fx.lock(), "Other"),
			Err(Error::Config(_))
		));
		assert!(matches!(
			remove_artifact(&fx.config(), &fx.lock(), "Core", "a", "other"),
			Err(Error::Config(_))
		));
		assert_eq!(fx.text(), before);
	}

	#[test]
	fn adds_a_mixed_artifact_with_wildcards() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		add_artifact(
			&fx.config(),
			&fx.lock(),
			&ArtifactRequest {
				source_name: "Core",
				source_path: "rules/*",
				target_path: ".github/rules/*",
				mixed: true,
			},
		)
		.unwrap();
		let config = Config::load(&fx.config()).unwrap();
		let artifact = config.artifacts.first().unwrap();
		assert_eq!(
			(
				artifact.remote.as_str(),
				artifact.local.as_str(),
				artifact.mixed
			),
			("rules", ".github/rules", true)
		);
		assert!(fx.text().contains("rules/*"));
	}

	#[test]
	fn removing_one_source_entry_keeps_the_others() {
		let fx = Fixture::new();
		fs::write(
			fx.config(),
			"[source \"S\"]\n repository = r\n\n[artifact \"S\"]\n source = a.md\n source = b.md\n source = c/d.md\n target = out/*\n mode = mixed\n",
		)
		.unwrap();
		remove_artifact(&fx.config(), &fx.lock(), "S", "c/d.md", "out/*").unwrap();
		let text = fx.text();
		assert!(!text.contains("c/d.md"));
		assert!(text.contains("source = a.md") && text.contains("source = b.md"));
		assert_eq!(Config::load(&fx.config()).unwrap().artifacts.len(), 2);

		remove_artifact(&fx.config(), &fx.lock(), "S", "a.md", "out/*").unwrap();
		remove_artifact(&fx.config(), &fx.lock(), "S", "b.md", "out/b.md").unwrap();
		let config = Config::load(&fx.config()).unwrap();
		assert!(config.artifacts.is_empty());
		assert!(!fx.text().contains("[artifact"));
	}

	#[test]
	fn adds_a_source_after_a_unique_anchor() {
		let fx = Fixture::new();
		fs::write(
			fx.config(),
			"[source \"S\"]\n repository = r\n\n[artifact \"S\"]\n\tsource = a.md # keep\n\tsource = c.md\n\ttarget = out/*\n\tmode = mixed\n",
		)
		.unwrap();
		add_artifact_source(
			&fx.config(),
			&fx.lock(),
			&AddArtifactSourceRequest {
				source_name: "S",
				source_path: "b # 1.md",
				anchor_source_path: "/a.md/",
				anchor_target_path: None,
			},
		)
		.unwrap();

		let text = fx.text();
		assert!(text.contains("\tsource = a.md # keep\n\tsource = \"b # 1.md\"\n\tsource = c.md"));
		let config = Config::load(&fx.config()).unwrap();
		let remotes: Vec<_> = config
			.artifacts
			.iter()
			.map(|artifact| artifact.remote.as_str())
			.collect();
		assert_eq!(remotes, ["a.md", "b # 1.md", "c.md"]);
	}

	#[test]
	fn source_anchor_requires_a_target_when_it_is_ambiguous() {
		let fx = Fixture::new();
		fs::write(
			fx.config(),
			"[source \"S\"]\n repository = r\n\n[artifact \"S\"]\n source = a.md\n target = first/*\n mode = mixed\n\n[artifact \"S\"]\n source = a.md\n target = second/*\n mode = mixed\n",
		)
		.unwrap();
		let before = fx.text();
		let request = AddArtifactSourceRequest {
			source_name: "S",
			source_path: "b.md",
			anchor_source_path: "a.md",
			anchor_target_path: None,
		};
		let error = add_artifact_source(&fx.config(), &fx.lock(), &request).unwrap_err();
		assert!(
			error
				.to_string()
				.contains("specify the existing artifact's target path")
		);
		assert_eq!(fx.text(), before);

		add_artifact_source(
			&fx.config(),
			&fx.lock(),
			&AddArtifactSourceRequest {
				anchor_target_path: Some("second/*"),
				..request
			},
		)
		.unwrap();
		let text = fx.text();
		assert!(text.contains("source = a.md\n source = \"b.md\"\n target = second/*"));
		assert!(!text.contains("source = a.md\n source = \"b.md\"\n target = first/*"));
	}

	#[test]
	fn source_anchor_distinguishes_wildcards_and_rejects_invalid_additions() {
		let fx = Fixture::new();
		fs::write(
			fx.config(),
			"[source \"S\"]\n repository = r\n\n[artifact \"S\"]\n source = a/*\n source = b.md\n target = out/*\n mode = mixed\n",
		)
		.unwrap();
		let before = fx.text();
		let missing = AddArtifactSourceRequest {
			source_name: "S",
			source_path: "c.md",
			anchor_source_path: "a",
			anchor_target_path: None,
		};
		assert!(add_artifact_source(&fx.config(), &fx.lock(), &missing).is_err());
		assert_eq!(fx.text(), before);

		let invalid = AddArtifactSourceRequest {
			source_path: "../escape",
			anchor_source_path: "a/*",
			..missing
		};
		assert!(add_artifact_source(&fx.config(), &fx.lock(), &invalid).is_err());
		assert_eq!(fx.text(), before);
	}

	#[test]
	fn edits_do_not_run_beside_a_synchronization() {
		let fx = Fixture::new();
		fs::create_dir_all(fx.dir.path().join(".git-inter")).unwrap();
		fs::write(fx.dir.path().join(".git-inter/run.lock"), "4242\n").unwrap();
		assert!(matches!(
			fx.source("Core", "https://x/Core", None, None),
			Err(Error::Tools(ToolsError::Busy { .. }))
		));
		assert!(!fx.config().exists());
	}

	#[test]
	fn edits_recover_an_interrupted_run_first() {
		let fx = Fixture::new();
		fs::write(fx.dir.path().join("keep.txt"), "old").unwrap();
		let journal = Journal::begin(fx.dir.path(), STATE, &fx.lock()).unwrap();
		journal.save_project_path("keep.txt").unwrap();
		journal.save_lock().unwrap();
		let active = journal.activate().unwrap();
		fs::write(fx.dir.path().join("keep.txt"), "half").unwrap();
		std::mem::forget(active);

		fx.source("Core", "https://x/Core", None, None).unwrap();
		assert_eq!(
			fs::read_to_string(fx.dir.path().join("keep.txt")).unwrap(),
			"old"
		);
		assert!(
			Config::load(&fx.config())
				.unwrap()
				.sources
				.contains_key("Core")
		);
		assert!(!fx.dir.path().join(".git-inter/run.lock").exists());
	}

	#[test]
	fn adding_a_source_after_the_last_line_without_a_line_break_keeps_both_entries() {
		let fx = Fixture::new();
		fs::write(
			fx.config(),
			"[source \"S\"]\n repository = r\n[artifact \"S\"]\n target = \"out/*\"\n mode = mixed\n source = \"last.md\"",
		)
		.unwrap();
		add_artifact_source(
			&fx.config(),
			&fx.lock(),
			&AddArtifactSourceRequest {
				source_name: "S",
				source_path: "new.md",
				anchor_source_path: "last.md",
				anchor_target_path: Some("out/*"),
			},
		)
		.unwrap();
		let config = Config::load(&fx.config()).unwrap();
		let remotes: Vec<_> = config.artifacts.iter().map(|a| a.remote.as_str()).collect();
		assert_eq!(remotes, vec!["last.md", "new.md"]);
	}

	#[test]
	fn adding_a_source_that_the_artifact_already_has_is_refused() {
		let fx = Fixture::new();
		fx.source("S", "https://x/S", None, None).unwrap();
		add_artifact_sources(
			&fx.config(),
			&fx.lock(),
			&ArtifactSourcesRequest {
				source_name: "S",
				source_paths: &["a.md", "b.md"],
				target_path: "out/*",
				mixed: true,
			},
		)
		.unwrap();
		let before = fx.text();
		let result = add_artifact_source(
			&fx.config(),
			&fx.lock(),
			&AddArtifactSourceRequest {
				source_name: "S",
				source_path: "./a.md",
				anchor_source_path: "b.md",
				anchor_target_path: Some("out/*"),
			},
		);
		assert!(result.is_err());
		assert_eq!(fx.text(), before);
	}
}
