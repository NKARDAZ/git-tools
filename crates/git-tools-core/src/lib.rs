//! Shared core of the git-tools family. It holds everything that does not belong to one tool
//! in particular, so that every tool of the family can build on the same, carefully tested base.
//!
//! * [`gitconfig`] – parser and writer of the git-config-like file syntax.
//! * [`object`] – object ids and blob hashing for SHA-1 and SHA-256 repositories.
//! * [`paths`] – validation and normalization of repository and project paths.
//! * [`git`] – the `git` command line wrapper (shallow blobless fetches, tree listing, blobs).
//! * [`backend`] – strategies that deliver file contents (`objects`, `sparse-checkout`).
//! * [`workspace`] – inspection and atomic modification of the local project directory.
//! * [`journal`] – recovery journal and project lock that make a run atomic.
//! * [`error`] – the error type of all of the above.

pub mod backend;
pub mod error;
pub mod git;
pub mod gitconfig;
pub mod journal;
pub mod object;
pub mod paths;
pub mod workspace;
