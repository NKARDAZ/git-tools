//! Names and locations that belong to git-inter inside a project.

use git_tools_core::journal::StateDir;
use git_tools_core::paths;

use crate::error::Result;

/// The directory in which git-inter keeps its journal, project lock and repository cache.
pub const STATE: StateDir = StateDir::new(".git-inter");

/// Where repositories are cached when the configuration does not say otherwise.
pub const DEFAULT_CACHE_DIR: &str = ".git-inter/cache";

/// Normalizes a project-relative target path; `.git` and git-inter's own directory are reserved.
pub fn normalize_local(raw: &str) -> Result<String> {
	Ok(paths::normalize_local_reserving(raw, &[STATE.name()])?)
}
