//! Core of git-inter: extracts selected files and directories from remote Git repositories
//! without cloning them. Everything that is not specific to git-inter lives in
//! `git_tools_core`.
//!
//! * [`config`] / [`lock`] – the `.gitinter` configuration and its lock file.
//! * [`layout`] – the names and locations that git-inter keeps inside a project.
//! * [`edit`] – adding and removing sources and artifacts in the configuration file.
//! * [`plan`] – conflict-aware planning of what has to change.
//! * [`sync`] – the orchestration of a whole run.
//! * [`tree`] – read-only repository tree inspection through the blobless cache.
//! * [`inspect`] – fast upstream artifact status without local-file analysis.
//! * [`error`] – the error type of git-inter, which wraps that of the shared core.

pub mod config;
pub mod edit;
pub mod error;
pub mod inspect;
pub mod layout;
pub mod lock;
pub mod plan;
pub mod sync;
pub mod tree;
