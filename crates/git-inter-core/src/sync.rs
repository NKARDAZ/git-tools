//! Orchestration of a synchronization run.
//!
//! 1. **Prepare** – for every source: fetch the target commit (shallow, without blobs), list the
//!    requested paths and build a plan for each artifact. Nothing is written to the project.
//! 2. **Check** – if the `reject` policy found local changes, abort before any write.
//! 3. **Apply** – save every affected path in a recovery journal, download the needed blobs in
//!    one batch per source, write/delete files and record the synchronized commits in the lock
//!    file. A failure restores the saved state.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::config::{Artifact, Backend, Config, ConflictPolicy, Source};
use crate::error::{Error, Result};
use crate::lock::{ArtifactBase, ArtifactKey, Lock};
use git_tools_core::backend::{ContentProvider, ObjectsProvider, SparseProvider};
use git_tools_core::git::resolve_repository;
use git_tools_core::git::{EntryKind, GitRepo, TreeEntry};
use git_tools_core::journal::{Journal, RunLock};
use git_tools_core::object::ObjectId;
use git_tools_core::paths;

use git_tools_core::error::Error as ToolsError;

use crate::layout::{DEFAULT_CACHE_DIR, STATE};
use crate::plan::{
	ArtifactPlan, ArtifactSpec, BaseSnapshot, PlannedWrite, WriteKind, plan_artifact,
	register_local_path,
};
use git_tools_core::workspace::{
	Workspace, ensure_ignored_directory, ensure_real_directory, resolve_path,
};

/// Options of one `sync` invocation.
#[derive(Debug, Clone)]
pub struct SyncOptions {
	pub config_path: PathBuf,
	pub lock_path: PathBuf,
	/// Names of the sources to synchronize; empty means all of them.
	pub sources: Vec<String>,
	/// Use the commits from the lock file instead of resolving revisions.
	pub locked: bool,
	/// Plan only; do not write files or the lock file.
	pub dry_run: bool,
	/// Overrides every conflict policy from the configuration.
	pub on_conflict: Option<ConflictPolicy>,
	pub backend: Option<Backend>,
	pub cache_dir: Option<PathBuf>,
}

/// Counters of a finished (or planned) run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncReport {
	pub written: usize,
	pub deleted: usize,
	pub preserved: usize,
	pub unchanged: usize,
}

impl SyncReport {
	fn add(&mut self, plan: &ArtifactPlan) {
		self.written += plan.writes.len();
		self.deleted += plan.deletes.len();
		self.preserved += plan.preserved.len();
		self.unchanged += plan.unchanged;
	}
}

struct PreparedArtifact<'a> {
	artifact: &'a Artifact,
	plan: ArtifactPlan,
}

struct PreparedSource<'a> {
	name: &'a str,
	repo: GitRepo,
	commit: ObjectId,
	artifacts: Vec<PreparedArtifact<'a>>,
}

struct Context<'cfg, 'lock> {
	config: &'cfg Config,
	lock: &'lock Lock,
	workspace: Workspace,
	root: PathBuf,
	cache_dir: PathBuf,
	locked: bool,
	policy_override: Option<ConflictPolicy>,
}

/// Runs a synchronization.
pub fn run(options: &SyncOptions) -> Result<SyncReport> {
	let config_path = resolve_path(&options.config_path)?;
	let lock_path = resolve_path(&options.lock_path)?;
	let root = ensure_real_directory(&project_root(&config_path))?;
	let _run_lock = RunLock::acquire(&root, STATE)?;

	if options.dry_run {
		if Journal::is_interrupted(&root, STATE) {
			return Err(Error::Config(
				"an interrupted synchronization has to be recovered first; run `git inter sync` without --dry-run"
					.to_owned(),
			));
		}
	} else {
		Journal::recover_interrupted(&root, STATE, &lock_path)?;
	}

	let config = Config::load(&config_path)?;
	let mut lock = Lock::load(&lock_path)?;
	let selected = select_sources(&config, &options.sources)?;

	let cache_dir = cache_directory(&root, &config, options.cache_dir.as_ref())?;
	let backend = options.backend.unwrap_or(config.settings.backend);

	if selected.is_empty() {
		log::info!("nothing to synchronize: no artifacts are configured");
		return Ok(SyncReport::default());
	}
	ensure_ignored_directory(&cache_dir)?;

	let (prepared, workspace) = {
		let context = Context {
			config: &config,
			lock: &lock,
			workspace: Workspace::new(root.clone()),
			root: root.clone(),
			cache_dir,
			locked: options.locked,
			policy_override: options.on_conflict,
		};
		let mut prepared = Vec::with_capacity(selected.len());
		for name in &selected {
			prepared.push(prepare_source(&context, name)?);
		}
		(prepared, context.workspace)
	};

	check_shared_targets(&prepared)?;

	let rejected: Vec<String> = prepared
		.iter()
		.flat_map(|source| source.artifacts.iter())
		.flat_map(|prepared_artifact| prepared_artifact.plan.rejected.iter())
		.map(|rejection| format!("{} ({})", rejection.path, rejection.reason))
		.collect();
	if !rejected.is_empty() {
		return Err(Error::Rejected(rejected));
	}

	let mut report = SyncReport::default();
	for source in &prepared {
		for prepared_artifact in &source.artifacts {
			report.add(&prepared_artifact.plan);
		}
	}

	if options.dry_run {
		for source in &prepared {
			log_plan(source);
		}
		log::info!("dry run: {}", describe(&report));
		return Ok(report);
	}

	let journal = Journal::begin(&root, STATE, &lock_path)?;
	save_journal_paths(&journal, &prepared)?;
	journal.save_lock()?;
	let journal = journal.activate()?;

	let apply = ApplyContext {
		backend,
		workspace: &workspace,
		config: &config,
		full_run: options.sources.is_empty(),
	};
	match apply
		.apply_all(&prepared, &mut lock)
		.and_then(|()| lock.save(&lock_path))
	{
		Ok(()) => journal.commit()?,
		Err(error) => {
			// The original failure is the one worth reporting; a failed rollback is only logged.
			if let Err(rollback_error) = journal.abort() {
				log::error!("rollback failed: {rollback_error}; run sync again to recover");
			}
			return Err(error);
		}
	}

	log::info!("done: {}", describe(&report));
	Ok(report)
}

/// Artifacts with `mode = mixed` may share a directory; what they must not do is to put two
/// different things at the same path, or a file where another one has a directory.
fn check_shared_targets(prepared: &[PreparedSource<'_>]) -> Result<()> {
	let mut seen = BTreeSet::new();
	let shared = prepared
		.iter()
		.flat_map(|source| source.artifacts.iter())
		.filter(|prepared_artifact| prepared_artifact.artifact.mixed);
	for prepared_artifact in shared {
		for local in &prepared_artifact.plan.claimed {
			register_local_path(&mut seen, local)?;
		}
	}
	Ok(())
}

fn save_journal_paths(journal: &Journal, prepared: &[PreparedSource<'_>]) -> Result<()> {
	let plans = prepared
		.iter()
		.flat_map(|source| source.artifacts.iter())
		.map(|prepared_artifact| &prepared_artifact.plan);
	for plan in plans {
		let affected = plan
			.deletes
			.iter()
			.chain(plan.writes.iter().map(|write| &write.local));
		for local in affected {
			journal.save_project_path(local)?;
		}
	}
	Ok(())
}

struct ApplyContext<'a> {
	backend: Backend,
	workspace: &'a Workspace,
	config: &'a Config,
	/// All configured sources are synchronized, so stale lock entries may be dropped.
	full_run: bool,
}

impl ApplyContext<'_> {
	fn apply_all(&self, prepared: &[PreparedSource<'_>], lock: &mut Lock) -> Result<()> {
		for source in prepared {
			apply_source(self.backend, self.workspace, source)?;
			record_source(lock, source);
		}
		self.prune_lock(prepared, lock);
		Ok(())
	}

	/// Drops lock entries of sources and artifacts that are no longer configured.
	fn prune_lock(&self, prepared: &[PreparedSource<'_>], lock: &mut Lock) {
		let valid: BTreeSet<ArtifactKey> = self
			.config
			.artifacts
			.iter()
			.map(|artifact| ArtifactKey::new(&artifact.source, &artifact.remote, &artifact.local))
			.collect();
		if self.full_run {
			lock
				.sources
				.retain(|name, _| self.config.sources.contains_key(name));
			lock.artifacts.retain(|key, _| valid.contains(key));
			return;
		}
		let selected: BTreeSet<&str> = prepared.iter().map(|source| source.name).collect();
		lock
			.artifacts
			.retain(|key, _| valid.contains(key) || !selected.contains(key.source.as_str()));
	}
}

fn record_source(lock: &mut Lock, source: &PreparedSource<'_>) {
	lock
		.sources
		.insert(source.name.to_owned(), source.commit.clone());
	for prepared_artifact in &source.artifacts {
		let artifact = prepared_artifact.artifact;
		let plan = &prepared_artifact.plan;
		lock.artifacts.insert(
			ArtifactKey::new(source.name, &artifact.remote, &artifact.local),
			ArtifactBase {
				commit: source.commit.clone(),
				held_roots: plan.held_roots.clone(),
				held: plan.held.clone(),
			},
		);
	}
}

fn describe(report: &SyncReport) -> String {
	format!(
		"{} written, {} deleted, {} preserved, {} unchanged",
		report.written, report.deleted, report.preserved, report.unchanged
	)
}

pub(crate) fn project_root(config_path: &Path) -> PathBuf {
	match config_path.parent() {
		Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
		_ => PathBuf::from("."),
	}
}

/// Resolves and validates the configured cache location without creating it.
pub(crate) fn cache_directory(
	root: &Path,
	config: &Config,
	override_dir: Option<&PathBuf>,
) -> Result<PathBuf> {
	let cache_dir = resolve_path(&match override_dir.or(config.settings.cache_dir.as_ref()) {
		Some(dir) => root.join(dir),
		None => root.join(DEFAULT_CACHE_DIR),
	})?;
	check_cache_dir(root, &cache_dir, config)?;
	Ok(cache_dir)
}

fn select_sources<'a>(config: &'a Config, requested: &'a [String]) -> Result<Vec<&'a str>> {
	if requested.is_empty() {
		return Ok(
			config
				.sources
				.keys()
				.map(String::as_str)
				.filter(|name| config.artifacts_of(name).next().is_some())
				.collect(),
		);
	}
	requested
		.iter()
		.map(|name| match config.sources.get_key_value(name.as_str()) {
			Some((key, _)) => Ok(key.as_str()),
			None => Err(Error::Config(format!("unknown source '{name}'"))),
		})
		.collect()
}

/// Refuses cache locations that would damage the project or be damaged by a synchronization.
fn check_cache_dir(root: &Path, cache_dir: &Path, config: &Config) -> Result<()> {
	let Ok(relative) = cache_dir.strip_prefix(root) else {
		return Ok(());
	};
	let rel = relative
		.components()
		.map(|component| component.as_os_str().to_string_lossy())
		.collect::<Vec<_>>()
		.join("/");
	if rel.is_empty() {
		return Err(Error::Config(
			"the cache directory must not be the project root".to_owned(),
		));
	}
	if rel
		.split('/')
		.next()
		.is_some_and(|first| first.eq_ignore_ascii_case(".git"))
	{
		return Err(Error::Config(
			"the cache directory must not be inside the .git directory".to_owned(),
		));
	}
	for artifact in &config.artifacts {
		if paths::overlaps(&artifact.local, &rel) {
			return Err(Error::Config(format!(
				"the cache directory '{rel}' overlaps the artifact target '{}'",
				artifact.local
			)));
		}
	}
	Ok(())
}

fn prepare_source<'cfg>(
	context: &Context<'cfg, '_>,
	name: &'cfg str,
) -> Result<PreparedSource<'cfg>> {
	let source = context
		.config
		.sources
		.get(name)
		.ok_or_else(|| Error::Config(format!("unknown source '{name}'")))?;
	let url = resolve_repository(&context.root, &source.repository);
	let locked_commit = context.lock.sources.get(name);
	let repo = GitRepo::open(
		&context.cache_dir.join(name),
		&url,
		source.commit.as_ref().or(locked_commit),
	)?;
	let commit = resolve_commit(&repo, name, source, locked_commit, context.locked)?;
	log::info!("{name}: target commit {commit}");

	let mut artifacts = Vec::new();
	for artifact in context.config.artifacts_of(name) {
		let plan = prepare_artifact(context, &repo, &commit, artifact)?;
		artifacts.push(PreparedArtifact { artifact, plan });
	}
	Ok(PreparedSource {
		name,
		repo,
		commit,
		artifacts,
	})
}

fn prepare_artifact(
	context: &Context<'_, '_>,
	repo: &GitRepo,
	commit: &ObjectId,
	artifact: &Artifact,
) -> Result<ArtifactPlan> {
	let name = artifact.source.as_str();
	let upstream = repo.list_tree(commit, &artifact.remote)?;
	let key = ArtifactKey::new(name, &artifact.remote, &artifact.local);
	let state = context.lock.artifacts.get(&key);
	let base_entries: Option<Vec<TreeEntry>> = match state {
		Some(base) if base.commit == *commit => Some(upstream.clone()),
		Some(base) => {
			repo.ensure_commit(&base.commit).map_err(|error| {
				Error::LockMismatch(format!(
					"source '{name}': the previously synchronized commit {} cannot be loaded ({error}); remove the matching [artifact] section from the lock file to start from a clean base",
					base.commit
				))
			})?;
			Some(repo.list_tree(&base.commit, &artifact.remote)?)
		}
		None => None,
	};
	let snapshot = state
		.zip(base_entries.as_deref())
		.map(|(base, entries)| BaseSnapshot {
			entries,
			held_roots: &base.held_roots,
			held: &base.held,
		});

	let policy = context
		.policy_override
		.or(artifact.on_conflict)
		.unwrap_or(context.config.settings.on_conflict);
	let spec = ArtifactSpec {
		source: name,
		commit,
		remote: &artifact.remote,
		local: &artifact.local,
		policy,
		hashing: repo.hashing(),
	};
	plan_artifact(&spec, &upstream, snapshot, &context.workspace)
}

pub(crate) fn resolve_commit(
	repo: &GitRepo,
	name: &str,
	source: &Source,
	locked: Option<&ObjectId>,
	use_lock: bool,
) -> Result<ObjectId> {
	if use_lock {
		let Some(commit) = locked else {
			return Err(Error::LockMismatch(format!(
				"source '{name}' is not locked"
			)));
		};
		if let Some(pin) = &source.commit
			&& pin != commit
		{
			return Err(Error::LockMismatch(format!(
				"source '{name}' is pinned to {pin} but locked at {commit}"
			)));
		}
		repo.ensure_commit(commit)?;
		return Ok(commit.clone());
	}
	match (&source.commit, &source.branch) {
		(Some(pin), _) => {
			repo.ensure_commit(pin)?;
			Ok(pin.clone())
		}
		(None, branch) => Ok(repo.fetch_revision(branch.as_deref().unwrap_or("HEAD"))?),
	}
}

fn apply_source(
	backend: Backend,
	workspace: &Workspace,
	source: &PreparedSource<'_>,
) -> Result<()> {
	log::info!("{}: applying changes", source.name);
	match backend {
		Backend::Objects => apply_with(workspace, &mut ObjectsProvider::new(&source.repo), source),
		Backend::SparseCheckout => apply_with(
			workspace,
			&mut SparseProvider::new(&source.repo, &source.commit),
			source,
		),
	}
}

fn apply_with<P: ContentProvider>(
	workspace: &Workspace,
	provider: &mut P,
	source: &PreparedSource<'_>,
) -> Result<()> {
	let entries: Vec<&TreeEntry> = source
		.artifacts
		.iter()
		.flat_map(|prepared| prepared.plan.writes.iter().map(|write| &write.entry))
		.collect();
	if !entries.is_empty() {
		provider.prepare(&entries)?;
	}

	// Deletions come first and deepest first, so that a file can turn into a directory.
	let mut deletes: Vec<(&str, &str)> = source
		.artifacts
		.iter()
		.flat_map(|prepared| {
			prepared
				.plan
				.deletes
				.iter()
				.map(|local| (local.as_str(), prepared.artifact.local.as_str()))
		})
		.collect();
	deletes.sort_by_key(|(local, _)| std::cmp::Reverse(local.matches('/').count()));
	for (local, boundary) in deletes {
		workspace.remove(local, boundary)?;
		log::info!("delete {local}");
	}

	for prepared in &source.artifacts {
		for write in &prepared.plan.writes {
			write_entry(workspace, provider, write)?;
			log::info!("{} {}", verb(write.kind), write.local);
		}
		for local in &prepared.plan.preserved {
			log::warn!("preserved local changes in {local}");
		}
	}
	Ok(())
}

fn write_entry<P: ContentProvider>(
	workspace: &Workspace,
	provider: &mut P,
	write: &PlannedWrite,
) -> Result<()> {
	match write.entry.kind {
		EntryKind::File { executable } => Ok(workspace.write_file(&write.local, executable, |file| {
			provider.copy_to(&write.entry, file)
		})?),
		EntryKind::Symlink => {
			let mut target = Vec::new();
			provider.copy_to(&write.entry, &mut target)?;
			Ok(workspace.write_symlink(&write.local, &target)?)
		}
		EntryKind::Submodule => Err(
			ToolsError::GitOutput(format!(
				"submodule '{}' reached the writer",
				write.entry.path
			))
			.into(),
		),
	}
}

fn verb(kind: WriteKind) -> &'static str {
	match kind {
		WriteKind::Create => "create",
		WriteKind::Update => "update",
		WriteKind::Overwrite => "overwrite",
	}
}

fn log_plan(source: &PreparedSource<'_>) {
	for prepared in &source.artifacts {
		for write in &prepared.plan.writes {
			log::info!("would {} {}", verb(write.kind), write.local);
		}
		for local in &prepared.plan.deletes {
			log::info!("would delete {local}");
		}
		for local in &prepared.plan.preserved {
			log::warn!("would preserve local changes in {local}");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::fs;
	use std::process::Command;

	struct Fixture {
		/// Keeps the temporary directory alive for the duration of a test.
		_dir: tempfile::TempDir,
		remote: PathBuf,
		project: PathBuf,
		format: &'static str,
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

	impl Fixture {
		fn new() -> Self {
			Self::with_format("sha1")
		}

		fn with_format(format: &'static str) -> Self {
			let dir = tempfile::tempdir().unwrap();
			let remote = dir.path().join("remote");
			let project = dir.path().join("project");
			fs::create_dir_all(&remote).unwrap();
			fs::create_dir_all(&project).unwrap();
			git(
				&remote,
				&[
					"init",
					"-q",
					&format!("--object-format={format}"),
					"-b",
					"main",
				],
			);
			Self {
				_dir: dir,
				remote,
				project,
				format,
			}
		}

		fn remote_put(&self, rel: &str, content: &str) {
			let path = self.remote.join(rel);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, content).unwrap();
		}

		fn remote_remove(&self, rel: &str) {
			git(&self.remote, &["rm", "-rq", "--", rel]);
		}

		fn commit(&self) {
			git(&self.remote, &["add", "-A"]);
			git(&self.remote, &["commit", "-q", "--allow-empty", "-m", "c"]);
		}

		fn config(&self, extra: &str) {
			let repository = self.remote.to_string_lossy().replace('\\', "/");
			let text =
				format!("[source \"up\"]\n repository = \"{repository}\"\n branch = \"main\"\n{extra}");
			fs::write(self.project.join(".gitinter"), text).unwrap();
		}

		fn options(&self, policy: ConflictPolicy) -> SyncOptions {
			SyncOptions {
				config_path: self.project.join(".gitinter"),
				lock_path: self.project.join(".gitinter.lock"),
				sources: Vec::new(),
				locked: false,
				dry_run: false,
				on_conflict: Some(policy),
				backend: None,
				cache_dir: None,
			}
		}

		fn read(&self, rel: &str) -> String {
			fs::read_to_string(self.project.join(rel)).unwrap()
		}

		fn lock(&self) -> Lock {
			Lock::load(&self.project.join(".gitinter.lock")).unwrap()
		}
	}

	const ARTIFACT: &str = "[artifact \"up\"]\n source = \"\"\n target = \"vendor\"\n";

	#[test]
	fn synchronizes_updates_and_removes_files() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.remote_put("dir/b.txt", "two");
		fx.commit();
		fx.config(ARTIFACT);

		let report = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(report.written, 2);
		assert_eq!(fx.read("vendor/dir/b.txt"), "two");
		assert_eq!(fx.lock().sources.len(), 1);

		fx.remote_put("a.txt", "one!");
		fx.remote_remove("dir");
		fx.commit();
		let report = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!((report.written, report.deleted), (1, 1));
		assert_eq!(fx.read("vendor/a.txt"), "one!");
		assert!(!fx.project.join("vendor/dir").exists());

		let report = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(
			(report.written, report.deleted, report.unchanged),
			(0, 0, 1)
		);
	}

	#[test]
	fn sha256_sources_detect_local_changes_and_unchanged_files() {
		let fx = Fixture::with_format("sha256");
		fx.remote_put("a.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);

		run(&fx.options(ConflictPolicy::Reject)).unwrap();
		let again = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(
			again.unchanged, 1,
			"an untouched file must not look modified"
		);

		fs::write(fx.project.join("vendor/a.txt"), "mine").unwrap();
		assert!(matches!(
			run(&fx.options(ConflictPolicy::Reject)),
			Err(Error::Rejected(_))
		));
		fs::write(fx.project.join("vendor/a.txt"), "one").unwrap();
		fx.remote_put("a.txt", "two");
		fx.commit();
		let report = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(report.written, 1);
		assert_eq!(fx.read("vendor/a.txt"), "two");
		assert_eq!(fx.format, "sha256");
	}

	#[test]
	fn reject_writes_nothing() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.remote_put("b.txt", "bee");
		fx.commit();
		fx.config(ARTIFACT);
		fs::create_dir_all(fx.project.join("vendor")).unwrap();
		fs::write(fx.project.join("vendor/a.txt"), "mine").unwrap();

		let result = run(&fx.options(ConflictPolicy::Reject));
		assert!(matches!(result, Err(Error::Rejected(_))));
		assert!(!fx.project.join("vendor/b.txt").exists());
		assert!(!fx.project.join(".gitinter.lock").exists());
	}

	#[test]
	fn synchronizes_file_directory_transitions_and_preserves_base() {
		let fx = Fixture::new();
		fx.remote_put("node", "file");
		fx.remote_put("tree/inner.txt", "x");
		fx.commit();
		fx.config(ARTIFACT);
		run(&fx.options(ConflictPolicy::Reject)).unwrap();

		fx.remote_remove("node");
		fx.remote_put("node/child.txt", "c");
		fx.remote_remove("tree");
		fx.remote_put("tree", "now a file");
		fx.commit();
		run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(fx.read("vendor/node/child.txt"), "c");
		assert_eq!(fx.read("vendor/tree"), "now a file");

		// Back again, now with a locally modified file that must be kept.
		fs::write(fx.project.join("vendor/tree"), "mine").unwrap();
		fx.remote_remove("tree");
		fx.remote_put("tree/inner.txt", "x");
		fx.commit();
		let report = run(&fx.options(ConflictPolicy::Preserve)).unwrap();
		assert_eq!(report.preserved, 1);
		assert_eq!(fx.read("vendor/tree"), "mine");
		let lock = fx.lock();
		let base = lock.artifacts.values().next().unwrap();
		assert_eq!(base.held_roots, vec!["vendor/tree"]);
	}

	#[test]
	fn preserve_keeps_the_real_base_of_conflicting_files_only() {
		let fx = Fixture::new();
		fx.remote_put("file.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);
		run(&fx.options(ConflictPolicy::Reject)).unwrap();

		fs::write(fx.project.join("vendor/file.txt"), "mine").unwrap();
		fx.remote_put("other.txt", "o1");
		fx.commit();
		let report = run(&fx.options(ConflictPolicy::Preserve)).unwrap();
		assert_eq!((report.written, report.preserved), (1, 1));

		// The untouched file followed upstream in the previous run; the next change to it must
		// be an ordinary update, not a conflict with a stale base.
		fx.remote_put("other.txt", "o2");
		fx.commit();
		let report = run(&fx.options(ConflictPolicy::Preserve)).unwrap();
		assert_eq!((report.written, report.preserved), (1, 1));
		assert_eq!(fx.read("vendor/other.txt"), "o2");
		assert_eq!(fx.read("vendor/file.txt"), "mine");

		// Removing the untouched file upstream removes it locally too.
		fx.remote_remove("other.txt");
		fx.commit();
		let report = run(&fx.options(ConflictPolicy::Preserve)).unwrap();
		assert_eq!(report.deleted, 1);
		assert!(!fx.project.join("vendor/other.txt").exists());
	}

	#[test]
	fn dry_run_changes_nothing() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);
		let mut options = fx.options(ConflictPolicy::Reject);
		options.dry_run = true;
		let report = run(&options).unwrap();
		assert_eq!(report.written, 1);
		assert!(!fx.project.join("vendor").exists());
		assert!(!fx.project.join(".gitinter.lock").exists());
	}

	#[test]
	fn dry_run_refuses_to_recover_and_normal_runs_recover() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);
		fs::write(fx.project.join("keep.txt"), "old").unwrap();

		let journal = Journal::begin(&fx.project, STATE, &fx.project.join(".gitinter.lock")).unwrap();
		journal.save_project_path("keep.txt").unwrap();
		journal.save_lock().unwrap();
		let active = journal.activate().unwrap();
		fs::write(fx.project.join("keep.txt"), "half").unwrap();
		std::mem::forget(active);

		let mut options = fx.options(ConflictPolicy::Reject);
		options.dry_run = true;
		assert!(run(&options).is_err());
		assert_eq!(
			fx.read("keep.txt"),
			"half",
			"dry runs must not touch the project"
		);

		run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(fx.read("keep.txt"), "old");
	}

	#[test]
	fn concurrent_runs_are_refused() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);
		fs::create_dir_all(fx.project.join(".git-inter")).unwrap();
		fs::write(fx.project.join(".git-inter/run.lock"), "4242\n").unwrap();
		assert!(matches!(
			run(&fx.options(ConflictPolicy::Reject)),
			Err(Error::Tools(ToolsError::Busy { .. }))
		));
		fs::remove_file(fx.project.join(".git-inter/run.lock")).unwrap();
		run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert!(!fx.project.join(".git-inter/run.lock").exists());
	}

	#[test]
	fn unsafe_cache_locations_are_refused() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);
		for dir in [".", "vendor/cache", ".git/cache"] {
			let mut options = fx.options(ConflictPolicy::Reject);
			options.cache_dir = Some(PathBuf::from(dir));
			assert!(run(&options).is_err(), "{dir}");
		}
		assert!(!fx.project.join(".gitignore").exists());
	}

	#[test]
	fn locked_runs_use_the_recorded_commit() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);
		run(&fx.options(ConflictPolicy::Reject)).unwrap();

		fx.remote_put("a.txt", "two");
		fx.commit();
		let mut options = fx.options(ConflictPolicy::Reject);
		options.locked = true;
		let report = run(&options).unwrap();
		assert_eq!(report.written, 0);
		assert_eq!(fx.read("vendor/a.txt"), "one");
	}

	#[test]
	fn a_missing_base_commit_is_reported_with_a_hint() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);
		run(&fx.options(ConflictPolicy::Reject)).unwrap();

		let mut lock = fx.lock();
		let missing = ObjectId::parse(&"9".repeat(40)).unwrap();
		for base in lock.artifacts.values_mut() {
			base.commit = missing.clone();
		}
		lock.save(&fx.project.join(".gitinter.lock")).unwrap();
		fx.remote_put("a.txt", "two");
		fx.commit();
		let error = run(&fx.options(ConflictPolicy::Reject)).unwrap_err();
		assert!(matches!(error, Error::LockMismatch(_)), "{error}");
		assert!(error.to_string().contains("lock file"));
	}

	#[cfg(unix)]
	#[test]
	fn symlinked_directories_are_never_followed() {
		let fx = Fixture::new();
		fx.remote_put("file.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);
		run(&fx.options(ConflictPolicy::Reject)).unwrap();

		let outside = tempfile::tempdir().unwrap();
		fs::write(outside.path().join("file.txt"), "precious").unwrap();
		fs::remove_dir_all(fx.project.join("vendor")).unwrap();
		std::os::unix::fs::symlink(outside.path(), fx.project.join("vendor")).unwrap();

		fx.remote_remove("file.txt");
		fx.remote_put("other.txt", "new");
		fx.commit();
		assert!(run(&fx.options(ConflictPolicy::Overwrite)).is_err());
		assert_eq!(
			fs::read_to_string(outside.path().join("file.txt")).unwrap(),
			"precious"
		);
		assert!(!outside.path().join("other.txt").exists());
	}

	#[test]
	fn the_lock_may_live_in_a_new_directory() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.commit();
		fx.config(ARTIFACT);
		let mut options = fx.options(ConflictPolicy::Reject);
		options.lock_path = fx.project.join("state/custom.lock");
		run(&options).unwrap();
		assert!(fx.project.join("state/custom.lock").is_file());
	}

	#[test]
	fn sparse_checkout_backend_produces_the_same_files() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "one");
		fx.remote_put("sub/b.txt", "two");
		fx.commit();
		fx.config(ARTIFACT);
		let mut options = fx.options(ConflictPolicy::Reject);
		options.backend = Some(Backend::SparseCheckout);
		run(&options).unwrap();
		assert_eq!(fx.read("vendor/sub/b.txt"), "two");
	}

	/// Makes the project a git repository that normalizes line endings on check-in.
	fn normalize_project(fx: &Fixture) {
		git(&fx.project, &["init", "-q"]);
		fs::write(fx.project.join(".gitattributes"), "* text=auto eol=lf\n").unwrap();
	}

	fn assert_rejected_after_edit(fx: &Fixture, edited: &str) {
		fs::write(fx.project.join("vendor/crlf.md"), edited).unwrap();
		let result = run(&fx.options(ConflictPolicy::Reject));
		assert!(matches!(result, Err(Error::Rejected(_))), "{edited:?}");
	}

	fn check_raw_blobs_in_a_normalizing_project(format: &'static str) {
		let fx = Fixture::with_format(format);
		fx.remote_put("crlf.md", "a\r\nb\r\n");
		fx.commit();
		fx.config(ARTIFACT);
		normalize_project(&fx);

		run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(fx.read("vendor/crlf.md"), "a\r\nb\r\n", "{format}");
		let again = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(again.unchanged, 1, "{format}");

		// Real edits are still detected, including a changed line-ending style.
		assert_rejected_after_edit(&fx, "edited\n");
		assert_rejected_after_edit(&fx, "a\nb\n");
		fs::write(fx.project.join("vendor/crlf.md"), "a\r\nb\r\n").unwrap();
		let restored = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(restored.unchanged, 1, "{format}");
	}

	#[test]
	fn files_that_the_project_would_normalize_are_not_local_modifications() {
		check_raw_blobs_in_a_normalizing_project("sha1");
		check_raw_blobs_in_a_normalizing_project("sha256");
	}

	#[test]
	fn a_checkout_that_the_project_converted_still_matches_by_its_filtered_content() {
		let fx = Fixture::new();
		fx.remote_put("lf.md", "a\nb\n");
		fx.commit();
		fx.config(ARTIFACT);
		normalize_project(&fx);
		run(&fx.options(ConflictPolicy::Reject)).unwrap();
		// An editor or `core.autocrlf` turned the file into CRLF; Git would see it as unchanged.
		fs::write(fx.project.join("vendor/lf.md"), "a\r\nb\r\n").unwrap();
		assert_eq!(
			run(&fx.options(ConflictPolicy::Reject)).unwrap().unchanged,
			1
		);
	}

	const MIXED: &str = "[artifact \"up\"]\n source = \"rust/*\"\n source = \"docs/d.md\"\n source = \"global.md\"\n target = \".gh/*\"\n mode = mixed\n";

	fn mixed_remote(fx: &Fixture) {
		fx.remote_put("rust/a.md", "a");
		fx.remote_put("rust/b.md", "b");
		fx.remote_put("docs/d.md", "d");
		fx.remote_put("global.md", "g");
		fx.commit();
	}

	#[test]
	fn several_sources_and_wildcards_fill_one_shared_directory() {
		let fx = Fixture::new();
		mixed_remote(&fx);
		fx.config(MIXED);

		let report = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(report.written, 4);
		for name in ["a.md", "b.md", "d.md", "global.md"] {
			assert!(fx.project.join(".gh").join(name).is_file(), "{name}");
		}
		let again = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!((again.written, again.unchanged), (0, 4));

		fx.remote_remove("global.md");
		fx.remote_put("rust/a.md", "a2");
		fx.commit();
		let report = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!((report.written, report.deleted), (1, 1));
		assert_eq!(fx.read(".gh/a.md"), "a2");
		assert!(!fx.project.join(".gh/global.md").exists());
		assert!(fx.project.join(".gh/d.md").is_file());
	}

	#[test]
	fn mixed_artifacts_never_delete_each_others_files() {
		let fx = Fixture::new();
		mixed_remote(&fx);
		fx.config(MIXED);
		run(&fx.options(ConflictPolicy::Reject)).unwrap();
		fs::write(fx.project.join(".gh/own.md"), "mine").unwrap();

		fx.remote_remove("rust");
		fx.commit();
		let report = run(&fx.options(ConflictPolicy::Reject)).unwrap();
		assert_eq!(report.deleted, 2);
		assert_eq!(fx.read(".gh/own.md"), "mine");
		assert!(fx.project.join(".gh/d.md").is_file());
	}

	#[test]
	fn mixed_artifacts_that_write_the_same_path_are_refused() {
		let fx = Fixture::new();
		fx.remote_put("one/same.md", "1");
		fx.remote_put("two/same.md", "2");
		fx.commit();
		fx.config(
			"[artifact \"up\"]\n source = \"one/*\"\n target = out\n mode = mixed\n[artifact \"up\"]\n source = \"two/*\"\n target = out\n mode = mixed\n",
		);
		let result = run(&fx.options(ConflictPolicy::Reject));
		assert!(matches!(result, Err(Error::Config(_))), "{result:?}");
		assert!(!fx.project.join("out").exists());
		assert!(!fx.project.join(".gitinter.lock").exists());
	}

	#[test]
	fn submodules_stop_the_run_before_anything_is_written() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "a");
		git(&fx.remote, &["add", "-A"]);
		git(
			&fx.remote,
			&[
				"update-index",
				"--add",
				"--cacheinfo",
				"160000,1111111111111111111111111111111111111111,sub",
			],
		);
		git(&fx.remote, &["commit", "-q", "-m", "c"]);
		fx.config(ARTIFACT);
		let result = run(&fx.options(ConflictPolicy::Overwrite));
		assert!(matches!(result, Err(Error::Submodule { .. })), "{result:?}");
		assert!(!fx.project.join("vendor").exists());
		assert!(!fx.project.join(".gitinter.lock").exists());
	}

	#[test]
	fn a_cache_directory_cannot_reach_git_through_parent_components() {
		let fx = Fixture::new();
		fx.remote_put("a.txt", "a");
		fx.commit();
		fx.config(ARTIFACT);
		let mut options = fx.options(ConflictPolicy::Reject);
		options.cache_dir = Some(PathBuf::from("new/../.git/cache"));
		assert!(run(&options).is_err());
		assert!(!fx.project.join("new").exists());
		options.cache_dir = Some(PathBuf::from("new/../vendor/cache"));
		assert!(run(&options).is_err());
	}

	#[test]
	fn an_empty_local_directory_protects_a_synchronized_directory() {
		let fx = Fixture::new();
		fx.remote_put("d/x.txt", "x");
		fx.commit();
		fx.config(ARTIFACT);
		run(&fx.options(ConflictPolicy::Reject)).unwrap();
		fs::create_dir_all(fx.project.join("vendor/d/mine")).unwrap();

		fx.remote_remove("d");
		fx.remote_put("d", "now a file");
		fx.commit();
		assert!(matches!(
			run(&fx.options(ConflictPolicy::Reject)),
			Err(Error::Rejected(_))
		));
		assert!(fx.project.join("vendor/d/mine").is_dir());
	}
}
