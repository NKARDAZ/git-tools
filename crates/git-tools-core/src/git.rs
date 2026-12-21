//! Thin wrapper around the `git` command line tool.
//!
//! Each source gets its own cache directory:
//!
//! ```text
//! <cache>/<source>/git          bare repository configured as a partial clone
//! <cache>/<source>/pins         commits fetched so far, one hash per line
//! <cache>/<source>/stage        scratch work tree used by the sparse-checkout backend
//! <cache>/<source>/stage.index  index file that belongs to the scratch work tree
//! ```
//!
//! The repository is never cloned: only the requested commit (depth 1, without blobs) is fetched.
//! File contents are downloaded later, in one batch, and only for the files that really change.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::error::{Error, Result};
use crate::object::{HashAlgo, ObjectId};
use crate::paths;
use crate::workspace::{canonicalize, ensure_real_directory};

const REMOTE: &str = "origin";
const PINS_FILE: &str = "pins";

/// Environment variables that would redirect git to a repository other than the intended one,
/// for example when the tool is started from inside a git hook.
const REDIRECTING_ENVIRONMENT: [&str; 8] = [
	"GIT_DIR",
	"GIT_WORK_TREE",
	"GIT_INDEX_FILE",
	"GIT_OBJECT_DIRECTORY",
	"GIT_ALTERNATE_OBJECT_DIRECTORIES",
	"GIT_COMMON_DIR",
	"GIT_NAMESPACE",
	"GIT_PREFIX",
];

/// Creates a `git` command that is not influenced by a surrounding git invocation.
pub(crate) fn git_command() -> Command {
	let mut command = Command::new("git");
	for variable in REDIRECTING_ENVIRONMENT {
		command.env_remove(variable);
	}
	command
}

/// Resolves a repository location as written in a configuration: a relative path of a local
/// repository is resolved against the project root, everything else is passed on unchanged.
pub fn resolve_repository(root: &Path, repository: &str) -> String {
	let repository = repository.trim();
	if !repository.contains("://") {
		let candidate = root.join(repository);
		if candidate.is_dir()
			&& let Ok(absolute) = canonicalize(&candidate)
		{
			return absolute.to_string_lossy().into_owned();
		}
	}
	repository.to_owned()
}

/// Kind of a tree entry as far as this tool is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
	/// Regular file.
	File {
		/// Whether the executable bit is set.
		executable: bool,
	},
	/// Symbolic link; the blob content is the link target.
	Symlink,
	/// Gitlink (submodule); it cannot be extracted.
	Submodule,
}

/// One blob-like entry of a recursively listed tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
	/// Path relative to the repository root.
	pub path: String,
	/// Kind of the entry.
	pub kind: EntryKind,
	/// Id of the blob (or gitlink commit).
	pub id: ObjectId,
}

/// One path changed between two commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeChange {
	/// Path relative to the repository root.
	pub path: String,
	/// Git's status letter, for example `A`, `M` or `D`.
	pub status: String,
	/// Mode before the change; zeros when the path did not exist.
	pub old_mode: String,
	/// Mode after the change; zeros when the path was removed.
	pub new_mode: String,
	/// Object id before the change.
	pub old_id: ObjectId,
	/// Object id after the change.
	pub new_id: ObjectId,
}

/// One entry of a complete repository tree, including directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryTreeEntry {
	/// Path relative to the repository root.
	pub path: String,
	/// Git object type: `tree`, `blob` or `commit` for a submodule.
	pub object_type: String,
	/// Six-digit Git tree mode.
	pub mode: String,
	/// Id of the object.
	pub id: ObjectId,
}

/// How project files have to be hashed to be comparable with the objects of a source.
#[derive(Debug, Clone, Copy)]
pub struct Hashing<'a> {
	/// Object format of the source repository.
	pub algo: HashAlgo,
	/// The cache repository of the source; it already uses `algo`.
	pub git_dir: &'a Path,
}

/// Cache repository of a single source.
#[derive(Debug)]
pub struct GitRepo {
	algo: HashAlgo,
	git_dir: PathBuf,
	pins_file: PathBuf,
	stage_dir: PathBuf,
	stage_index: PathBuf,
}

impl GitRepo {
	/// Opens the cache repository in `dir`, creating and configuring it when necessary.
	///
	/// A new repository gets the object format of the remote: the format of `pinned` when a
	/// commit is given, otherwise the one advertised by the remote itself.
	pub fn open(dir: &Path, url: &str, pinned: Option<&ObjectId>) -> Result<Self> {
		let dir = ensure_real_directory(dir)?;

		let git_dir = dir.join("git");
		if !git_dir.join("HEAD").is_file() {
			let algo = match pinned {
				Some(commit) => commit.algo(),
				None => detect_remote_algo(url)?,
			};
			let mut command = git_command();
			command
				.args(["init", "--bare", "--quiet"])
				.arg(format!("--object-format={}", algo.git_name()))
				.arg(&git_dir);
			run_command(command, "init --bare", None)?;
		}

		let mut repo = Self {
			algo: HashAlgo::Sha1,
			git_dir,
			pins_file: dir.join(PINS_FILE),
			stage_dir: dir.join("stage"),
			stage_index: dir.join("stage.index"),
		};
		repo.algo = repo.read_algo()?;
		repo.configure(url)?;
		Ok(repo)
	}

	/// Hash algorithm of the cache repository.
	pub fn algo(&self) -> HashAlgo {
		self.algo
	}

	/// Parameters for hashing project files in the object format of this repository.
	pub fn hashing(&self) -> Hashing<'_> {
		Hashing {
			algo: self.algo,
			git_dir: &self.git_dir,
		}
	}

	fn read_algo(&self) -> Result<HashAlgo> {
		let output = self.run(&[
			"config",
			"--default",
			"sha1",
			"--get",
			"extensions.objectformat",
		])?;
		match String::from_utf8_lossy(&output).trim() {
			"sha256" => Ok(HashAlgo::Sha256),
			_ => Ok(HashAlgo::Sha1),
		}
	}

	fn configure(&self, url: &str) -> Result<()> {
		let settings = [
			("core.repositoryformatversion", "1"),
			("extensions.partialclone", REMOTE),
			("remote.origin.url", url),
			("remote.origin.promisor", "true"),
			("remote.origin.partialclonefilter", "blob:none"),
			// Fetched commits are not referenced by any ref, so they must never be collected.
			("gc.auto", "0"),
		];
		for (key, value) in settings {
			// The value is not part of the label: a repository URL may embed credentials.
			let mut command = self.command();
			command.args(["config", key, value]);
			run_command(command, &format!("config {key}"), None)?;
		}
		Ok(())
	}

	fn command(&self) -> Command {
		let mut command = git_command();
		command
			.arg("--git-dir")
			.arg(&self.git_dir)
			.env("GIT_LITERAL_PATHSPECS", "1");
		command
	}

	fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
		let mut command = self.command();
		command.args(args);
		run_command(command, &args.join(" "), None)
	}

	/// Resolves a branch, tag or remote `HEAD` without fetching any objects.
	pub fn resolve_remote_revision(url: &str, revision: &str) -> Result<ObjectId> {
		let mut command = git_command();
		command
			.args(["ls-remote", "--exit-code"])
			.arg(url)
			.arg(revision);
		let output = run_command(command, "ls-remote", None)?;
		parse_remote_revision(&output)
	}

	/// Fetches `revision` (branch, tag or `HEAD`) with depth 1 and no blobs and returns its commit.
	pub fn fetch_revision(&self, revision: &str) -> Result<ObjectId> {
		self.fetch_shallow(revision)?;
		let output = self.run(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
		let commit = ObjectId::parse(&String::from_utf8_lossy(&output))?;
		self.pin(&commit)?;
		Ok(commit)
	}

	/// Makes sure that `commit` (with its trees, without blobs) is available locally.
	pub fn ensure_commit(&self, commit: &ObjectId) -> Result<()> {
		if commit.algo() != self.algo {
			return Err(Error::ObjectFormatMismatch(
				self.git_dir.display().to_string(),
			));
		}
		if self.is_pinned(commit)? {
			return Ok(());
		}
		self.fetch_shallow(commit.as_str())?;
		self.pin(commit)
	}

	fn fetch_shallow(&self, what: &str) -> Result<()> {
		self
			.run(&[
				"fetch",
				"--no-tags",
				"--depth=1",
				"--filter=blob:none",
				REMOTE,
				what,
			])
			.map(drop)
	}

	fn pinned_commits(&self) -> Result<String> {
		match fs::read_to_string(&self.pins_file) {
			Ok(text) => Ok(text),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
			Err(error) => Err(Error::io(&self.pins_file)(error)),
		}
	}

	/// Records that `commit` (with its trees) is cached. Refs are deliberately not used: a ref
	/// to a shallow commit breaks git's connectivity check when blobs are fetched later.
	fn pin(&self, commit: &ObjectId) -> Result<()> {
		if self.is_pinned(commit)? {
			return Ok(());
		}
		let mut file = fs::OpenOptions::new()
			.create(true)
			.append(true)
			.open(&self.pins_file)
			.map_err(Error::io(&self.pins_file))?;
		writeln!(file, "{commit}").map_err(Error::io(&self.pins_file))
	}

	fn is_pinned(&self, commit: &ObjectId) -> Result<bool> {
		Ok(
			self
				.pinned_commits()?
				.lines()
				.any(|line| line == commit.as_str()),
		)
	}

	/// Lists all non-directory entries at or below `path` (empty string lists the whole tree).
	pub fn list_tree(&self, commit: &ObjectId, path: &str) -> Result<Vec<TreeEntry>> {
		let mut args = vec!["ls-tree", "-r", "-z", "--full-tree", commit.as_str()];
		if !path.is_empty() {
			args.push("--");
			args.push(path);
		}
		let output = self.run(&args)?;
		parse_ls_tree(&output, path)
	}

	/// Lists the complete tree, including directories, without reading blob contents.
	pub fn list_repository_tree(&self, commit: &ObjectId) -> Result<Vec<RepositoryTreeEntry>> {
		let output = self.run(&["ls-tree", "-r", "-t", "-z", "--full-tree", commit.as_str()])?;
		parse_repository_tree(&output)
	}

	/// Compares two commits below one repository path using tree metadata only.
	pub fn diff_tree(
		&self,
		base: &ObjectId,
		commit: &ObjectId,
		path: &str,
	) -> Result<Vec<TreeChange>> {
		let mut args = vec![
			"diff-tree",
			"-r",
			"-z",
			"--no-commit-id",
			"--no-renames",
			base.as_str(),
			commit.as_str(),
		];
		if !path.is_empty() {
			args.push("--");
			args.push(path);
		}
		let output = self.run(&args)?;
		parse_diff_tree(&output, path)
	}

	/// Downloads the given blobs in a single request.
	pub fn fetch_blobs(&self, ids: &[ObjectId]) -> Result<()> {
		if ids.is_empty() {
			return Ok(());
		}
		let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
		let mut command = self.command();
		// The same options git itself uses to fetch missing objects of a partial clone.
		command.args([
			"-c",
			"fetch.negotiationAlgorithm=noop",
			"fetch",
			REMOTE,
			"--no-tags",
			"--no-write-fetch-head",
			"--recurse-submodules=no",
			"--filter=blob:none",
			"--stdin",
		]);
		run_command(command, "fetch (blobs)", Some(input.as_bytes())).map(drop)
	}

	/// Starts a long-living `git cat-file --batch` process for reading blob contents.
	pub fn blob_reader(&self) -> Result<BlobReader> {
		let mut child = self
			.command()
			.args(["cat-file", "--batch"])
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::inherit())
			.spawn()
			.map_err(Error::GitIo)?;
		match (child.stdin.take(), child.stdout.take()) {
			(Some(stdin), Some(stdout)) => Ok(BlobReader {
				child,
				stdin: Some(stdin),
				stdout: BufReader::new(stdout),
				header: String::new(),
			}),
			_ => Err(Error::GitOutput("cannot capture cat-file pipes".to_owned())),
		}
	}

	/// Materializes exactly the files matching `patterns` of `commit` in the scratch work tree
	/// and returns its location. Patterns use the non-cone `sparse-checkout` syntax.
	pub fn checkout_sparse(&self, commit: &ObjectId, patterns: &[String]) -> Result<&Path> {
		ensure_real_directory(&self.stage_dir)?;

		let mut unique: Vec<&str> = patterns.iter().map(String::as_str).collect();
		unique.sort_unstable();
		unique.dedup();
		let input = unique.join("\n") + "\n";
		let set = self.stage_command(&["sparse-checkout", "set", "--no-cone", "--stdin"]);
		run_command(set, "sparse-checkout set", Some(input.as_bytes()))?;

		let read_tree = self.stage_command(&["read-tree", "-u", "--reset", commit.as_str()]);
		run_command(read_tree, "read-tree -u --reset", None)?;
		Ok(&self.stage_dir)
	}

	fn stage_command(&self, args: &[&str]) -> Command {
		let mut command = self.command();
		command
			.current_dir(&self.stage_dir)
			.env("GIT_WORK_TREE", &self.stage_dir)
			.env("GIT_INDEX_FILE", &self.stage_index)
			.args(args);
		command
	}
}

/// Persistent `git cat-file --batch` session.
#[derive(Debug)]
pub struct BlobReader {
	child: Child,
	stdin: Option<ChildStdin>,
	stdout: BufReader<ChildStdout>,
	header: String,
}

impl BlobReader {
	/// Streams the content of blob `id` into `out`.
	pub fn read_into<W: Write>(&mut self, id: &ObjectId, out: &mut W) -> Result<()> {
		let stdin = self
			.stdin
			.as_mut()
			.ok_or_else(|| Error::GitOutput("blob reader is already closed".to_owned()))?;
		writeln!(stdin, "{id}")
			.and_then(|()| stdin.flush())
			.map_err(Error::GitIo)?;

		self.header.clear();
		self
			.stdout
			.read_line(&mut self.header)
			.map_err(Error::GitIo)?;
		let size = parse_batch_header(&self.header, id)?;

		let copied = io::copy(&mut (&mut self.stdout).take(size), out).map_err(Error::GitIo)?;
		if copied != size {
			return Err(Error::GitOutput(format!(
				"blob {id} is truncated: expected {size} bytes, got {copied}"
			)));
		}
		let mut newline = [0u8; 1];
		self.stdout.read_exact(&mut newline).map_err(Error::GitIo)
	}
}

impl Drop for BlobReader {
	fn drop(&mut self) {
		// Closing stdin lets `cat-file` terminate; then the child is reaped.
		self.stdin.take();
		if let Err(error) = self.child.wait() {
			log::debug!("cannot reap git cat-file: {error}");
		}
	}
}

fn parse_batch_header(header: &str, id: &ObjectId) -> Result<u64> {
	let mut fields = header.split_whitespace();
	match (fields.next(), fields.next(), fields.next()) {
		(Some(_), Some("missing"), _) => Err(Error::ObjectMissing(id.to_string())),
		(Some(_), Some("blob"), Some(size)) => size
			.parse()
			.map_err(|_| Error::GitOutput(format!("bad object size in '{}'", header.trim()))),
		_ => Err(Error::GitOutput(format!(
			"unexpected cat-file header '{}'",
			header.trim()
		))),
	}
}

/// Runs a prepared command, optionally feeding `input` to stdin, and returns its stdout.
///
/// The input is written by a helper thread so that a large input and a large output can never
/// block each other.
fn run_command(mut command: Command, label: &str, input: Option<&[u8]>) -> Result<Vec<u8>> {
	command
		.stdin(if input.is_some() {
			Stdio::piped()
		} else {
			Stdio::null()
		})
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	log::debug!("running git {label}");

	let mut child = command.spawn().map_err(Error::GitIo)?;
	let stdin = child.stdin.take();
	let (write_result, output) = std::thread::scope(|scope| {
		let writer = scope.spawn(move || match (input, stdin) {
			(Some(data), Some(mut stdin)) => stdin.write_all(data),
			_ => Ok(()),
		});
		let output = child.wait_with_output();
		let written = writer
			.join()
			.unwrap_or_else(|_| Err(io::Error::other("the stdin writer thread panicked")));
		(written, output)
	});
	let output = output.map_err(Error::GitIo)?;

	// A write error is only reported when git itself succeeded; otherwise git's own message is
	// more useful than a broken pipe.
	if !output.status.success() {
		return Err(Error::Git {
			command: label.to_owned(),
			status: output.status.to_string(),
			stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
		});
	}
	write_result.map_err(Error::GitIo)?;
	Ok(output.stdout)
}

/// Builds `git hash-object` for project files.
///
/// Sources in the default SHA-1 format are hashed inside the project itself, so that its
/// attributes, filters and configuration apply. Git ignores `-c extensions.objectformat` for an
/// existing repository, so other formats are hashed through the cache repository of the source
/// (which has the right format) with the project as its work tree.
fn hash_command(root: &Path, hashing: Hashing<'_>, in_project: bool) -> Command {
	let mut command = git_command();
	command.current_dir(root);
	if !in_project {
		command
			.arg("--git-dir")
			.arg(hashing.git_dir)
			.arg("--work-tree")
			.arg(root);
	}
	command.arg("hash-object");
	command
}

fn hash_modes(hashing: Hashing<'_>) -> &'static [bool] {
	match hashing.algo {
		HashAlgo::Sha1 => &[true, false],
		HashAlgo::Sha256 => &[false],
	}
}

/// Hashes a project file as Git would hash it on check-in, using the object format of the
/// source repository. Attribute lookup is rooted at the project.
pub fn hash_local_file(
	root: &Path,
	rel: &str,
	path: &Path,
	hashing: Hashing<'_>,
) -> Result<ObjectId> {
	let mut last_error = None;
	for &in_project in hash_modes(hashing) {
		let mut command = hash_command(root, hashing, in_project);
		command.arg("--path").arg(rel).arg(path);
		match run_command(command, "hash-object", None)
			.and_then(|output| ObjectId::parse(&String::from_utf8_lossy(&output)))
		{
			Ok(id) if id.algo() == hashing.algo => return Ok(id),
			Ok(id) => {
				last_error = Some(Error::GitOutput(format!(
					"hash-object returned {id}, which has the wrong object format"
				)));
			}
			Err(error) => last_error = Some(error),
		}
	}
	Err(last_error.unwrap_or_else(|| Error::GitOutput("no hashing mode is available".to_owned())))
}

/// Hashes many project files with one git process. Fails when the batch cannot be guaranteed to
/// behave like [`hash_local_file`]; callers then hash the files one by one.
pub fn hash_local_files(root: &Path, rels: &[&str], hashing: Hashing<'_>) -> Result<Vec<ObjectId>> {
	let in_project = hashing.algo == HashAlgo::Sha1;
	// `--stdin-paths` resolves names against the top of the work tree, so a project that lives in
	// a subdirectory of a larger repository cannot be hashed this way.
	if in_project && !is_worktree_top(root) {
		return Err(Error::GitOutput(
			"the project is not at the top of its work tree".to_owned(),
		));
	}
	let mut command = hash_command(root, hashing, in_project);
	command.arg("--stdin-paths");
	let input = rels.join("\n") + "\n";
	let output = run_command(command, "hash-object (batch)", Some(input.as_bytes()))?;
	let ids = String::from_utf8_lossy(&output)
		.lines()
		.map(ObjectId::parse)
		.collect::<Result<Vec<_>>>()?;
	if ids.len() != rels.len() || ids.iter().any(|id| id.algo() != hashing.algo) {
		return Err(Error::GitOutput("unexpected hash-object output".to_owned()));
	}
	Ok(ids)
}

/// Returns `true` when `root` is outside of any repository or at the top of its work tree.
fn is_worktree_top(root: &Path) -> bool {
	let mut command = git_command();
	command
		.current_dir(root)
		.args(["rev-parse", "--show-prefix"]);
	match run_command(command, "rev-parse --show-prefix", None) {
		Ok(output) => String::from_utf8_lossy(&output).trim().is_empty(),
		Err(_) => true,
	}
}

/// Asks the remote which object format it uses; an empty repository is assumed to be SHA-1.
fn detect_remote_algo(url: &str) -> Result<HashAlgo> {
	for pattern in [Some("HEAD"), None] {
		let mut command = git_command();
		command.arg("ls-remote").arg(url);
		if let Some(pattern) = pattern {
			command.arg(pattern);
		}
		let output = run_command(command, "ls-remote", None)?;
		let text = String::from_utf8_lossy(&output);
		if let Some(first) = text.split_whitespace().next() {
			return HashAlgo::from_hex_len(first.len())
				.ok_or_else(|| Error::GitOutput(format!("unexpected ls-remote hash '{first}'")));
		}
	}
	Ok(HashAlgo::Sha1)
}

/// Parses the single hash and optional peeled tag produced by `git ls-remote`.
fn parse_remote_revision(raw: &[u8]) -> Result<ObjectId> {
	let text = std::str::from_utf8(raw)
		.map_err(|_| Error::GitOutput("ls-remote output is not UTF-8".to_owned()))?;
	let mut lines = text.lines();
	let Some(first) = lines.next() else {
		return Err(Error::GitOutput(
			"the requested remote revision was not found".to_owned(),
		));
	};
	let mut fields = first.split_whitespace();
	let (Some(id), Some(reference), None) = (fields.next(), fields.next(), fields.next()) else {
		return Err(Error::GitOutput(format!(
			"unexpected ls-remote record '{}'",
			first.trim()
		)));
	};
	if reference.ends_with("^{}") {
		return Err(Error::GitOutput(
			"the requested remote revision is not a direct reference".to_owned(),
		));
	}
	let commit = ObjectId::parse(id)?;
	if let Some(peeled) = lines.next() {
		let mut fields = peeled.split_whitespace();
		let (Some(id), Some(reference), None) = (fields.next(), fields.next(), fields.next()) else {
			return Err(Error::GitOutput(format!(
				"unexpected ls-remote record '{}'",
				peeled.trim()
			)));
		};
		if !reference.ends_with("^{}") || lines.next().is_some() {
			return Err(Error::GitOutput(
				"unexpected multiple ls-remote records".to_owned(),
			));
		}
		return ObjectId::parse(id);
	}
	Ok(commit)
}

/// Parses the NUL-separated output of `git diff-tree -r -z --no-renames`.
pub(crate) fn parse_diff_tree(raw: &[u8], remote: &str) -> Result<Vec<TreeChange>> {
	let mut records = raw
		.split(|byte| *byte == 0)
		.filter(|record| !record.is_empty());
	let mut changes = Vec::new();
	while let Some(meta) = records.next() {
		let meta = std::str::from_utf8(meta)
			.map_err(|_| Error::GitOutput("diff-tree metadata is not UTF-8".to_owned()))?;
		let meta = meta.strip_prefix(':').unwrap_or(meta);
		let mut fields = meta.split(' ');
		let (Some(old_mode), Some(new_mode), Some(old_id), Some(new_id), Some(status), None) = (
			fields.next(),
			fields.next(),
			fields.next(),
			fields.next(),
			fields.next(),
			fields.next(),
		) else {
			return Err(Error::GitOutput(format!(
				"malformed diff-tree record '{meta}'"
			)));
		};
		let path = records
			.next()
			.ok_or_else(|| Error::GitOutput("diff-tree record without a path".to_owned()))?;
		let path = std::str::from_utf8(path).map_err(|_| non_utf8_path(path))?;
		if !paths::is_under(path, remote) {
			continue;
		}
		paths::check_repo_path(path)?;
		changes.push(TreeChange {
			path: path.to_owned(),
			status: status.to_owned(),
			old_mode: old_mode.to_owned(),
			new_mode: new_mode.to_owned(),
			old_id: ObjectId::parse(old_id)?,
			new_id: ObjectId::parse(new_id)?,
		});
	}
	Ok(changes)
}

/// Parses the NUL-separated output of `git ls-tree -r -t -z`.
pub(crate) fn parse_repository_tree(raw: &[u8]) -> Result<Vec<RepositoryTreeEntry>> {
	let mut entries = Vec::new();
	for record in raw
		.split(|byte| *byte == 0)
		.filter(|record| !record.is_empty())
	{
		let (meta, name) = split_ls_tree_record(record)?;
		let (mode, object_type, id) = parse_ls_tree_metadata(meta)?;
		// Inspection only reports names, so unlike synchronization it does not require them to
		// be safe to write; what cannot be shown as text is left out and reported.
		let Ok(path) = std::str::from_utf8(name) else {
			log::warn!(
				"skipping an entry with a non-UTF-8 path: {}",
				String::from_utf8_lossy(name)
			);
			continue;
		};
		if !matches!(
			mode,
			"040000" | "100644" | "100664" | "100755" | "120000" | "160000"
		) {
			return Err(Error::GitOutput(format!(
				"unsupported mode {mode} for '{path}'"
			)));
		}
		let expected_type = if mode == "160000" {
			"commit"
		} else if mode == "040000" {
			"tree"
		} else {
			"blob"
		};
		if object_type != expected_type {
			return Err(Error::GitOutput(format!(
				"mode {mode} does not match object type {object_type} for '{path}'"
			)));
		}
		entries.push(RepositoryTreeEntry {
			path: path.to_owned(),
			object_type: object_type.to_owned(),
			mode: mode.to_owned(),
			id: ObjectId::parse(id)?,
		});
	}
	Ok(entries)
}

/// Splits one NUL-terminated `ls-tree` record into its metadata and the raw path bytes.
fn split_ls_tree_record(record: &[u8]) -> Result<(&str, &[u8])> {
	let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
		return Err(Error::GitOutput("ls-tree record without a tab".to_owned()));
	};
	let (meta, name) = record.split_at(tab);
	let name = name.get(1..).unwrap_or_default();
	let meta = std::str::from_utf8(meta)
		.map_err(|_| Error::GitOutput("ls-tree metadata is not UTF-8".to_owned()))?;
	Ok((meta, name))
}

/// The path of an entry that is going to be written to the project: UTF-8 and safe.
fn checked_path(name: &[u8]) -> Result<&str> {
	let path = std::str::from_utf8(name).map_err(|_| non_utf8_path(name))?;
	paths::check_repo_path(path)?;
	Ok(path)
}

fn non_utf8_path(name: &[u8]) -> Error {
	Error::GitOutput(format!(
		"repository entry has a non-UTF-8 path: {}",
		String::from_utf8_lossy(name)
	))
}

/// Parses the mode, object type and object id fields of an `ls-tree` record.
fn parse_ls_tree_metadata(meta: &str) -> Result<(&str, &str, &str)> {
	let mut fields = meta.split(' ');
	match (fields.next(), fields.next(), fields.next(), fields.next()) {
		(Some(mode), Some(object_type), Some(id), None) => Ok((mode, object_type, id)),
		_ => Err(Error::GitOutput(format!(
			"malformed ls-tree record '{meta}'"
		))),
	}
}

/// Parses the NUL-separated output of `git ls-tree -r -z`.
pub(crate) fn parse_ls_tree(raw: &[u8], remote: &str) -> Result<Vec<TreeEntry>> {
	let mut entries = Vec::new();
	for record in raw.split(|byte| *byte == 0).filter(|r| !r.is_empty()) {
		let (meta, name) = split_ls_tree_record(record)?;
		let (mode, _kind, id) = parse_ls_tree_metadata(meta)?;
		let raw_path = std::str::from_utf8(name).map_err(|_| non_utf8_path(name))?;
		if !paths::is_under(raw_path, remote) {
			continue;
		}
		let path = checked_path(name)?;

		let kind = match mode {
			"100644" | "100664" => EntryKind::File { executable: false },
			"100755" => EntryKind::File { executable: true },
			"120000" => EntryKind::Symlink,
			"160000" => EntryKind::Submodule,
			other => {
				return Err(Error::GitOutput(format!(
					"unsupported mode {other} for '{path}'"
				)));
			}
		};
		entries.push(TreeEntry {
			path: path.to_owned(),
			kind,
			id: ObjectId::parse(id)?,
		});
	}
	Ok(entries)
}

#[cfg(test)]
mod tests {
	use super::*;

	const ID_A: &str = "78981922613b2afb6025042ff6bd878ac1994e85";
	const ID_B: &str = "8d14cbf983b3fad683171c9418998d9f68340823";

	#[test]
	fn parses_ls_tree_output() {
		let raw = format!(
			"100755 blob {ID_A}\tsrc/a.txt\0120000 blob {ID_B}\tsrc/link\0160000 commit {ID_A}\tsrc/mod\0100644 blob {ID_A}\tsrcfoo\0"
		);
		let entries = parse_ls_tree(raw.as_bytes(), "src").unwrap();
		let summary: Vec<_> = entries.iter().map(|e| (e.path.as_str(), e.kind)).collect();
		assert_eq!(
			summary,
			vec![
				("src/a.txt", EntryKind::File { executable: true }),
				("src/link", EntryKind::Symlink),
				("src/mod", EntryKind::Submodule),
			]
		);
	}

	#[test]
	fn parses_remote_revisions_and_peeled_tags() {
		let branch = format!("{ID_A}\trefs/heads/main\n");
		assert_eq!(
			parse_remote_revision(branch.as_bytes()).unwrap().as_str(),
			ID_A
		);
		let tag = format!("{ID_A}\trefs/tags/v1\n{ID_B}\trefs/tags/v1^{{}}\n");
		assert_eq!(
			parse_remote_revision(tag.as_bytes()).unwrap().as_str(),
			ID_B
		);
		assert!(parse_remote_revision(b"").is_err());
	}

	#[test]
	fn parses_diff_tree_output() {
		let raw = format!(
			":100644 100755 {ID_A} {ID_B} M\0src/a.txt\0:100644 000000 {ID_A} 0000000000000000000000000000000000000000 D\0src/old.txt\0"
		);
		let changes = parse_diff_tree(raw.as_bytes(), "src").unwrap();
		assert_eq!(changes.len(), 2);
		assert_eq!(changes.first().unwrap().path, "src/a.txt");
		assert_eq!(changes.first().unwrap().status, "M");
		assert_eq!(changes.first().unwrap().new_mode, "100755");
		assert_eq!(changes.get(1).unwrap().status, "D");
	}

	#[test]
	fn parses_complete_repository_tree_output() {
		let raw = format!(
			"040000 tree {ID_A}\tsrc\0100755 blob {ID_B}\tsrc/run.sh\0120000 blob {ID_A}\tsrc/link\0160000 commit {ID_B}\tsrc/mod\0"
		);
		let entries = parse_repository_tree(raw.as_bytes()).unwrap();
		let summary: Vec<_> = entries
			.iter()
			.map(|entry| {
				(
					entry.path.as_str(),
					entry.mode.as_str(),
					entry.object_type.as_str(),
				)
			})
			.collect();
		assert_eq!(
			summary,
			[
				("src", "040000", "tree"),
				("src/run.sh", "100755", "blob"),
				("src/link", "120000", "blob"),
				("src/mod", "160000", "commit"),
			]
		);
	}

	#[test]
	fn rejects_inconsistent_repository_tree_records() {
		let wrong_type = format!("040000 blob {ID_A}\tsrc\0");
		assert!(parse_repository_tree(wrong_type.as_bytes()).is_err());
		let unsupported = format!("100600 blob {ID_A}\tsrc/a\0");
		assert!(parse_repository_tree(unsupported.as_bytes()).is_err());
	}

	#[test]
	fn rejects_dangerous_repository_paths() {
		let raw = format!("100644 blob {ID_A}\t.git/hooks/pre-commit\0");
		assert!(parse_ls_tree(raw.as_bytes(), "").is_err());
	}

	#[test]
	fn parses_batch_headers() {
		let id = ObjectId::parse(ID_A).unwrap();
		assert_eq!(
			parse_batch_header(&format!("{ID_A} blob 12\n"), &id).unwrap(),
			12
		);
		assert!(matches!(
			parse_batch_header(&format!("{ID_A} missing\n"), &id),
			Err(Error::ObjectMissing(_))
		));
		assert!(parse_batch_header("garbage\n", &id).is_err());
	}

	#[cfg(unix)]
	#[test]
	fn large_input_and_output_do_not_deadlock() {
		let mut command = Command::new("cat");
		command.arg("-");
		let data = vec![b'x'; 4 * 1024 * 1024];
		let output = run_command(command, "cat", Some(&data)).unwrap();
		assert_eq!(output.len(), data.len());
	}

	#[test]
	fn repository_trees_keep_unusual_but_valid_names_and_skip_what_is_not_text() {
		let mut raw = format!("100644 blob {ID_A}\tbad\tname\0100644 blob {ID_A}\tok.md\0").into_bytes();
		raw.extend_from_slice(format!("100644 blob {ID_A}\tbroken-").as_bytes());
		raw.extend_from_slice(&[0xff, 0xfe, 0]);
		let entries = parse_repository_tree(&raw).unwrap();
		let paths: Vec<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
		assert_eq!(paths, ["bad\tname", "ok.md"]);
		// Synchronization stays strict about the same names.
		assert!(parse_ls_tree(&raw, "").is_err());
	}
}
