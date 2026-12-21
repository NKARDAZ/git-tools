//! Read-only inspection of a configured source repository.
//!
//! The source revision is resolved through the same shallow, blobless cache as synchronization.
//! Only commit and tree objects are needed; file contents are never downloaded.

use std::io::{self, Write};
use std::path::PathBuf;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::lock::Lock;
use crate::sync::{cache_directory, project_root, resolve_commit};
use git_tools_core::git::resolve_repository;
use git_tools_core::git::{GitRepo, RepositoryTreeEntry};
use git_tools_core::journal::RunLock;
use git_tools_core::object::ObjectId;
use git_tools_core::workspace::{ensure_ignored_directory, ensure_real_directory, resolve_path};

use git_tools_core::error::Error as ToolsError;

use crate::layout::STATE;

/// Options of one `tree` invocation.
#[derive(Debug, Clone)]
pub struct TreeOptions {
	pub config_path: PathBuf,
	pub lock_path: PathBuf,
	pub source: String,
	/// Use the source commit recorded in the lock file instead of resolving its revision.
	pub locked: bool,
	/// Overrides the configured repository cache directory.
	pub cache_dir: Option<PathBuf>,
}

/// A repository tree at one resolved commit.
#[derive(Debug)]
pub struct TreeReport {
	pub source: String,
	pub commit: ObjectId,
	pub entries: Vec<RepositoryTreeEntry>,
}

/// Resolves a source and lists its complete tree without downloading file contents.
pub fn inspect(options: &TreeOptions) -> Result<TreeReport> {
	let config_path = resolve_path(&options.config_path)?;
	let lock_path = resolve_path(&options.lock_path)?;
	let root = ensure_real_directory(&project_root(&config_path))?;
	let _run_lock = RunLock::acquire(&root, STATE)?;
	let config = Config::load(&config_path)?;
	let lock = Lock::load(&lock_path)?;
	let source = config
		.sources
		.get(&options.source)
		.ok_or_else(|| Error::Config(format!("unknown source '{}'", options.source)))?;
	let cache_dir = cache_directory(&root, &config, options.cache_dir.as_ref())?;
	ensure_ignored_directory(&cache_dir)?;
	let url = resolve_repository(&root, &source.repository);
	let locked_commit = lock.sources.get(&options.source);
	let repo = GitRepo::open(
		&cache_dir.join(&options.source),
		&url,
		source.commit.as_ref().or(locked_commit),
	)?;
	let commit = resolve_commit(
		&repo,
		&options.source,
		source,
		locked_commit,
		options.locked,
	)?;
	let entries = repo.list_repository_tree(&commit)?;
	Ok(TreeReport {
		source: options.source.clone(),
		commit,
		entries,
	})
}

/// Writes one `mode<TAB>path` line per entry; the commit is reported separately by the caller.
pub fn write_text<W: Write>(report: &TreeReport, mut output: W) -> Result<()> {
	for entry in &report.entries {
		writeln!(output, "{}\t{}", entry.mode, entry.path).map_err(output_io)?;
	}
	Ok(())
}

/// Writes the stable, machine-readable representation of a tree report.
pub fn write_json<W: Write>(report: &TreeReport, mut output: W) -> Result<()> {
	write!(output, "{{\n  \"schema_version\": 1,\n  \"source\": ").map_err(output_io)?;
	write_json_string(&report.source, &mut output)?;
	write!(output, ",\n  \"commit\": ").map_err(output_io)?;
	write_json_string(report.commit.as_str(), &mut output)?;
	output
		.write_all(b",\n  \"entries\": [")
		.map_err(output_io)?;
	for (index, entry) in report.entries.iter().enumerate() {
		if index > 0 {
			output.write_all(b",").map_err(output_io)?;
		}
		output
			.write_all(b"\n    {\n      \"path\": ")
			.map_err(output_io)?;
		write_json_string(&entry.path, &mut output)?;
		output
			.write_all(b",\n      \"kind\": ")
			.map_err(output_io)?;
		write_json_string(entry_kind(entry), &mut output)?;
		output
			.write_all(b",\n      \"mode\": ")
			.map_err(output_io)?;
		write_json_string(&entry.mode, &mut output)?;
		output.write_all(b",\n      \"id\": ").map_err(output_io)?;
		write_json_string(entry.id.as_str(), &mut output)?;
		output.write_all(b"\n    }").map_err(output_io)?;
	}
	if report.entries.is_empty() {
		output
			.write_all(b"],\n  \"entry_count\": 0\n}\n")
			.map_err(output_io)
	} else {
		writeln!(
			output,
			"\n  ],\n  \"entry_count\": {}\n}}",
			report.entries.len()
		)
		.map_err(output_io)
	}
}

fn entry_kind(entry: &RepositoryTreeEntry) -> &'static str {
	match entry.mode.as_str() {
		"040000" => "directory",
		"120000" => "symlink",
		"160000" => "submodule",
		_ => "file",
	}
}

fn output_io(error: io::Error) -> Error {
	Error::from(ToolsError::GitOutput(format!(
		"cannot write the tree: {error}"
	)))
}

/// Writes one JSON string, including escapes required for arbitrary valid UTF-8 paths.
fn write_json_string<W: Write>(value: &str, mut output: W) -> Result<()> {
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
	use std::fs;
	use std::process::Command;

	const ID: &str = "78981922613b2afb6025042ff6bd878ac1994e85";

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
				&["commit", "-q", "--allow-empty", "-m", "tree"],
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

		fn configure(&self, commit: Option<&ObjectId>) {
			let repository = self.remote.to_string_lossy().replace('\\', "/");
			let pin = commit.map_or_else(String::new, |commit| format!(" commit = \"{commit}\"\n"));
			fs::write(
				self.project.join(".gitinter"),
				format!("[source \"up\"]\n repository = \"{repository}\"\n branch = \"main\"\n{pin}"),
			)
			.unwrap();
		}

		fn inspect(&self, locked: bool) -> Result<TreeReport> {
			inspect(&TreeOptions {
				config_path: self.project.join(".gitinter"),
				lock_path: self.project.join(".gitinter.lock"),
				source: "up".to_owned(),
				locked,
				cache_dir: None,
			})
		}
	}

	fn git(dir: &std::path::Path, args: &[&str]) {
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

	fn entry(path: &str, mode: &str) -> RepositoryTreeEntry {
		RepositoryTreeEntry {
			path: path.to_owned(),
			object_type: if mode == "040000" { "tree" } else { "blob" }.to_owned(),
			mode: mode.to_owned(),
			id: ObjectId::parse(ID).unwrap(),
		}
	}

	#[test]
	fn inspects_directories_and_special_entries_through_the_blobless_cache() {
		let fx = Fixture::new();
		fx.put("README.md", "readme");
		fx.put("design/icons/logo.svg", "<svg/>");
		#[cfg(unix)]
		std::os::unix::fs::symlink("README.md", fx.remote.join("read-me")).unwrap();
		let commit = fx.commit();
		fx.configure(None);

		let report = fx.inspect(false).unwrap();
		assert_eq!(report.commit, commit);
		let entries: Vec<_> = report
			.entries
			.iter()
			.map(|entry| (entry.path.as_str(), entry_kind(entry)))
			.collect();
		assert!(entries.contains(&("design", "directory")));
		assert!(entries.contains(&("design/icons", "directory")));
		assert!(entries.contains(&("design/icons/logo.svg", "file")));
		assert!(entries.contains(&("README.md", "file")));
		#[cfg(unix)]
		assert!(entries.contains(&("read-me", "symlink")));

		let cache = fx.project.join(".git-inter/cache/up/git");
		let output = Command::new("git")
			.arg("--git-dir")
			.arg(&cache)
			.args(["config", "--get", "remote.origin.partialclonefilter"])
			.output()
			.unwrap();
		assert!(output.status.success());
		assert_eq!(
			String::from_utf8(output.stdout).unwrap().trim(),
			"blob:none"
		);

		let blob = report
			.entries
			.iter()
			.find(|entry| entry.path == "README.md")
			.unwrap();
		let output = Command::new("git")
			.arg("--git-dir")
			.arg(cache)
			.args(["cat-file", "--batch-check"])
			.stdin(std::process::Stdio::piped())
			.stdout(std::process::Stdio::piped())
			.env("GIT_ALLOW_PROTOCOL", "")
			.spawn()
			.and_then(|mut child| {
				use std::io::Write as _;
				writeln!(child.stdin.as_mut().unwrap(), "{}", blob.id)?;
				child.wait_with_output()
			})
			.unwrap();
		let check = String::from_utf8(output.stdout).unwrap();
		if check.ends_with(" missing\n") {
			assert!(!output.status.success());
		} else {
			assert!(output.status.success());
			assert!(
				check.contains(" blob "),
				"unexpected cat-file output: {check}"
			);
		}
	}

	#[test]
	fn uses_a_pinned_commit_and_can_read_the_locked_commit() {
		let fx = Fixture::new();
		fx.put("old.txt", "old");
		let old = fx.commit();
		fx.put("new.txt", "new");
		let new = fx.commit();
		fx.configure(Some(&old));
		assert_eq!(fx.inspect(false).unwrap().commit, old);

		fx.configure(None);
		assert_eq!(fx.inspect(false).unwrap().commit, new);
		assert!(matches!(fx.inspect(true), Err(Error::LockMismatch(_))));
		let lock = format!("[source \"up\"]\n commit = \"{old}\"\n");
		fs::write(fx.project.join(".gitinter.lock"), lock).unwrap();
		assert_eq!(fx.inspect(true).unwrap().commit, old);
	}

	#[test]
	fn serializes_a_stable_tree_json_document() {
		let report = TreeReport {
			source: "graphics".to_owned(),
			commit: ObjectId::parse(ID).unwrap(),
			entries: vec![
				entry("design", "040000"),
				entry("design/a\"b.txt", "100755"),
				entry("link", "120000"),
			],
		};
		let mut output = Vec::new();
		write_json(&report, &mut output).unwrap();
		let text = String::from_utf8(output).unwrap();
		assert!(text.contains("\"schema_version\": 1"));
		assert!(text.contains("\"source\": \"graphics\""));
		assert!(text.contains("\"commit\": \"78981922613b2afb6025042ff6bd878ac1994e85\""));
		assert!(text.contains("\"path\": \"design/a\\\"b.txt\""));
		assert!(text.contains("\"kind\": \"directory\""));
		assert!(text.contains("\"kind\": \"file\""));
		assert!(text.contains("\"kind\": \"symlink\""));
		assert!(text.contains("\"mode\": \"100755\""));
		assert!(text.contains("\"entry_count\": 3"));
	}

	#[test]
	fn serializes_an_empty_tree() {
		let report = TreeReport {
			source: "empty".to_owned(),
			commit: ObjectId::parse(ID).unwrap(),
			entries: Vec::new(),
		};
		let mut output = Vec::new();
		write_json(&report, &mut output).unwrap();
		assert_eq!(
			String::from_utf8(output).unwrap(),
			format!(
				"{{\n  \"schema_version\": 1,\n  \"source\": \"empty\",\n  \"commit\": \"{ID}\",\n  \"entries\": [],\n  \"entry_count\": 0\n}}\n"
			)
		);
	}

	#[test]
	fn plain_output_is_one_mode_and_path_per_line() {
		let report = TreeReport {
			source: "s".to_owned(),
			commit: ObjectId::parse(ID).unwrap(),
			entries: vec![entry("design", "040000"), entry("design/a.txt", "100644")],
		};
		let mut output = Vec::new();
		write_text(&report, &mut output).unwrap();
		assert_eq!(
			String::from_utf8(output).unwrap(),
			"040000\tdesign\n100644\tdesign/a.txt\n"
		);
	}
}
