//! Crash recovery for project and lock-file modifications.
//!
//! Before the first write, every affected path is saved in a private journal directory and
//! listed in a manifest. The journal is atomically renamed to `active` before applying changes.
//! A failed or interrupted operation can therefore restore the exact previous state on the next
//! invocation. Backups remain in the journal during restoration, making recovery itself
//! repeatable after an interruption.
//!
//! Layout of a journal directory:
//!
//! ```text
//! files/<path>   copies of the paths that existed
//! manifest       `present <path>`, `missing <path>` and `dir <path>` lines
//! lock*          the saved lock file and where it lives
//! complete       written last, once the journal is durable
//! committed      written when the synchronization succeeded
//! ```
//!
//! `dir` lines name directories that did not exist and may have been created by the operation;
//! recovery removes them again when they are empty, and touches no other directory.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::paths;
use crate::workspace::{
	Workspace, ensure_ignored_directory, ensure_real_directory, is_absent, is_real_directory,
	sync_directory,
};

const PREPARING_NAME: &str = "journal.preparing";
const ACTIVE_NAME: &str = "journal.active";
const FILES_DIR: &str = "files";
const MANIFEST: &str = "manifest";
const LOCK_FILE: &str = "lock";
const LOCK_PRESENT: &str = "lock.present";
const LOCK_PATH: &str = "lock.path";
const COMPLETE_MARKER: &str = "complete";
const COMMITTED_MARKER: &str = "committed";
const RUN_LOCK_FILE: &str = "run.lock";

/// Excludes concurrent runs in one project; removed again when dropped.
#[derive(Debug)]
pub struct RunLock {
	path: PathBuf,
}

impl RunLock {
	/// Takes the project-wide lock, or fails when another process holds it.
	pub fn acquire(root: &Path, state: StateDir) -> Result<Self> {
		let directory = ensure_ignored_directory(&state.in_project(root))?;
		let path = directory.join(RUN_LOCK_FILE);
		match fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&path)
		{
			Ok(mut file) => {
				writeln!(file, "{}", std::process::id()).map_err(Error::io(&path))?;
				Ok(Self { path })
			}
			Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
				let owner = fs::read_to_string(&path).unwrap_or_default();
				Err(Error::Busy {
					owner: owner.trim().to_owned(),
					path,
				})
			}
			Err(error) => Err(Error::io(&path)(error)),
		}
	}
}

impl Drop for RunLock {
	fn drop(&mut self) {
		match fs::remove_file(&self.path) {
			Ok(()) => {}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => log::warn!("cannot remove '{}': {error}", self.path.display()),
		}
	}
}

/// The directory below the project root in which one tool keeps its working state: the recovery
/// journal, the project lock and caches. Every tool of the family has its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateDir(&'static str);

impl StateDir {
	/// Names the state directory, for example `.git-inter`.
	pub const fn new(name: &'static str) -> Self {
		Self(name)
	}

	/// The name of the directory, as it appears in the project root.
	pub const fn name(self) -> &'static str {
		self.0
	}

	/// The location of the directory in `root`.
	pub fn in_project(self, root: &Path) -> PathBuf {
		root.join(self.0)
	}

	fn preparing(self, root: &Path) -> PathBuf {
		self.in_project(root).join(PREPARING_NAME)
	}

	fn active(self, root: &Path) -> PathBuf {
		self.in_project(root).join(ACTIVE_NAME)
	}
}

/// Whether a saved path existed before the operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Saved {
	Present,
	Missing,
}

#[derive(Debug, Default)]
struct Saves {
	paths: BTreeMap<String, Saved>,
	/// Directories that did not exist when a missing path below them was saved.
	created_dirs: BTreeSet<String>,
}

/// A recoverable set of project and lock-file changes.
#[derive(Debug)]
pub struct Journal {
	workspace: Workspace,
	root: PathBuf,
	state: StateDir,
	lock_path: PathBuf,
	active: PathBuf,
	saves: RefCell<Saves>,
}

/// Whether `path` or one of its ancestors is saved.
fn is_covered(saved: &BTreeMap<String, Saved>, path: &str) -> bool {
	let mut current = path;
	loop {
		if saved.contains_key(current) {
			return true;
		}
		if current.is_empty() {
			return false;
		}
		current = paths::parent(current);
	}
}

impl Journal {
	/// Whether an earlier operation was interrupted and has to be recovered.
	pub fn is_interrupted(root: &Path, state: StateDir) -> bool {
		state.active(root).is_dir()
	}

	/// Recovers an interrupted operation before configuration or lock files are read.
	pub fn recover_interrupted(root: &Path, state: StateDir, lock_path: &Path) -> Result<()> {
		recover(root, state, lock_path)
	}

	/// Recovers an interrupted operation, if any, and prepares a new journal.
	pub fn begin(root: &Path, state: StateDir, lock_path: &Path) -> Result<Self> {
		let workspace = Workspace::create(root.to_path_buf())?;
		recover(root, state, lock_path)?;
		let preparing = state.preparing(root);
		remove_directory(&preparing)?;
		ensure_real_directory(&preparing.join(FILES_DIR))?;
		sync_directory(&preparing.join(FILES_DIR))?;
		sync_directory(&preparing)?;
		sync_directory(&state.in_project(root))?;
		Ok(Self {
			workspace,
			root: root.to_path_buf(),
			state,
			lock_path: lock_path.to_path_buf(),
			active: state.active(root),
			saves: RefCell::default(),
		})
	}

	fn backup_path(&self, rel: &str) -> PathBuf {
		self.state.preparing(&self.root).join(FILES_DIR).join(rel)
	}

	/// Saves the original state of a project path before modifying it.
	///
	/// Saving a path covers everything below it; saving it again, or any descendant, is a no-op.
	pub fn save_project_path(&self, rel: &str) -> Result<()> {
		let can_exist = self.workspace.check_ancestors(rel)?;
		let mut saves = self.saves.borrow_mut();
		if is_covered(&saves.paths, rel) {
			return Ok(());
		}

		self.drop_nested(&mut saves, rel)?;

		let source = self.workspace.resolve(rel);
		let exists = can_exist
			&& match fs::symlink_metadata(&source) {
				Ok(_) => true,
				Err(error) if is_absent(&error) => false,
				Err(error) => return Err(Error::io(&source)(error)),
			};
		if exists {
			copy_path(&source, &self.backup_path(rel))?;
			saves.paths.insert(rel.to_owned(), Saved::Present);
		} else {
			self.record_created_dirs(&mut saves, rel);
			saves.paths.insert(rel.to_owned(), Saved::Missing);
		}
		Ok(())
	}

	/// Forgets the entries below `rel`, which the new, wider entry covers.
	fn drop_nested(&self, saves: &mut Saves, rel: &str) -> Result<()> {
		let prefix = format!("{rel}/");
		let nested: Vec<(String, Saved)> = saves
			.paths
			.range(prefix.clone()..)
			.take_while(|(path, _)| path.starts_with(&prefix))
			.map(|(path, saved)| (path.clone(), *saved))
			.collect();
		for (path, saved) in nested {
			self.forget_saved(saves, &path, saved)?;
		}
		Ok(())
	}

	fn forget_saved(&self, saves: &mut Saves, path: &str, saved: Saved) -> Result<()> {
		if saved == Saved::Present {
			remove_path(&self.backup_path(path))?;
		}
		saves.paths.remove(path);
		Ok(())
	}

	/// Remembers the missing ancestors of a missing path: they may be created by the operation.
	fn record_created_dirs(&self, saves: &mut Saves, rel: &str) {
		let mut ancestor = paths::parent(rel);
		while !ancestor.is_empty() && !self.workspace.resolve(ancestor).exists() {
			saves.created_dirs.insert(ancestor.to_owned());
			ancestor = paths::parent(ancestor);
		}
	}

	/// Saves the original lock file before modifying it.
	pub fn save_lock(&self) -> Result<()> {
		let preparing = self.state.preparing(&self.root);
		let source = absolute_from(&self.root, &self.lock_path);
		let destination = preparing.join(LOCK_FILE);
		let present = match fs::symlink_metadata(&source) {
			Ok(_) => true,
			Err(error) if is_absent(&error) => false,
			Err(error) => return Err(Error::io(&source)(error)),
		};
		if present {
			copy_path(&source, &destination)?;
		}
		write_durable(
			&preparing.join(LOCK_PRESENT),
			if present { b"1" } else { b"0" },
		)?;
		write_durable(&preparing.join(LOCK_PATH), &path_bytes(&source))?;
		sync_directory(&preparing)
	}

	fn render_manifest(&self) -> String {
		let saves = self.saves.borrow();
		let mut text = String::new();
		for (path, saved) in &saves.paths {
			text.push_str(match saved {
				Saved::Present => "present ",
				Saved::Missing => "missing ",
			});
			text.push_str(path);
			text.push('\n');
		}
		for dir in &saves.created_dirs {
			text.push_str("dir ");
			text.push_str(dir);
			text.push('\n');
		}
		text
	}

	/// Makes the journal durable and starts the recoverable operation.
	pub fn activate(self) -> Result<ActiveJournal> {
		let preparing = self.state.preparing(&self.root);
		write_durable(&preparing.join(MANIFEST), self.render_manifest().as_bytes())?;
		sync_directory(&preparing.join(FILES_DIR))?;
		write_durable(&preparing.join(COMPLETE_MARKER), b"")?;
		sync_directory(&preparing)?;
		sync_directory(&self.state.in_project(&self.root))?;
		remove_directory(&self.active)?;
		sync_directory(&self.state.in_project(&self.root))?;
		fs::rename(&preparing, &self.active).map_err(Error::io(&self.active))?;
		sync_directory(&self.state.in_project(&self.root))?;
		Ok(ActiveJournal {
			workspace: self.workspace,
			root: self.root,
			state: self.state,
			lock_path: self.lock_path,
			active: self.active,
			finished: false,
		})
	}
}

/// An activated journal. Dropping it without `commit` or `abort` attempts a rollback.
#[derive(Debug)]
pub struct ActiveJournal {
	workspace: Workspace,
	root: PathBuf,
	state: StateDir,
	lock_path: PathBuf,
	active: PathBuf,
	finished: bool,
}

impl ActiveJournal {
	/// Marks the operation complete and removes its recovery data.
	pub fn commit(mut self) -> Result<()> {
		write_durable(&self.active.join(COMMITTED_MARKER), b"")?;
		sync_directory(&self.active)?;
		self.finished = true;
		if let Err(error) =
			remove_directory(&self.active).and_then(|()| sync_directory(&self.state.in_project(&self.root)))
		{
			log::warn!("synchronization succeeded, but its recovery journal could not be removed: {error}");
		}
		Ok(())
	}

	/// Restores every saved path and the lock file. The journal stays, so this can be repeated.
	pub fn rollback(&self) -> Result<()> {
		recover_from(
			&self.workspace,
			(&self.root, self.state),
			&self.lock_path,
			&self.active,
		)
	}

	/// Restores the previous state and removes the journal.
	pub fn abort(mut self) -> Result<()> {
		self.rollback()?;
		remove_directory(&self.active)?;
		sync_directory(&self.state.in_project(&self.root))?;
		self.finished = true;
		Ok(())
	}
}

impl Drop for ActiveJournal {
	fn drop(&mut self) {
		if !self.finished
			&& let Err(error) = self
				.rollback()
				.and_then(|()| remove_directory(&self.active))
				.and_then(|()| sync_directory(&self.state.in_project(&self.root)))
		{
			log::error!("automatic rollback failed: {error}; run sync again to recover");
		}
	}
}

struct Manifest {
	paths: Vec<(String, Saved)>,
	dirs: Vec<String>,
}

fn parse_manifest(text: &str, state: StateDir) -> Result<Manifest> {
	let mut manifest = Manifest {
		paths: Vec::new(),
		dirs: Vec::new(),
	};
	for line in text.lines() {
		let entry = line
			.split_once(' ')
			.filter(|(_, path)| is_safe_path(path, state));
		match entry {
			Some(("present", path)) => manifest.paths.push((path.to_owned(), Saved::Present)),
			Some(("missing", path)) => manifest.paths.push((path.to_owned(), Saved::Missing)),
			Some(("dir", path)) => manifest.dirs.push(path.to_owned()),
			_ => {
				return Err(Error::Journal(format!(
					"the recovery journal has an unreadable manifest line '{line}'"
				)));
			}
		}
	}
	Ok(manifest)
}

/// The journal is read back with the same care as any other input: a path has to be a
/// normalized, relative project path, or a tampered journal could delete files elsewhere.
/// The state directory itself is never part of a manifest: it holds the journal.
fn is_safe_path(path: &str, state: StateDir) -> bool {
	!path.is_empty()
		&& paths::normalize_local_reserving(path, &[state.name()])
			.ok()
			.as_deref()
			== Some(path)
}

fn recover(root: &Path, state: StateDir, lock_path: &Path) -> Result<()> {
	let active = state.active(root);
	if !active.is_dir() {
		return Ok(());
	}
	if active.join(COMMITTED_MARKER).is_file() {
		remove_directory(&active)?;
		sync_directory(&state.in_project(root))?;
		return Ok(());
	}
	if !active.join(COMPLETE_MARKER).is_file() {
		return Err(Error::Journal(format!(
			"the active recovery journal is incomplete; restore it from {}/{PREPARING_NAME} or remove it only after checking the project manually",
			state.name()
		)));
	}
	let workspace = Workspace::create(root.to_path_buf())?;
	ensure_real_directory(&active.join(FILES_DIR))?;
	for marker in [LOCK_PRESENT, MANIFEST] {
		let path = active.join(marker);
		match fs::symlink_metadata(&path) {
			Ok(metadata) if metadata.is_file() && !metadata.is_symlink() => {}
			Ok(_) => return Err(Error::PathBlocked(path.display().to_string())),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
				return Err(Error::Journal(format!(
					"the active recovery journal is missing its {marker} metadata"
				)));
			}
			Err(error) => return Err(Error::io(&path)(error)),
		}
	}
	recover_from(&workspace, (root, state), lock_path, &active)?;
	remove_directory(&active)?;
	sync_directory(&state.in_project(root))?;
	log::info!("recovered the interrupted synchronization");
	Ok(())
}

fn recover_from(
	workspace: &Workspace,
	(root, state): (&Path, StateDir),
	lock_path: &Path,
	active: &Path,
) -> Result<()> {
	let manifest_path = active.join(MANIFEST);
	let text = fs::read_to_string(&manifest_path).map_err(Error::io(&manifest_path))?;
	let mut manifest = parse_manifest(&text, state)?;
	let files = active.join(FILES_DIR);

	let destination = absolute_from(root, lock_path);
	let recorded = match fs::read(active.join(LOCK_PATH)) {
		Ok(path) => Some(path_from_bytes(&path)),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
		Err(error) => return Err(Error::io(active.join(LOCK_PATH))(error)),
	};
	if recorded.is_some_and(|path| path != destination) {
		return Err(Error::Journal(format!(
			"the recovery journal belongs to another lock file than '{}'; run sync with the lock file that was used before",
			destination.display()
		)));
	}

	manifest
		.paths
		.sort_by_key(|(path, _)| (path.matches('/').count(), path.len()));
	for (rel, saved) in &manifest.paths {
		recover_project_path(workspace, &files, rel, *saved)?;
	}

	let lock = active.join(LOCK_FILE);
	let present = fs::read(active.join(LOCK_PRESENT)).map_err(Error::io(active.join(LOCK_PRESENT)))?;
	if present == b"1" {
		restore_path(&lock, &destination, false)?;
	} else {
		remove_path(&destination)?;
	}

	// Only directories that did not exist before are removed, deepest first, and only if empty.
	manifest
		.dirs
		.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));
	for dir in &manifest.dirs {
		workspace.remove_empty_directory(dir)?;
	}
	Ok(())
}

fn recover_project_path(
	workspace: &Workspace,
	files: &Path,
	rel: &str,
	saved: Saved,
) -> Result<()> {
	// A link in the way fails here; a plain file in the way means nothing can exist below it.
	let reachable = workspace.check_ancestors(rel)?;
	match saved {
		Saved::Missing if !reachable => Ok(()),
		Saved::Missing => restore_path(&files.join(rel), &workspace.resolve(rel), true),
		Saved::Present if !reachable => Err(Error::PathBlocked(rel.to_owned())),
		Saved::Present => restore_path(&files.join(rel), &workspace.resolve(rel), false),
	}
}

fn copy_path(source: &Path, destination: &Path) -> Result<()> {
	let metadata = match fs::symlink_metadata(source) {
		Ok(metadata) => metadata,
		Err(error) if is_absent(&error) => return Ok(()),
		Err(error) => return Err(Error::io(source)(error)),
	};
	if let Some(parent) = destination.parent() {
		ensure_real_directory(parent)?;
	}
	if metadata.is_symlink() {
		let target = fs::read_link(source).map_err(Error::io(source))?;
		write_symlink(destination, &target)?;
	} else if metadata.is_file() {
		copy_file(source, destination)?;
		fs::set_permissions(destination, metadata.permissions()).map_err(Error::io(destination))?;
	} else if is_real_directory(&metadata) {
		ensure_real_directory(destination)?;
		for entry in fs::read_dir(source).map_err(Error::io(source))? {
			let entry = entry.map_err(Error::io(source))?;
			copy_path(&entry.path(), &destination.join(entry.file_name()))?;
		}
		sync_directory(destination)?;
	} else {
		return Err(Error::PathBlocked(source.display().to_string()));
	}
	Ok(())
}

fn restore_path(source: &Path, destination: &Path, missing: bool) -> Result<()> {
	remove_path(destination)?;
	if missing {
		return Ok(());
	}
	match fs::symlink_metadata(source) {
		Ok(_) => {}
		Err(error) if is_absent(&error) => return Ok(()),
		Err(error) => return Err(Error::io(source)(error)),
	}
	if let Some(parent) = destination.parent() {
		ensure_real_directory(parent)?;
	}
	copy_path(source, destination)?;
	if let Some(parent) = destination.parent() {
		sync_directory(parent)?;
	}
	Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
	let metadata = match fs::symlink_metadata(path) {
		Ok(metadata) => metadata,
		Err(error) if is_absent(&error) => return Ok(()),
		Err(error) => return Err(Error::io(path)(error)),
	};
	if is_real_directory(&metadata) {
		fs::remove_dir_all(path).map_err(Error::io(path))?;
	} else {
		fs::remove_file(path).map_err(Error::io(path))?;
	}
	if let Some(parent) = path.parent() {
		sync_directory(parent)?;
	}
	Ok(())
}

fn remove_directory(path: &Path) -> Result<()> {
	match fs::remove_dir_all(path) {
		Ok(()) => Ok(()),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
		Err(error) => Err(Error::io(path)(error)),
	}
}

/// Copies the bytes of a file and flushes them to disk.
///
/// The flush happens on the handle that wrote the data: Windows refuses to flush a handle that
/// was opened for reading only, and a copy of a read-only file is read-only as well. The
/// permissions of the original are applied afterwards.
fn copy_file(source: &Path, destination: &Path) -> Result<()> {
	let mut input = fs::File::open(source).map_err(Error::io(source))?;
	let mut output = fs::File::create(destination).map_err(Error::io(destination))?;
	io::copy(&mut input, &mut output).map_err(Error::io(destination))?;
	output.sync_all().map_err(Error::io(destination))
}

fn write_durable(path: &Path, contents: &[u8]) -> Result<()> {
	let mut file = fs::File::create(path).map_err(Error::io(path))?;
	file.write_all(contents).map_err(Error::io(path))?;
	file.sync_all().map_err(Error::io(path))
}

fn absolute_from(root: &Path, path: &Path) -> PathBuf {
	if path.is_absolute() {
		path.to_path_buf()
	} else {
		root.join(path)
	}
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
	use std::os::unix::ffi::OsStrExt;
	path.as_os_str().as_bytes().to_vec()
}

#[cfg(windows)]
fn path_bytes(path: &Path) -> Vec<u8> {
	use std::os::windows::ffi::OsStrExt;
	path
		.as_os_str()
		.encode_wide()
		.flat_map(u16::to_le_bytes)
		.collect()
}

#[cfg(not(any(unix, windows)))]
fn path_bytes(path: &Path) -> Vec<u8> {
	path.as_os_str().to_string_lossy().into_owned().into_bytes()
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
	use std::os::unix::ffi::OsStringExt;
	PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
}

#[cfg(windows)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
	use std::os::windows::ffi::OsStringExt;
	let wide: Vec<u16> = bytes
		.chunks_exact(2)
		.filter_map(|pair| match pair {
			[low, high] => Some(u16::from_le_bytes([*low, *high])),
			_ => None,
		})
		.collect();
	PathBuf::from(std::ffi::OsString::from_wide(&wide))
}

#[cfg(not(any(unix, windows)))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
	PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(unix)]
fn write_symlink(path: &Path, target: &Path) -> Result<()> {
	std::os::unix::fs::symlink(target, path).map_err(Error::io(path))
}

#[cfg(windows)]
fn write_symlink(path: &Path, target: &Path) -> Result<()> {
	use std::io::Write;

	match std::os::windows::fs::symlink_file(target, path)
		.or_else(|_| std::os::windows::fs::symlink_dir(target, path))
	{
		Ok(()) => Ok(()),
		Err(error) if matches!(error.raw_os_error(), Some(1314 | 1 | 5)) => {
			log::warn!(
				"cannot restore a symbolic link at '{}': {error}; writing its target as a regular file",
				path.display()
			);
			let mut file = fs::File::create(path).map_err(Error::io(path))?;
			file
				.write_all(target.as_os_str().to_string_lossy().as_bytes())
				.map_err(Error::io(path))
		}
		Err(error) => Err(Error::io(path)(error)),
	}
}

#[cfg(not(any(unix, windows)))]
fn write_symlink(path: &Path, target: &Path) -> Result<()> {
	use std::io::Write;
	let mut file = fs::File::create(path).map_err(Error::io(path))?;
	file
		.write_all(target.to_string_lossy().as_bytes())
		.map_err(Error::io(path))
}

#[cfg(test)]
mod tests {
	use super::*;

	const STATE: StateDir = StateDir::new(".tool-state");

	struct Fixture {
		dir: tempfile::TempDir,
		lock: PathBuf,
	}

	impl Fixture {
		fn new() -> Self {
			let dir = tempfile::tempdir().unwrap();
			let lock = dir.path().join("state.lock");
			Self { dir, lock }
		}

		fn path(&self, rel: &str) -> PathBuf {
			self.dir.path().join(rel)
		}

		fn put(&self, rel: &str, content: &str) {
			let path = self.path(rel);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, content).unwrap();
		}

		fn read(&self, rel: &str) -> String {
			fs::read_to_string(self.path(rel)).unwrap()
		}

		fn begin(&self, saved: &[&str]) -> Journal {
			let journal = Journal::begin(self.dir.path(), STATE, &self.lock).unwrap();
			saved
				.iter()
				.for_each(|rel| journal.save_project_path(rel).unwrap());
			journal.save_lock().unwrap();
			journal
		}
	}

	#[test]
	fn rollback_restores_files_directories_and_the_lock() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "old");
		fx.put("tree/x/y.txt", "y");
		fs::write(&fx.lock, "lock-v1").unwrap();
		let journal = fx
			.begin(&["vendor/a.txt", "vendor/new.txt", "tree"])
			.activate()
			.unwrap();

		fs::write(fx.path("vendor/a.txt"), "changed").unwrap();
		fx.put("vendor/new.txt", "n");
		fs::remove_dir_all(fx.path("tree")).unwrap();
		fs::write(&fx.lock, "lock-v2").unwrap();

		journal.abort().unwrap();
		assert_eq!(fx.read("vendor/a.txt"), "old");
		assert!(!fx.path("vendor/new.txt").exists());
		assert_eq!(fx.read("tree/x/y.txt"), "y");
		assert_eq!(fs::read_to_string(&fx.lock).unwrap(), "lock-v1");
		assert!(!Journal::is_interrupted(fx.dir.path(), STATE));
	}

	#[test]
	fn rollback_removes_only_directories_that_the_operation_created() {
		let fx = Fixture::new();
		fs::create_dir_all(fx.path("existing/empty")).unwrap();
		let journal = fx
			.begin(&["existing/empty/new.txt", "fresh/deep/new.txt"])
			.activate()
			.unwrap();
		fx.put("existing/empty/new.txt", "1");
		fx.put("fresh/deep/new.txt", "2");

		journal.abort().unwrap();
		assert!(
			fx.path("existing/empty").is_dir(),
			"user directories survive"
		);
		assert!(!fx.path("fresh").exists());
	}

	#[test]
	fn a_child_below_a_file_is_saved_without_errors() {
		let fx = Fixture::new();
		fx.put("node", "file");
		let journal = fx.begin(&["node/child", "node"]).activate().unwrap();
		fs::remove_file(fx.path("node")).unwrap();
		fx.put("node/child", "c");

		journal.rollback().unwrap();
		assert_eq!(fx.read("node"), "file");
		journal.rollback().unwrap();
		assert_eq!(fx.read("node"), "file");
	}

	#[test]
	fn saving_a_parent_after_its_child_merges_the_entries() {
		let fx = Fixture::new();
		fx.put("d/a.txt", "a");
		fx.put("d/b.txt", "b");
		let journal = fx
			.begin(&["d/a.txt", "d/missing.txt", "d"])
			.activate()
			.unwrap();
		fs::remove_dir_all(fx.path("d")).unwrap();
		journal.abort().unwrap();
		assert_eq!(fx.read("d/a.txt"), "a");
		assert_eq!(fx.read("d/b.txt"), "b");
		assert!(!fx.path("d/missing.txt").exists());
	}

	#[test]
	fn an_interrupted_operation_is_recovered_by_the_next_run() {
		let fx = Fixture::new();
		fx.put("a.txt", "old");
		let journal = fx.begin(&["a.txt", "b.txt"]).activate().unwrap();
		fs::write(fx.path("a.txt"), "half-written").unwrap();
		fx.put("b.txt", "new");
		// Simulate an abrupt termination: no rollback, no cleanup.
		std::mem::forget(journal);
		assert!(Journal::is_interrupted(fx.dir.path(), STATE));

		Journal::recover_interrupted(fx.dir.path(), STATE, &fx.lock).unwrap();
		assert_eq!(fx.read("a.txt"), "old");
		assert!(!fx.path("b.txt").exists());
		assert!(!Journal::is_interrupted(fx.dir.path(), STATE));
	}

	#[test]
	fn recovery_is_repeatable() {
		let fx = Fixture::new();
		fx.put("a.txt", "old");
		let journal = fx.begin(&["a.txt"]).activate().unwrap();
		fs::write(fx.path("a.txt"), "new").unwrap();
		journal.rollback().unwrap();
		fs::write(fx.path("a.txt"), "again").unwrap();
		journal.rollback().unwrap();
		assert_eq!(fx.read("a.txt"), "old");
		journal.abort().unwrap();
	}

	#[test]
	fn a_committed_journal_is_only_cleaned_up() {
		let fx = Fixture::new();
		fx.put("a.txt", "old");
		let journal = fx.begin(&["a.txt"]).activate().unwrap();
		fs::write(fx.path("a.txt"), "new").unwrap();
		journal.commit().unwrap();
		assert_eq!(fx.read("a.txt"), "new");
		assert!(!Journal::is_interrupted(fx.dir.path(), STATE));
	}

	#[cfg(unix)]
	#[test]
	fn recovery_refuses_to_write_through_symlinked_directories() {
		let fx = Fixture::new();
		let journal = fx.begin(&["vendor/keep"]).activate().unwrap();
		let outside = tempfile::tempdir().unwrap();
		fs::write(outside.path().join("keep"), "safe").unwrap();
		std::os::unix::fs::symlink(outside.path(), fx.path("vendor")).unwrap();
		assert!(journal.rollback().is_err());
		assert_eq!(
			fs::read_to_string(outside.path().join("keep")).unwrap(),
			"safe"
		);
		std::mem::forget(journal);
	}

	#[test]
	fn a_real_file_named_like_an_old_marker_is_just_a_file() {
		let fx = Fixture::new();
		fx.put("d/.missing", "mine");
		let journal = fx.begin(&["d"]).activate().unwrap();
		fs::remove_dir_all(fx.path("d")).unwrap();
		journal.abort().unwrap();
		assert_eq!(fx.read("d/.missing"), "mine");
	}

	#[test]
	fn a_tampered_manifest_cannot_reach_outside_the_project() {
		let base = tempfile::tempdir().unwrap();
		let root = base.path().join("proj");
		fs::create_dir_all(&root).unwrap();
		let victim = base.path().join("victim");
		fs::write(&victim, "precious").unwrap();
		let lock = root.join("state.lock");

		let journal = Journal::begin(&root, STATE, &lock).unwrap();
		journal.save_lock().unwrap();
		let active = journal.activate().unwrap();
		std::mem::forget(active);
		for line in [
			"missing ../victim",
			"present /etc/passwd",
			"dir ../victim",
			"missing a/../../victim",
		] {
			fs::write(STATE.active(&root).join(MANIFEST), format!("{line}\n")).unwrap();
			assert!(
				Journal::recover_interrupted(&root, STATE, &lock).is_err(),
				"{line}"
			);
			assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
		}
	}

	#[test]
	fn a_journal_of_another_lock_file_is_not_applied() {
		let fx = Fixture::new();
		fx.put("keep.txt", "old");
		let journal = fx.begin(&["keep.txt"]).activate().unwrap();
		fs::write(fx.path("keep.txt"), "half").unwrap();
		std::mem::forget(journal);

		let other = fx.path("other.lock");
		assert!(Journal::recover_interrupted(fx.dir.path(), STATE, &other).is_err());
		assert_eq!(
			fx.read("keep.txt"),
			"half",
			"nothing is restored before the check"
		);
		Journal::recover_interrupted(fx.dir.path(), STATE, &fx.lock).unwrap();
		assert_eq!(fx.read("keep.txt"), "old");
	}

	#[cfg(unix)]
	#[test]
	fn read_only_files_are_backed_up_and_restored_with_their_permissions() {
		use std::os::unix::fs::PermissionsExt;

		let fx = Fixture::new();
		fx.put("locked.txt", "old");
		fs::set_permissions(fx.path("locked.txt"), fs::Permissions::from_mode(0o444)).unwrap();
		let journal = fx.begin(&["locked.txt"]).activate().unwrap();
		fs::remove_file(fx.path("locked.txt")).unwrap();
		journal.abort().unwrap();
		assert_eq!(fx.read("locked.txt"), "old");
		let mode = fs::metadata(fx.path("locked.txt"))
			.unwrap()
			.permissions()
			.mode();
		assert_eq!(mode & 0o777, 0o444);
	}

	#[test]
	fn the_lock_file_is_saved_even_when_it_is_read_only() {
		let fx = Fixture::new();
		fs::write(&fx.lock, "lock-v1").unwrap();
		let mut permissions = fs::metadata(&fx.lock).unwrap().permissions();
		permissions.set_readonly(true);
		fs::set_permissions(&fx.lock, permissions).unwrap();
		let journal = fx.begin(&[]).activate().unwrap();
		journal.abort().unwrap();
		assert_eq!(fs::read_to_string(&fx.lock).unwrap(), "lock-v1");
	}

	#[test]
	fn the_internal_directory_ignores_its_working_state() {
		let fx = Fixture::new();
		let lock = RunLock::acquire(fx.dir.path(), STATE).unwrap();
		let ignore = fx.path(".tool-state/.gitignore");
		assert_eq!(fs::read(&ignore).unwrap(), b"*\n");

		fs::write(&ignore, "custom\n").unwrap();
		drop(lock);
		let lock = RunLock::acquire(fx.dir.path(), STATE).unwrap();
		assert_eq!(fs::read_to_string(&ignore).unwrap(), "custom\n");
		drop(lock);

		let cache = fx.path(".tool-state/cache");
		crate::workspace::ensure_ignored_directory(&cache).unwrap();
		assert_eq!(fs::read(cache.join(".gitignore")).unwrap(), b"*\n");
	}
}
