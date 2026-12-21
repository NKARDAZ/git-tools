//! Error type of git-inter.

use std::io;
use std::path::PathBuf;

use git_tools_core::error::Error as ToolsError;
use thiserror::Error;

/// Convenient result alias used across the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// All failures that can occur while reading the configuration, planning or synchronizing.
#[derive(Debug, Error)]
pub enum Error {
	/// A failure of the shared core: files, git, paths, the recovery journal.
	#[error(transparent)]
	Tools(#[from] ToolsError),

	/// The configuration is syntactically valid but semantically wrong.
	#[error("invalid configuration: {0}")]
	Config(String),

	/// An artifact points to a path that exists neither upstream nor in the previously synced state.
	#[error("path '{path}' was not found in source '{source_name}' at commit {commit}")]
	RemotePathNotFound {
		/// The source the artifact belongs to.
		source_name: String,
		/// The repository path that is missing.
		path: String,
		/// The commit that was searched.
		commit: String,
	},

	/// A repository tree contains a submodule, which cannot be extracted.
	#[error(
		"'{path}' of source '{source_name}' is a submodule, which cannot be extracted; narrow the artifact so that it does not include it"
	)]
	Submodule {
		/// The source the artifact belongs to.
		source_name: String,
		/// The repository path of the submodule.
		path: String,
	},

	/// The lock file does not match the configuration while `--locked` was requested.
	#[error("lock file is out of sync with the configuration: {0}")]
	LockMismatch(String),

	/// Local changes were found and the `reject` policy forbids touching them.
	#[error("sync rejected, local changes were detected (nothing was written):\n{}", format_list(.0))]
	Rejected(Vec<String>),
}

impl Error {
	/// Builds a `map_err` adapter that attaches `path` to an [`io::Error`].
	pub fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
		let adapt = ToolsError::io(path);
		move |source| Self::Tools(adapt(source))
	}
}

fn format_list(items: &[String]) -> String {
	items
		.iter()
		.map(|item| format!("  - {item}"))
		.collect::<Vec<_>>()
		.join("\n")
}
