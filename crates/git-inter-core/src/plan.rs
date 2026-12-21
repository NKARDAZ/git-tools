//! Planning of a single artifact: decides, without writing anything, what has to be created,
//! updated, deleted, preserved or rejected.
//!
//! Three states are compared for every file:
//!
//! * **upstream** – the entry at the commit that is being synchronized,
//! * **base** – the entry at the previously synchronized (locked) commit, if known,
//! * **local** – what currently lies in the project directory.
//!
//! A local file counts as *modified* when it exists and differs from the base. Without a base
//! (first sync) every existing file that differs from upstream counts as modified. A file that
//! already equals upstream is never a conflict.
//!
//! The base is the tree of the locked commit, corrected for paths whose local changes were
//! preserved earlier: for those the lock file keeps what was really synchronized (see
//! [`BaseSnapshot`]).
//!
//! When upstream turns a file into a directory (or the other way round) the obstructing entry is
//! replaced as one unit: it is deleted automatically only if it still equals the base, otherwise
//! the conflict policy decides, and its descendants follow that decision.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::config::ConflictPolicy;
use git_tools_core::error::Error as ToolsError;

use crate::error::{Error, Result};
use crate::lock::HeldEntry;
use git_tools_core::git::{EntryKind, Hashing, TreeEntry};
use git_tools_core::object::ObjectId;
use git_tools_core::paths;
use git_tools_core::workspace::{LocalEntry, LocalState, Obstruction, ObstructionKind, Workspace};

/// Everything the planner needs to know about one artifact.
#[derive(Debug, Clone, Copy)]
pub struct ArtifactSpec<'a> {
	pub source: &'a str,
	pub commit: &'a ObjectId,
	pub remote: &'a str,
	pub local: &'a str,
	pub policy: ConflictPolicy,
	pub hashing: Hashing<'a>,
}

/// The previously synchronized state of an artifact.
#[derive(Debug, Clone, Copy)]
pub struct BaseSnapshot<'a> {
	/// The listing of the locked commit.
	pub entries: &'a [TreeEntry],
	/// Project paths whose base is older than the locked commit …
	pub held_roots: &'a [String],
	/// … together with what that older base contained below them.
	pub held: &'a [HeldEntry],
}

impl<'a> BaseSnapshot<'a> {
	/// A base without preserved paths.
	pub fn plain(entries: &'a [TreeEntry]) -> Self {
		Self {
			entries,
			held_roots: &[],
			held: &[],
		}
	}
}

/// Why a file is going to be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
	/// The file does not exist locally.
	Create,
	/// The file exists, was not modified locally and differs from upstream.
	Update,
	/// The file was modified locally and the `overwrite` policy replaces it.
	Overwrite,
}

/// A file to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedWrite {
	pub entry: TreeEntry,
	pub local: String,
	pub kind: WriteKind,
}

/// A local change that the `reject` policy refuses to touch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
	pub path: String,
	pub reason: &'static str,
}

/// The outcome of planning one artifact.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ArtifactPlan {
	pub writes: Vec<PlannedWrite>,
	pub deletes: Vec<String>,
	pub preserved: Vec<String>,
	pub rejected: Vec<Rejection>,
	pub unchanged: usize,
	/// Every project path that the upstream tree maps to, whether or not it changes.
	pub claimed: Vec<String>,
	/// Preserved paths whose base must stay at the state that was synchronized before …
	pub held_roots: Vec<String>,
	/// … and the base entries below them.
	pub held: Vec<HeldEntry>,
}

const REASON_MODIFIED: &str = "modified locally";
const REASON_BLOCKED: &str = "occupied by an incompatible entry";
const REASON_DELETED_UPSTREAM: &str = "modified locally but removed upstream";

type BaseMap<'a> = BTreeMap<String, Cow<'a, TreeEntry>>;

/// Rejects entries that would end up at the same place on a case-insensitive filesystem, or
/// where one entry would have to be both a file and a directory.
pub(crate) fn register_local_path(seen: &mut BTreeSet<String>, local: &str) -> Result<()> {
	let folded = paths::fold(local);
	let mut collision = seen.contains(&folded);
	let mut ancestor = paths::parent(&folded);
	while !collision && !ancestor.is_empty() {
		collision = seen.contains(ancestor);
		ancestor = paths::parent(ancestor);
	}
	if !collision {
		let prefix = format!("{folded}/");
		collision = seen
			.range(prefix.clone()..)
			.next()
			.is_some_and(|next| next.starts_with(&prefix));
	}
	if collision {
		return Err(Error::Config(format!(
			"repository entries map to colliding local paths ('{local}' collides with another entry)"
		)));
	}
	seen.insert(folded);
	Ok(())
}

/// Maps repository entries to project paths.
///
/// A submodule in the *upstream* tree is an error, never silently skipped: otherwise the lock
/// would advance past content that was not synchronized, and a submodule that replaced a
/// synchronized file would make that file look removed. The tree of the base is only used to
/// find what was synchronized, so a submodule there is ignored.
fn reject_submodule(spec: &ArtifactSpec<'_>, entry: &TreeEntry, upstream: bool) -> Result<()> {
	if !upstream {
		return Ok(());
	}
	Err(Error::Submodule {
		source_name: spec.source.to_owned(),
		path: entry.path.clone(),
	})
}

fn map_entries<'a>(
	spec: &ArtifactSpec<'_>,
	entries: &'a [TreeEntry],
	upstream: bool,
) -> Result<BTreeMap<String, &'a TreeEntry>> {
	let mut mapped = BTreeMap::new();
	let mut seen = BTreeSet::new();
	for entry in entries {
		if entry.kind == EntryKind::Submodule {
			reject_submodule(spec, entry, upstream)?;
			continue;
		}
		let local = paths::map_to_local(spec.remote, spec.local, &entry.path).ok_or_else(|| {
			Error::from(ToolsError::GitOutput(format!(
				"entry '{}' is outside of the requested path '{}'",
				entry.path, spec.remote
			)))
		})?;
		if local.is_empty() {
			return Err(Error::Config(format!(
				"'{}' of source '{}' is a file, so its `local` path must not be empty",
				spec.remote, spec.source
			)));
		}
		register_local_path(&mut seen, &local)?;
		mapped.insert(local, entry);
	}
	Ok(mapped)
}

/// The tree of the locked commit with the held paths put back to what was really synchronized.
fn build_base<'a>(spec: &ArtifactSpec<'_>, snapshot: BaseSnapshot<'a>) -> Result<BaseMap<'a>> {
	let mut base: BaseMap<'a> = map_entries(spec, snapshot.entries, false)?
		.into_iter()
		.map(|(local, entry)| (local, Cow::Borrowed(entry)))
		.collect();
	for root in snapshot.held_roots {
		let doomed: Vec<String> = keys_under(&base, root).cloned().collect();
		for local in doomed {
			base.remove(&local);
		}
	}
	for held in snapshot.held {
		if !paths::is_under(&held.path, spec.local) {
			continue;
		}
		base.insert(
			held.path.clone(),
			Cow::Owned(TreeEntry {
				path: held.path.clone(),
				kind: held.kind,
				id: held.id.clone(),
			}),
		);
	}
	Ok(base)
}

/// Keys of `map` that are `root` or lie below it.
fn keys_under<'m, V>(
	map: &'m BTreeMap<String, V>,
	root: &'m str,
) -> impl Iterator<Item = &'m String> {
	map
		.range::<str, _>((std::ops::Bound::Included(root), std::ops::Bound::Unbounded))
		.map(|(key, _)| key)
		.take_while(move |key| key.starts_with(root))
		.filter(move |key| paths::is_under(key, root))
}

/// The directories strictly between `root` and the given files.
fn directories_of(files: &BTreeSet<&str>, root: &str) -> BTreeSet<String> {
	let mut directories = BTreeSet::new();
	for file in files {
		let mut current = paths::parent(file);
		while current != root && !current.is_empty() && directories.insert(current.to_owned()) {
			current = paths::parent(current);
		}
	}
	directories
}

/// Whether `path` or one of its ancestors is in `roots`.
fn covers(roots: &BTreeSet<String>, path: &str) -> bool {
	let mut current = path;
	loop {
		if roots.contains(current) {
			return true;
		}
		if current.is_empty() {
			return false;
		}
		current = paths::parent(current);
	}
}

struct Planner<'a> {
	spec: ArtifactSpec<'a>,
	workspace: &'a Workspace,
	upstream: BTreeMap<String, &'a TreeEntry>,
	base: Option<BaseMap<'a>>,
	plan: ArtifactPlan,
	/// Paths that are going to be deleted; their descendants are handled as part of them.
	deleted: BTreeSet<String>,
	/// Paths that stay untouched because of a conflict; so do their descendants.
	skipped: BTreeSet<String>,
}

impl Planner<'_> {
	fn state(&self, local: &str) -> Result<LocalState> {
		Ok(self.workspace.inspect(local, self.spec.hashing)?)
	}

	fn base_entry(&self, local: &str) -> Option<&TreeEntry> {
		self
			.base
			.as_ref()
			.and_then(|base| base.get(local))
			.map(AsRef::as_ref)
	}

	/// Whether `path` still holds exactly the file or link that the base recorded for it.
	fn matches_base(&self, path: &str) -> Result<bool> {
		Ok(match (self.base_entry(path), self.state(path)?) {
			(Some(base_entry), LocalState::Entry(current)) => current.matches(base_entry),
			_ => false,
		})
	}

	/// Applies the conflict policy; returns `true` when the operation may proceed.
	fn decide(&mut self, path: &str, reason: &'static str) -> bool {
		match self.spec.policy {
			ConflictPolicy::Overwrite => return true,
			ConflictPolicy::Preserve => self.plan.preserved.push(path.to_owned()),
			ConflictPolicy::Reject => self.plan.rejected.push(Rejection {
				path: path.to_owned(),
				reason,
			}),
		}
		self.skipped.insert(path.to_owned());
		false
	}

	fn schedule_write(&mut self, entry: &TreeEntry, local: &str, kind: WriteKind) {
		self.plan.writes.push(PlannedWrite {
			entry: entry.clone(),
			local: local.to_owned(),
			kind,
		});
	}

	fn schedule_delete(&mut self, local: &str) {
		self.plan.deletes.push(local.to_owned());
		self.deleted.insert(local.to_owned());
	}

	fn refuse_special(&mut self, local: &str) -> Result<()> {
		if self.spec.policy == ConflictPolicy::Overwrite {
			return Err(ToolsError::PathBlocked(local.to_owned()).into());
		}
		self.decide(local, REASON_BLOCKED);
		Ok(())
	}

	fn plan_upstream(&mut self) -> Result<()> {
		let upstream = std::mem::take(&mut self.upstream);
		let result = upstream
			.iter()
			.try_for_each(|(local, entry)| self.plan_upstream_entry(entry, local));
		self.upstream = upstream;
		result
	}

	fn plan_upstream_entry(&mut self, entry: &TreeEntry, local: &str) -> Result<()> {
		if covers(&self.skipped, local) {
			return Ok(());
		}
		match self.state(local)? {
			LocalState::Missing => self.schedule_write(entry, local, WriteKind::Create),
			LocalState::Entry(current) => self.plan_entry(entry, local, &current),
			LocalState::Directory => self.plan_directory(entry, local)?,
			LocalState::Special => self.refuse_special(local)?,
			LocalState::Obstructed(obstruction) => self.plan_obstructed(entry, local, &obstruction)?,
		}
		Ok(())
	}

	fn plan_entry(&mut self, entry: &TreeEntry, local: &str, current: &LocalEntry) {
		if current.matches(entry) {
			self.plan.unchanged += 1;
		} else if self
			.base_entry(local)
			.is_some_and(|base| current.matches(base))
		{
			self.schedule_write(entry, local, WriteKind::Update);
		} else if self.decide(local, REASON_MODIFIED) {
			self.schedule_write(entry, local, WriteKind::Overwrite);
		}
	}

	/// A directory occupies the path of an upstream file.
	fn plan_directory(&mut self, entry: &TreeEntry, local: &str) -> Result<()> {
		let unmodified = self.directory_matches_base(local)?;
		if !unmodified && !self.decide(local, REASON_BLOCKED) {
			return Ok(());
		}
		self.schedule_delete(local);
		let kind = if unmodified {
			WriteKind::Update
		} else {
			WriteKind::Overwrite
		};
		self.schedule_write(entry, local, kind);
		Ok(())
	}

	/// Whether the directory holds exactly the unmodified base entries and nothing else.
	fn directory_matches_base(&self, local: &str) -> Result<bool> {
		let Some(base) = &self.base else {
			return Ok(false);
		};
		let expected: BTreeSet<&str> = keys_under(base, local).map(String::as_str).collect();
		if expected.is_empty() {
			return Ok(false);
		}
		let Some(actual) = self.workspace.list_files(local)? else {
			return Ok(false);
		};
		// Empty directories count too: a directory that only the user created is a local addition.
		let expected_directories = directories_of(&expected, local);
		let same_files = actual.files.len() == expected.len()
			&& actual
				.files
				.iter()
				.all(|path| expected.contains(path.as_str()));
		if !same_files || actual.directories != expected_directories {
			return Ok(false);
		}
		actual.files.iter().try_fold(true, |all, path| {
			Ok::<_, Error>(all && self.matches_base(path)?)
		})
	}

	/// An ancestor of an upstream file is not a directory locally.
	fn plan_obstructed(
		&mut self,
		entry: &TreeEntry,
		local: &str,
		obstruction: &Obstruction,
	) -> Result<()> {
		if !covers(&self.deleted, &obstruction.path) {
			self.resolve_obstruction(obstruction)?;
		}
		if covers(&self.deleted, &obstruction.path) {
			self.schedule_write(entry, local, WriteKind::Create);
		}
		Ok(())
	}

	fn resolve_obstruction(&mut self, obstruction: &Obstruction) -> Result<()> {
		let path = obstruction.path.as_str();
		if obstruction.kind == ObstructionKind::Unsafe {
			return self.refuse_special(path);
		}
		if self.matches_base(path)? || self.decide(path, REASON_BLOCKED) {
			self.schedule_delete(path);
		}
		Ok(())
	}

	fn plan_removed(&mut self) -> Result<()> {
		let Some(base) = self.base.take() else {
			return Ok(());
		};
		let result = base
			.iter()
			.try_for_each(|(local, base_entry)| self.plan_removed_entry(local, base_entry));
		self.base = Some(base);
		result
	}

	fn plan_removed_entry(&mut self, local: &str, base_entry: &TreeEntry) -> Result<()> {
		if self.upstream.contains_key(local)
			|| covers(&self.deleted, local)
			|| covers(&self.skipped, local)
		{
			return Ok(());
		}
		match self.state(local)? {
			LocalState::Missing => {}
			LocalState::Entry(current) => self.plan_removed_file(local, &current, base_entry),
			LocalState::Directory | LocalState::Special => self.leave_replaced(local),
			LocalState::Obstructed(obstruction) => warn_if_unsafe(local, &obstruction),
		}
		Ok(())
	}

	fn plan_removed_file(&mut self, local: &str, current: &LocalEntry, base_entry: &TreeEntry) {
		if current.matches(base_entry) || self.decide(local, REASON_DELETED_UPSTREAM) {
			self.plan.deletes.push(local.to_owned());
		}
	}

	/// A file removed upstream was replaced by another kind of entry; it is never deleted.
	fn leave_replaced(&mut self, local: &str) {
		if self.spec.policy == ConflictPolicy::Reject {
			self.decide(local, REASON_BLOCKED);
		} else {
			log::warn!(
				"{local}: removed upstream but replaced by another kind of entry locally; leaving it"
			);
		}
	}

	/// Records, for every preserved path, which base it still belongs to.
	fn finish(mut self) -> ArtifactPlan {
		if let Some(base) = &self.base {
			self.plan.held = self
				.plan
				.preserved
				.iter()
				.flat_map(|root| held_below(base, root))
				.collect();
		}
		self.plan.claimed = self.upstream.keys().cloned().collect();
		let roots: BTreeSet<&String> = self.plan.preserved.iter().collect();
		self.plan.held_roots = roots.into_iter().cloned().collect();
		self.plan
	}
}

fn warn_if_unsafe(local: &str, obstruction: &Obstruction) {
	if obstruction.kind == ObstructionKind::Unsafe {
		log::warn!(
			"{local}: removed upstream, but '{}' is a link to a directory; leaving it",
			obstruction.path
		);
	}
}

/// The base entries at or below `root`, in the form the lock file stores them.
fn held_below(base: &BaseMap<'_>, root: &str) -> Vec<HeldEntry> {
	keys_under(base, root)
		.filter_map(|key| {
			base.get(key).map(|entry| HeldEntry {
				path: key.clone(),
				kind: entry.kind,
				id: entry.id.clone(),
			})
		})
		.collect()
}

/// Plans one artifact. `base` describes the previously synchronized state, if available.
pub fn plan_artifact<'a>(
	spec: &ArtifactSpec<'a>,
	upstream: &'a [TreeEntry],
	base: Option<BaseSnapshot<'a>>,
	workspace: &'a Workspace,
) -> Result<ArtifactPlan> {
	let upstream = map_entries(spec, upstream, true)?;
	let base = base
		.map(|snapshot| build_base(spec, snapshot))
		.transpose()?;

	if upstream.is_empty() {
		if base.as_ref().is_none_or(BTreeMap::is_empty) {
			return Err(Error::RemotePathNotFound {
				source_name: spec.source.to_owned(),
				path: spec.remote.to_owned(),
				commit: spec.commit.to_string(),
			});
		}
		log::warn!(
			"{}: '{}' no longer exists upstream; previously synced files are going to be removed",
			spec.source,
			spec.remote
		);
	}

	workspace.prehash(
		upstream
			.keys()
			.map(String::as_str)
			.chain(base.iter().flat_map(|base| base.keys().map(String::as_str))),
		spec.hashing,
	);

	let mut planner = Planner {
		spec: *spec,
		workspace,
		upstream,
		base,
		plan: ArtifactPlan::default(),
		deleted: BTreeSet::new(),
		skipped: BTreeSet::new(),
	};
	planner.plan_upstream()?;
	planner.plan_removed()?;
	Ok(planner.finish())
}

#[cfg(test)]
mod tests {
	use super::*;
	use git_tools_core::object::{HashAlgo, blob_id};
	use std::fs;
	use std::path::Path;

	const COMMIT: &str = "1111111111111111111111111111111111111111";

	fn entry(path: &str, content: &str) -> TreeEntry {
		TreeEntry {
			path: path.to_owned(),
			kind: EntryKind::File { executable: false },
			id: blob_id(HashAlgo::Sha1, content.as_bytes()),
		}
	}

	struct Fixture {
		dir: tempfile::TempDir,
		workspace: Workspace,
		commit: ObjectId,
	}

	impl Fixture {
		fn new() -> Self {
			let dir = tempfile::tempdir().unwrap();
			Self {
				workspace: Workspace::new(dir.path().to_path_buf()),
				dir,
				commit: ObjectId::parse(COMMIT).unwrap(),
			}
		}

		fn put(&self, rel: &str, content: &str) {
			let path = self.dir.path().join(rel);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, content).unwrap();
		}

		fn plan_with(
			&self,
			policy: ConflictPolicy,
			upstream: &[TreeEntry],
			base: Option<BaseSnapshot<'_>>,
		) -> Result<ArtifactPlan> {
			let spec = ArtifactSpec {
				source: "s",
				commit: &self.commit,
				remote: "src",
				local: "vendor",
				policy,
				hashing: Hashing {
					algo: HashAlgo::Sha1,
					git_dir: Path::new("unused"),
				},
			};
			plan_artifact(&spec, upstream, base, &self.workspace)
		}

		fn plan(
			&self,
			policy: ConflictPolicy,
			upstream: &[TreeEntry],
			base: Option<&[TreeEntry]>,
		) -> Result<ArtifactPlan> {
			self.plan_with(policy, upstream, base.map(BaseSnapshot::plain))
		}
	}

	#[test]
	fn creates_missing_and_skips_identical() {
		let fx = Fixture::new();
		fx.put("vendor/same.txt", "same");
		let upstream = [entry("src/same.txt", "same"), entry("src/new.txt", "new")];
		let plan = fx.plan(ConflictPolicy::Reject, &upstream, None).unwrap();
		assert_eq!(plan.unchanged, 1);
		assert_eq!(plan.writes.len(), 1);
		let write = plan.writes.first().unwrap();
		assert_eq!(write.local, "vendor/new.txt");
		assert_eq!(write.kind, WriteKind::Create);
	}

	#[test]
	fn updates_unmodified_files_without_conflict() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "v1");
		let base = [entry("src/a.txt", "v1")];
		let upstream = [entry("src/a.txt", "v2")];
		let plan = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert_eq!(plan.writes.first().unwrap().kind, WriteKind::Update);
		assert!(plan.rejected.is_empty());
	}

	#[test]
	fn applies_conflict_policies_to_modified_files() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "mine");
		let base = [entry("src/a.txt", "v1")];
		let upstream = [entry("src/a.txt", "v2")];

		let overwrite = fx
			.plan(ConflictPolicy::Overwrite, &upstream, Some(&base))
			.unwrap();
		assert_eq!(overwrite.writes.first().unwrap().kind, WriteKind::Overwrite);

		let preserve = fx
			.plan(ConflictPolicy::Preserve, &upstream, Some(&base))
			.unwrap();
		assert!(preserve.writes.is_empty());
		assert_eq!(preserve.preserved, vec!["vendor/a.txt"]);
		assert_eq!(preserve.held_roots, vec!["vendor/a.txt"]);
		assert_eq!(preserve.held.len(), 1);
		assert_eq!(preserve.held.first().unwrap().id, base[0].id);

		let reject = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert!(reject.writes.is_empty());
		assert_eq!(reject.rejected.first().unwrap().path, "vendor/a.txt");
	}

	#[test]
	fn first_sync_treats_differing_existing_files_as_modified() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "mine");
		let upstream = [entry("src/a.txt", "theirs")];
		let plan = fx.plan(ConflictPolicy::Reject, &upstream, None).unwrap();
		assert_eq!(plan.rejected.len(), 1);
		let preserved = fx.plan(ConflictPolicy::Preserve, &upstream, None).unwrap();
		assert_eq!(preserved.held_roots, vec!["vendor/a.txt"]);
		assert!(preserved.held.is_empty());
	}

	#[test]
	fn held_paths_are_compared_with_the_state_that_was_really_synchronized() {
		let fx = Fixture::new();
		// `a.txt` was updated to "v2" by an earlier run; `b.txt` kept the local edit "mine"
		// while its base stayed "b1".
		fx.put("vendor/a.txt", "v2");
		fx.put("vendor/b.txt", "mine");
		let at_lock = [entry("src/a.txt", "v2"), entry("src/b.txt", "b2")];
		let held = [HeldEntry {
			path: "vendor/b.txt".to_owned(),
			kind: EntryKind::File { executable: false },
			id: blob_id(HashAlgo::Sha1, b"b1"),
		}];
		let roots = ["vendor/b.txt".to_owned()];
		let base = BaseSnapshot {
			entries: &at_lock,
			held_roots: &roots,
			held: &held,
		};
		let upstream = [entry("src/a.txt", "v3"), entry("src/b.txt", "b3")];

		let plan = fx
			.plan_with(ConflictPolicy::Reject, &upstream, Some(base))
			.unwrap();
		// `a.txt` is unmodified relative to what was synchronized, so no spurious conflict.
		assert!(
			plan
				.writes
				.iter()
				.any(|write| write.local == "vendor/a.txt" && write.kind == WriteKind::Update)
		);
		// `b.txt` still differs from its held base and conflicts.
		assert_eq!(plan.rejected.len(), 1);
		assert_eq!(plan.rejected.first().unwrap().path, "vendor/b.txt");
	}

	#[test]
	fn a_held_path_without_a_base_is_never_deleted_when_removed_upstream() {
		let fx = Fixture::new();
		fx.put("vendor/keep.txt", "mine");
		let at_lock = [entry("src/keep.txt", "theirs")];
		let roots = ["vendor/keep.txt".to_owned()];
		let base = BaseSnapshot {
			entries: &at_lock,
			held_roots: &roots,
			held: &[],
		};
		let upstream = [entry("src/other.txt", "o")];
		let plan = fx
			.plan_with(ConflictPolicy::Overwrite, &upstream, Some(base))
			.unwrap();
		assert!(plan.deletes.is_empty());
	}

	#[test]
	fn deletes_files_removed_upstream_unless_modified() {
		let fx = Fixture::new();
		fx.put("vendor/gone.txt", "old");
		fx.put("vendor/edited.txt", "mine");
		fx.put("vendor/keep.txt", "k");
		let base = [
			entry("src/gone.txt", "old"),
			entry("src/edited.txt", "orig"),
			entry("src/keep.txt", "k"),
		];
		let upstream = [entry("src/keep.txt", "k")];

		let preserve = fx
			.plan(ConflictPolicy::Preserve, &upstream, Some(&base))
			.unwrap();
		assert_eq!(preserve.deletes, vec!["vendor/gone.txt"]);
		assert_eq!(preserve.preserved, vec!["vendor/edited.txt"]);

		let overwrite = fx
			.plan(ConflictPolicy::Overwrite, &upstream, Some(&base))
			.unwrap();
		assert_eq!(
			overwrite.deletes,
			vec!["vendor/edited.txt", "vendor/gone.txt"]
		);
	}

	#[test]
	fn missing_remote_path_is_an_error_without_base() {
		let fx = Fixture::new();
		let result = fx.plan(ConflictPolicy::Reject, &[], None);
		assert!(matches!(result, Err(Error::RemotePathNotFound { .. })));
	}

	#[test]
	fn directory_at_a_file_path_depends_on_policy() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt/inner", "x");
		let upstream = [entry("src/a.txt", "v")];
		let overwrite = fx.plan(ConflictPolicy::Overwrite, &upstream, None).unwrap();
		assert_eq!(overwrite.deletes, vec!["vendor/a.txt"]);
		assert_eq!(overwrite.writes.len(), 1);
		assert_eq!(
			fx
				.plan(ConflictPolicy::Preserve, &upstream, None)
				.unwrap()
				.preserved
				.len(),
			1
		);
		assert_eq!(
			fx
				.plan(ConflictPolicy::Reject, &upstream, None)
				.unwrap()
				.rejected
				.len(),
			1
		);
	}

	#[test]
	fn file_to_directory_transition_replaces_an_unmodified_file() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "old");
		let base = [entry("src/a.txt", "old")];
		let upstream = [entry("src/a.txt/child.txt", "new")];
		let plan = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert!(plan.rejected.is_empty());
		assert_eq!(plan.deletes, vec!["vendor/a.txt"]);
		assert_eq!(plan.writes.len(), 1);
		assert_eq!(plan.writes.first().unwrap().local, "vendor/a.txt/child.txt");
	}

	#[test]
	fn file_to_directory_transition_respects_conflict_policies() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "mine");
		let base = [entry("src/a.txt", "old")];
		let upstream = [
			entry("src/a.txt/one.txt", "1"),
			entry("src/a.txt/two.txt", "2"),
		];
		let preserve = fx
			.plan(ConflictPolicy::Preserve, &upstream, Some(&base))
			.unwrap();
		assert!(preserve.writes.is_empty() && preserve.deletes.is_empty());
		assert_eq!(preserve.preserved, vec!["vendor/a.txt"]);
		let reject = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert_eq!(reject.rejected.len(), 1);
		let overwrite = fx
			.plan(ConflictPolicy::Overwrite, &upstream, Some(&base))
			.unwrap();
		assert_eq!(overwrite.deletes, vec!["vendor/a.txt"]);
		assert_eq!(overwrite.writes.len(), 2);
	}

	#[test]
	fn directory_to_file_transition_replaces_an_unmodified_directory() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt/old.txt", "old");
		let base = [entry("src/a.txt/old.txt", "old")];
		let upstream = [entry("src/a.txt", "file")];
		let plan = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert!(plan.rejected.is_empty());
		assert_eq!(plan.deletes, vec!["vendor/a.txt"]);
		assert_eq!(plan.writes.first().unwrap().kind, WriteKind::Update);
	}

	#[test]
	fn a_locally_changed_directory_is_protected() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt/local.txt", "mine");
		let base = [entry("src/a.txt/old.txt", "old")];
		let upstream = [entry("src/a.txt", "file")];
		let preserve = fx
			.plan(ConflictPolicy::Preserve, &upstream, Some(&base))
			.unwrap();
		assert!(preserve.deletes.is_empty() && preserve.writes.is_empty());
		assert_eq!(preserve.preserved, vec!["vendor/a.txt"]);
		let reject = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert_eq!(reject.rejected.len(), 1);
	}

	#[test]
	fn ordinary_directories_are_not_obstructions() {
		let fx = Fixture::new();
		fx.put("vendor/dir/old.txt", "x");
		let upstream = [entry("src/dir/new.txt", "n")];
		let plan = fx.plan(ConflictPolicy::Reject, &upstream, None).unwrap();
		assert!(plan.deletes.is_empty());
		assert_eq!(plan.writes.first().unwrap().kind, WriteKind::Create);
	}

	#[cfg(unix)]
	#[test]
	fn a_symlinked_directory_is_never_replaced_automatically() {
		let fx = Fixture::new();
		let outside = tempfile::tempdir().unwrap();
		fs::create_dir_all(fx.dir.path()).unwrap();
		std::os::unix::fs::symlink(outside.path(), fx.dir.path().join("vendor")).unwrap();
		let upstream = [entry("src/a.txt", "v")];
		assert!(matches!(
			fx.plan(ConflictPolicy::Overwrite, &upstream, None),
			Err(Error::Tools(ToolsError::PathBlocked(_)))
		));
		let rejected = fx.plan(ConflictPolicy::Reject, &upstream, None).unwrap();
		assert_eq!(rejected.rejected.len(), 1);
	}

	#[cfg(unix)]
	#[test]
	fn upstream_kind_change_is_not_a_local_modification() {
		let fx = Fixture::new();
		fx.put("vendor/link", "target");
		let base = [entry("src/link", "target")];
		let upstream = [TreeEntry {
			kind: EntryKind::Symlink,
			..entry("src/link", "target")
		}];
		let plan = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert!(plan.rejected.is_empty());
		assert_eq!(plan.writes.len(), 1);
	}

	#[test]
	fn colliding_case_variants_are_rejected() {
		let fx = Fixture::new();
		let upstream = [entry("src/Readme.md", "a"), entry("src/README.MD", "b")];
		assert!(matches!(
			fx.plan(ConflictPolicy::Reject, &upstream, None),
			Err(Error::Config(_))
		));
		let nested = [entry("src/A", "a"), entry("src/a/b", "b")];
		assert!(fx.plan(ConflictPolicy::Reject, &nested, None).is_err());
	}

	#[test]
	fn large_trees_are_planned_in_reasonable_time() {
		let fx = Fixture::new();
		let upstream: Vec<TreeEntry> = (0..20_000)
			.map(|index| entry(&format!("src/dir{}/file{index}.txt", index % 50), "x"))
			.collect();
		let started = std::time::Instant::now();
		let plan = fx.plan(ConflictPolicy::Reject, &upstream, None).unwrap();
		assert_eq!(plan.writes.len(), 20_000);
		assert!(started.elapsed() < std::time::Duration::from_secs(20));
	}

	#[test]
	fn submodules_are_rejected_instead_of_skipped() {
		let fx = Fixture::new();
		let submodule = TreeEntry {
			kind: EntryKind::Submodule,
			..entry("src/sub", "x")
		};
		let upstream = [entry("src/a.txt", "a"), submodule.clone()];
		assert!(matches!(
			fx.plan(ConflictPolicy::Reject, &upstream, None),
			Err(Error::Submodule { .. })
		));
		// A submodule in the base only tells that nothing was synchronized there.
		let base = [submodule];
		let upstream = [entry("src/a.txt", "a")];
		assert!(
			fx
				.plan(ConflictPolicy::Reject, &upstream, Some(&base))
				.is_ok()
		);
	}

	#[test]
	fn an_empty_local_directory_counts_as_a_local_addition() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt/old.txt", "old");
		fs::create_dir_all(fx.dir.path().join("vendor/a.txt/mine")).unwrap();
		let base = [entry("src/a.txt/old.txt", "old")];
		let upstream = [entry("src/a.txt", "file")];
		let plan = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert_eq!(plan.rejected.len(), 1);
		assert!(plan.deletes.is_empty());
	}

	#[test]
	fn plans_report_every_path_they_claim() {
		let fx = Fixture::new();
		fx.put("vendor/same.txt", "same");
		let upstream = [entry("src/same.txt", "same"), entry("src/new.txt", "n")];
		let plan = fx.plan(ConflictPolicy::Reject, &upstream, None).unwrap();
		assert_eq!(plan.claimed, vec!["vendor/new.txt", "vendor/same.txt"]);
	}
}
