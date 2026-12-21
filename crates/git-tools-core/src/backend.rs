//! Backends that deliver file contents for entries selected by the planner.
//!
//! * [`ObjectsProvider`] downloads exactly the needed blobs in one batch and streams them out of
//!   `git cat-file --batch`.
//! * [`SparseProvider`] materializes selected paths in a scratch sparse work tree, then reads
//!   their original blobs so smudge filters and line-ending conversion cannot alter the output.

use std::collections::BTreeSet;
use std::io::Write;

use crate::error::Result;
use crate::git::{BlobReader, GitRepo, TreeEntry};
use crate::object::ObjectId;

/// Source of file contents for already planned entries.
pub trait ContentProvider {
	/// Called once with every entry that is going to be written, so that content can be
	/// fetched in a single batch.
	fn prepare(&mut self, entries: &[&TreeEntry]) -> Result<()>;

	/// Streams the content of `entry` into `out`. For symlinks the content is the link target.
	fn copy_to<W: Write>(&mut self, entry: &TreeEntry, out: &mut W) -> Result<()>;
}

/// Backend that fetches blobs by id.
#[derive(Debug)]
pub struct ObjectsProvider<'a> {
	repo: &'a GitRepo,
	reader: Option<BlobReader>,
}

impl<'a> ObjectsProvider<'a> {
	/// Reads the blobs of the given cache repository.
	pub fn new(repo: &'a GitRepo) -> Self {
		Self { repo, reader: None }
	}
}

impl ContentProvider for ObjectsProvider<'_> {
	fn prepare(&mut self, entries: &[&TreeEntry]) -> Result<()> {
		let unique: BTreeSet<&ObjectId> = entries.iter().map(|entry| &entry.id).collect();
		let ids: Vec<ObjectId> = unique.into_iter().cloned().collect();
		log::debug!("downloading {} blob(s)", ids.len());
		if let Err(error) = self.repo.fetch_blobs(&ids) {
			// Correctness is preserved: git fetches missing blobs lazily, one by one.
			log::warn!("batch download failed ({error}); falling back to on-demand fetching");
		}
		Ok(())
	}

	fn copy_to<W: Write>(&mut self, entry: &TreeEntry, out: &mut W) -> Result<()> {
		let reader = match &mut self.reader {
			Some(reader) => reader,
			slot @ None => slot.insert(self.repo.blob_reader()?),
		};
		reader.read_into(&entry.id, out)
	}
}

/// Backend that relies on git's sparse checkout.
#[derive(Debug)]
pub struct SparseProvider<'a> {
	repo: &'a GitRepo,
	commit: &'a ObjectId,
	reader: Option<BlobReader>,
}

impl<'a> SparseProvider<'a> {
	/// Materializes the paths of `commit` in the scratch work tree of the given repository.
	pub fn new(repo: &'a GitRepo, commit: &'a ObjectId) -> Self {
		Self {
			repo,
			commit,
			reader: None,
		}
	}
}

impl ContentProvider for SparseProvider<'_> {
	fn prepare(&mut self, entries: &[&TreeEntry]) -> Result<()> {
		let patterns: Vec<String> = entries
			.iter()
			.map(|entry| sparse_pattern(&entry.path))
			.collect();
		self.repo.checkout_sparse(self.commit, &patterns)?;
		Ok(())
	}

	fn copy_to<W: Write>(&mut self, entry: &TreeEntry, out: &mut W) -> Result<()> {
		let reader = match &mut self.reader {
			Some(reader) => reader,
			slot @ None => slot.insert(self.repo.blob_reader()?),
		};
		reader.read_into(&entry.id, out)
	}
}

/// Builds an anchored, escaped no-cone sparse-checkout pattern for an exact path.
pub fn sparse_pattern(path: &str) -> String {
	let mut pattern = String::with_capacity(path.len() + 1);
	pattern.push('/');
	for character in path.chars() {
		if matches!(character, '\\' | '*' | '?' | '[' | ' ') {
			pattern.push('\\');
		}
		pattern.push(character);
	}
	pattern
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn escapes_sparse_patterns() {
		assert_eq!(sparse_pattern("src/a.rs"), "/src/a.rs");
		assert_eq!(sparse_pattern("a b/c*d"), "/a\\ b/c\\*d");
	}
}
