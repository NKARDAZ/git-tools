//! Error type of the shared core.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Convenient result alias used across the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// All failures that can occur while talking to git or touching the project directory.
#[derive(Debug, Error)]
pub enum Error {
	/// A filesystem operation failed.
	#[error("I/O error at '{}': {source}", path.display())]
	Io {
		/// The path the operation was applied to.
		path: PathBuf,
		/// The underlying failure.
		#[source]
		source: io::Error,
	},

	/// A configuration or lock file is syntactically invalid.
	#[error("{}:{line}: {message}", path.display())]
	Syntax {
		/// The file that could not be parsed.
		path: PathBuf,
		/// The 1-based line of the problem.
		line: usize,
		/// What is wrong with the line.
		message: String,
	},

	/// A repository or local path failed validation.
	#[error("invalid path '{path}': {reason}")]
	InvalidPath {
		/// The rejected path as it was written.
		path: String,
		/// Why it was rejected.
		reason: &'static str,
	},

	/// A string is not a full hexadecimal object id.
	#[error("invalid object id '{0}': expected a full hexadecimal SHA-1 or SHA-256 hash")]
	InvalidObjectId(String),

	/// Spawning git or exchanging data with it failed.
	#[error("cannot communicate with git: {0}")]
	GitIo(#[source] io::Error),

	/// A git command exited with a non-zero status.
	#[error("`git {command}` failed ({status}): {stderr}")]
	Git {
		/// A label of the command (credentials are never part of it).
		command: String,
		/// The exit status.
		status: String,
		/// What git reported.
		stderr: String,
	},

	/// Git produced output that this tool does not understand.
	#[error("unexpected git output: {0}")]
	GitOutput(String),

	/// The cached repository uses another object format than the requested commit.
	#[error(
		"the cache of source '{0}' uses a different object format (SHA-1/SHA-256) than the repository; delete the cache directory of this source"
	)]
	ObjectFormatMismatch(String),

	/// An object requested from the cache repository does not exist.
	#[error("object {0} is missing in the cache repository")]
	ObjectMissing(String),

	/// A local path is occupied by an entry of an incompatible kind (for example a directory).
	#[error(
		"local path '{0}' is occupied by an incompatible filesystem entry; remove it manually or choose another conflict policy"
	)]
	PathBlocked(String),

	/// The recovery journal is incomplete, unreadable or does not belong to this project.
	#[error("{0}")]
	Journal(String),

	/// Another process is working in the same project.
	#[error(
		"another process (pid {owner}) is working in this project; if no such process is running, delete '{}'",
		path.display()
	)]
	Busy {
		/// The lock file that is held.
		path: PathBuf,
		/// The process id that was written into it.
		owner: String,
	},
}

impl Error {
	/// Builds a `map_err` adapter that attaches `path` to an [`io::Error`].
	pub fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
		let path = path.into();
		move |source| Self::Io { path, source }
	}
}
