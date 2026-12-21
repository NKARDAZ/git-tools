//! Access to the local project directory: inspection, atomic writes and removals.
//!
//! Every path is a normalized `/`-separated string relative to the project root. Files are
//! written to a temporary sibling and renamed into place, so a symlink or file at the destination
//! is replaced itself and never followed. Directories that are symlinks are never traversed.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};
use crate::git::{self, EntryKind, Hashing};
use crate::object::{HashAlgo, ObjectId, blob_id, blob_id_from_reader, push_hex_byte};
use crate::paths;

/// State of a local path as seen by the planner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalState {
	/// Nothing exists at the path.
	Missing,
	/// A file or symlink exists, including its kind and executable mode.
	Entry(LocalEntry),
	/// A real directory occupies the path.
	Directory,
	/// Something that is neither a file, a symlink nor a directory occupies the path.
	Special,
	/// An ancestor of the path is not a real directory, so nothing can exist at the path.
	Obstructed(Obstruction),
}

/// An existing ancestor that is not a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Obstruction {
	/// Project-relative path of the outermost ancestor that is not a real directory.
	pub path: String,
	/// How the obstructing entry may be treated.
	pub kind: ObstructionKind,
}

/// How an obstructing ancestor may be treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObstructionKind {
	/// A regular file or a symlink to a non-directory: it can be replaced by a directory itself.
	Replaceable,
	/// A symlink to a directory, a junction or a special file: it must never be traversed
	/// or replaced automatically.
	Unsafe,
}

/// A local file or symlink in the same representation as an upstream tree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
	/// Kind of the entry as Git would record it.
	pub kind: EntryKind,
	/// Blob id of the content as Git would check it in (clean filters and line endings applied).
	pub id: ObjectId,
	/// Blob id of the bytes exactly as they are on disk, when that differs from `id`.
	///
	/// Contents are written exactly as stored upstream, so a file that was not touched since it
	/// was written matches by its raw id even if the project's attributes would normalize it.
	pub raw_id: Option<ObjectId>,
}

impl LocalEntry {
	/// Whether this entry has the same content and platform-representable kind as `entry`.
	pub fn matches(&self, entry: &git::TreeEntry) -> bool {
		let same_content = self.id == entry.id || self.raw_id.as_ref() == Some(&entry.id);
		same_content && kinds_match(self.kind, entry.kind)
	}
}

fn kinds_match(local: EntryKind, upstream: EntryKind) -> bool {
	match (local, upstream) {
		(
			EntryKind::File { executable: local },
			EntryKind::File {
				executable: upstream,
			},
		) => !cfg!(unix) || local == upstream,
		(EntryKind::Symlink, EntryKind::Symlink) => true,
		// Where links can be created, a file with the target text is a different kind of entry;
		// elsewhere that file is how a link is represented (`core.symlinks=false`).
		(EntryKind::File { .. }, EntryKind::Symlink) => !symlinks_supported(),
		_ => false,
	}
}

#[cfg(unix)]
fn symlinks_supported() -> bool {
	true
}

/// Probes once whether this process may create symbolic links.
#[cfg(windows)]
fn symlinks_supported() -> bool {
	static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
	*SUPPORTED.get_or_init(|| {
		let link = std::env::temp_dir().join(format!("git-tools-probe-{}", std::process::id()));
		let created = std::os::windows::fs::symlink_file("target", &link).is_ok();
		if created && let Err(error) = fs::remove_file(&link) {
			log::debug!("cannot remove the symlink probe: {error}");
		}
		created
	})
}

#[cfg(not(any(unix, windows)))]
fn symlinks_supported() -> bool {
	false
}

/// Whether metadata describes a directory that cannot redirect traversal elsewhere.
///
/// `Metadata::is_symlink` is also true for Windows junctions and other name-surrogate reparse
/// points, while placeholders of cloud storage (which are no redirections) stay real directories.
pub(crate) fn is_real_directory(metadata: &fs::Metadata) -> bool {
	metadata.is_dir() && !metadata.is_symlink()
}

/// Whether an error means that the path, or one of its parents, does not exist as a directory.
pub(crate) fn is_absent(error: &io::Error) -> bool {
	matches!(
		error.kind(),
		io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
	)
}

/// `fs::canonicalize` without the `\\?\` prefix that Windows adds and git cannot handle.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
	fs::canonicalize(path).map(strip_verbatim)
}

#[cfg(windows)]
fn strip_verbatim(path: PathBuf) -> PathBuf {
	let Some(text) = path.to_str() else {
		return path;
	};
	let Some(rest) = text.strip_prefix(r"\\?\") else {
		return path;
	};
	if let Some(unc) = rest.strip_prefix(r"UNC\") {
		return PathBuf::from(format!(r"\\{unc}"));
	}
	if rest.as_bytes().get(1) == Some(&b':') {
		return PathBuf::from(rest);
	}
	path
}

#[cfg(not(windows))]
fn strip_verbatim(path: PathBuf) -> PathBuf {
	path
}

/// Makes `path` absolute, removes `.` and `..` and resolves symbolic links in the existing part
/// of its *parent*. The last component is kept as it is, so that a link at the path itself is
/// never followed by accident.
///
/// `..` is applied only after the links before it were resolved, so the result is what the
/// operating system would open. Entry points call this once, so that symbolic links *above* the
/// project (`/var` on macOS, `/home` on some Linux distributions) are accepted, while the strict
/// checks of [`ensure_real_directory`] still reject every link *inside* the resolved location.
pub fn resolve_path(path: &Path) -> Result<PathBuf> {
	let absolute = strip_verbatim(std::path::absolute(path).map_err(Error::io(path))?);
	let components: Vec<Component<'_>> = absolute.components().collect();
	let last = components.len().saturating_sub(1);
	let mut resolved = PathBuf::new();
	for (index, component) in components.into_iter().enumerate() {
		match component {
			Component::CurDir => {}
			Component::ParentDir => {
				resolved.pop();
			}
			Component::Normal(name) if index < last => resolved = follow_directory(resolved, name)?,
			other => resolved.push(other.as_os_str()),
		}
	}
	Ok(resolved)
}

/// Appends `name` and resolves links when the result exists.
fn follow_directory(mut base: PathBuf, name: &OsStr) -> Result<PathBuf> {
	base.push(name);
	match fs::symlink_metadata(&base) {
		Ok(_) => match canonicalize(&base) {
			Err(error) if is_absent(&error) => Ok(base),
			result => result.map_err(Error::io(&base)),
		},
		Err(error) if is_absent(&error) => Ok(base),
		Err(error) => Err(Error::io(&base)(error)),
	}
}

/// Creates a directory tree without following symbolic links or reparse points.
pub fn ensure_real_directory(path: &Path) -> Result<PathBuf> {
	let absolute = std::path::absolute(path).map_err(Error::io(path))?;
	let mut current = PathBuf::new();
	for component in absolute.components() {
		current.push(component.as_os_str());
		match fs::symlink_metadata(&current) {
			Ok(metadata) if is_real_directory(&metadata) => {}
			Ok(_) => return Err(Error::PathBlocked(current.display().to_string())),
			Err(error) if error.kind() == io::ErrorKind::NotFound => {
				fs::create_dir(&current).map_err(Error::io(&current))?;
			}
			Err(error) => return Err(Error::io(&current)(error)),
		}
	}
	Ok(absolute)
}

/// Creates a directory and a `.gitignore` that excludes its local working state.
pub fn ensure_ignored_directory(path: &Path) -> Result<PathBuf> {
	let directory = ensure_real_directory(path)?;
	let ignore = directory.join(".gitignore");
	match OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(&ignore)
	{
		Ok(mut file) => {
			use std::io::Write;
			file.write_all(b"*\n").map_err(Error::io(&ignore))?;
		}
		Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
		Err(error) => return Err(Error::io(&ignore)(error)),
	}
	Ok(directory)
}

/// Creates a unique temporary sibling without following an existing filesystem entry.
pub fn create_temporary_file(destination: &Path) -> Result<(PathBuf, File)> {
	let parent = destination.parent().unwrap_or_else(|| Path::new("."));
	ensure_real_directory(parent)?;
	let name = destination
		.file_name()
		.map(|name| name.to_string_lossy().into_owned())
		.unwrap_or_default();
	for attempt in 0..1000_u32 {
		let temporary = parent.join(format!(
			".{name}.git-tools-{}-{attempt}.tmp",
			std::process::id()
		));
		match OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&temporary)
		{
			Ok(file) => return Ok((temporary, file)),
			Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
			Err(error) => return Err(Error::io(&temporary)(error)),
		}
	}
	Err(Error::PathBlocked(destination.display().to_string()))
}

/// Reserves a unique temporary sibling path without deleting an existing entry.
pub fn reserve_temporary_path(destination: &Path) -> Result<PathBuf> {
	let (temporary, file) = create_temporary_file(destination)?;
	drop(file);
	fs::remove_file(&temporary).map_err(Error::io(&temporary))?;
	Ok(temporary)
}

/// Replaces a destination without following a symbolic link or reparse point at that path.
///
/// The rename itself replaces an existing file or symlink atomically, so the destination is
/// never missing in between.
pub fn replace_file(temporary: &Path, destination: &Path) -> Result<()> {
	if let Some(parent) = destination.parent() {
		ensure_real_directory(parent)?;
	}
	match fs::symlink_metadata(destination) {
		Ok(metadata) if is_real_directory(&metadata) => {
			return Err(Error::PathBlocked(destination.display().to_string()));
		}
		Ok(_) => {}
		Err(error) if error.kind() == io::ErrorKind::NotFound => {}
		Err(error) => return Err(Error::io(destination)(error)),
	}
	fs::rename(temporary, destination).map_err(Error::io(destination))?;
	if let Some(parent) = destination.parent() {
		sync_directory(parent)?;
	}
	Ok(())
}

/// Stable, portable directory name for a source cache.
pub fn source_cache_name(name: &str) -> String {
	let mut encoded = String::with_capacity(name.len() * 3);
	for byte in name.bytes() {
		if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
			encoded.push(char::from(byte));
		} else {
			encoded.push('%');
			push_hex_byte(&mut encoded, byte, true);
		}
	}
	encoded
}

/// Returns the raw bytes of an OS string (lossy on platforms without a byte representation).
#[cfg(unix)]
pub fn os_str_bytes(value: &OsStr) -> Vec<u8> {
	use std::os::unix::ffi::OsStrExt;
	value.as_bytes().to_vec()
}

/// Returns the raw bytes of an OS string (lossy on platforms without a byte representation).
#[cfg(not(unix))]
pub fn os_str_bytes(value: &OsStr) -> Vec<u8> {
	value.to_string_lossy().into_owned().into_bytes()
}

/// Everything below a directory, as project-relative paths.
#[derive(Debug, Default)]
pub struct DirectoryListing {
	/// Files, links and special entries.
	pub files: BTreeSet<String>,
	/// Directories, including empty ones.
	pub directories: BTreeSet<String>,
}

/// The project directory that receives the extracted files.
#[derive(Debug, Clone)]
pub struct Workspace {
	root: PathBuf,
	/// Hashes computed in one batch before planning, per hash algorithm and project path.
	/// Every modification of the project clears them.
	hash_cache: RefCell<HashMap<HashAlgo, HashMap<String, ObjectId>>>,
}

impl Workspace {
	/// A workspace for `root`, which is used as it is; see [`Workspace::create`] to verify it.
	pub fn new(root: PathBuf) -> Self {
		Self {
			root,
			hash_cache: RefCell::default(),
		}
	}

	/// Creates a workspace whose root cannot be a symbolic link or reparse point.
	pub fn create(root: PathBuf) -> Result<Self> {
		Ok(Self::new(ensure_real_directory(&root)?))
	}

	/// Project root used for recovery journals and Git attribute lookup.
	pub fn root(&self) -> &Path {
		&self.root
	}

	/// Resolves a validated project-relative path without consulting the filesystem.
	pub fn resolve(&self, rel: &str) -> PathBuf {
		rel
			.split('/')
			.filter(|component| !component.is_empty())
			.fold(self.root.clone(), |path, component| path.join(component))
	}

	/// Finds the outermost existing ancestor of `rel` that is not a real directory.
	pub fn obstruction(&self, rel: &str) -> Result<Option<Obstruction>> {
		find_obstruction(&self.root, rel)
	}

	/// Checks that no ancestor of `rel` could redirect an operation outside the project.
	///
	/// Returns `false` when an ancestor is a plain file or link, which means that nothing can
	/// exist at `rel`, and fails when an ancestor is a link to a directory or a special file.
	pub fn check_ancestors(&self, rel: &str) -> Result<bool> {
		match self.obstruction(rel)? {
			None => Ok(true),
			Some(Obstruction {
				kind: ObstructionKind::Replaceable,
				..
			}) => Ok(false),
			Some(_) => Err(Error::PathBlocked(rel.to_owned())),
		}
	}

	/// Fails unless `rel` can be created below real directories only.
	pub fn ensure_safe_ancestors(&self, rel: &str) -> Result<()> {
		if self.check_ancestors(rel)? {
			Ok(())
		} else {
			Err(Error::PathBlocked(rel.to_owned()))
		}
	}

	/// Determines what currently exists at `rel`.
	pub fn inspect(&self, rel: &str, hashing: Hashing<'_>) -> Result<LocalState> {
		if let Some(obstruction) = self.obstruction(rel)? {
			return Ok(LocalState::Obstructed(obstruction));
		}
		let path = self.resolve(rel);
		let metadata = match fs::symlink_metadata(&path) {
			Ok(metadata) => metadata,
			Err(error) if is_absent(&error) => return Ok(LocalState::Missing),
			Err(error) => return Err(Error::io(&path)(error)),
		};
		if is_real_directory(&metadata) {
			return Ok(LocalState::Directory);
		}
		self.inspect_entry(rel, &path, &metadata, hashing)
	}

	fn inspect_entry(
		&self,
		rel: &str,
		path: &Path,
		metadata: &fs::Metadata,
		hashing: Hashing<'_>,
	) -> Result<LocalState> {
		if metadata.is_symlink() {
			let target = fs::read_link(path).map_err(Error::io(path))?;
			return Ok(LocalState::Entry(LocalEntry {
				kind: EntryKind::Symlink,
				id: blob_id(hashing.algo, &os_str_bytes(target.as_os_str())),
				raw_id: None,
			}));
		}
		if !metadata.is_file() {
			return Ok(LocalState::Special);
		}
		let cached = self
			.hash_cache
			.borrow()
			.get(&hashing.algo)
			.and_then(|hashes| hashes.get(rel))
			.cloned();
		let raw = {
			let file = File::open(path).map_err(Error::io(path))?;
			blob_id_from_reader(hashing.algo, file, metadata.len()).map_err(Error::io(path))?
		};
		let id = match cached {
			Some(id) => id,
			None => self.filtered_id(rel, path, hashing, &raw),
		};
		Ok(LocalState::Entry(LocalEntry {
			kind: EntryKind::File {
				executable: is_executable(metadata),
			},
			raw_id: (raw != id).then_some(raw),
			id,
		}))
	}

	/// The id Git would assign on check-in; the raw id when Git cannot apply its filters.
	fn filtered_id(&self, rel: &str, path: &Path, hashing: Hashing<'_>, raw: &ObjectId) -> ObjectId {
		match git::hash_local_file(&self.root, rel, path, hashing) {
			Ok(id) => id,
			Err(error) => {
				log::warn!(
					"cannot apply Git clean filters to '{}': {error}; comparing raw content",
					path.display()
				);
				raw.clone()
			}
		}
	}

	/// Hashes many regular files with one git process, so that the following [`Self::inspect`]
	/// calls do not have to start a process per file. Failures are not fatal: the files are
	/// then hashed one by one.
	pub fn prehash<'a>(&self, rels: impl IntoIterator<Item = &'a str>, hashing: Hashing<'_>) {
		let candidates: Vec<&str> = rels
			.into_iter()
			// `--stdin-paths` treats a leading double quote as the start of a C-style quoted name.
			.filter(|rel| !rel.starts_with('"'))
			.filter(|rel| fs::symlink_metadata(self.resolve(rel)).is_ok_and(|metadata| metadata.is_file()))
			.collect();
		if candidates.len() < 2 {
			return;
		}
		match git::hash_local_files(&self.root, &candidates, hashing) {
			Ok(ids) => self.remember_hashes(hashing.algo, candidates, ids),
			Err(error) => log::debug!("batch hashing is unavailable: {error}"),
		}
	}

	fn remember_hashes(&self, algo: HashAlgo, rels: Vec<&str>, ids: Vec<ObjectId>) {
		let mut cache = self.hash_cache.borrow_mut();
		cache.entry(algo).or_default().extend(
			rels
				.into_iter()
				.zip(ids)
				.map(|(rel, id)| (rel.to_owned(), id)),
		);
	}

	/// Collects the project paths of every non-directory below the directory `rel`.
	///
	/// Returns `None` when the tree contains names that a synchronization could never have
	/// created (non-UTF-8 or unsafe names), which means that it holds foreign content.
	pub fn list_files(&self, rel: &str) -> Result<Option<DirectoryListing>> {
		let mut output = DirectoryListing::default();
		Ok(collect_files(self, rel, &mut output)?.then_some(output))
	}

	/// Creates the parent directories of `rel` and returns the destination path.
	fn prepare_destination(&self, rel: &str) -> Result<PathBuf> {
		self.ensure_safe_ancestors(rel)?;
		let destination = self.resolve(rel);
		if let Some(parent) = destination.parent() {
			ensure_real_directory(parent)?;
		}
		Ok(destination)
	}

	fn forget_hashes(&self) {
		self.hash_cache.borrow_mut().clear();
	}

	/// Atomically writes a regular file whose content is produced by `fill`.
	pub fn write_file<F>(&self, rel: &str, executable: bool, fill: F) -> Result<()>
	where
		F: FnOnce(&mut File) -> Result<()>,
	{
		self.forget_hashes();
		let destination = self.prepare_destination(rel)?;
		let (temporary, mut file) = create_temporary_file(&destination)?;

		let result = fill(&mut file)
			.and_then(|()| file.sync_all().map_err(Error::io(&temporary)))
			.and_then(|()| set_mode(&temporary, executable));
		drop(file);
		let result = result.and_then(|()| replace_file(&temporary, &destination));

		if result.is_err() {
			discard(&temporary);
		}
		result
	}

	/// Atomically creates a symbolic link pointing to `target`.
	///
	/// On platforms without symlink support the target text is written to a regular file, which
	/// mirrors git's behaviour with `core.symlinks=false`.
	pub fn write_symlink(&self, rel: &str, target: &[u8]) -> Result<()> {
		self.forget_hashes();
		#[cfg(unix)]
		{
			let destination = self.prepare_destination(rel)?;
			write_unix_symlink(&destination, target)
		}
		#[cfg(windows)]
		{
			write_windows_symlink(self, rel, target)
		}
		#[cfg(not(any(unix, windows)))]
		{
			write_symlink_fallback(self, rel, target)
		}
	}

	/// Removes a file, symlink or directory tree and prunes empty parents within the artifact.
	///
	/// A path below a plain file does not exist, so there is nothing to remove.
	pub fn remove(&self, rel: &str, prune_within: &str) -> Result<()> {
		self.forget_hashes();
		if !self.check_ancestors(rel)? {
			return Ok(());
		}
		let path = self.resolve(rel);
		match fs::symlink_metadata(&path) {
			Ok(metadata) if is_real_directory(&metadata) => {
				fs::remove_dir_all(&path).map_err(Error::io(&path))?;
			}
			Ok(_) => fs::remove_file(&path).map_err(Error::io(&path))?,
			Err(error) if is_absent(&error) => return Ok(()),
			Err(error) => return Err(Error::io(&path)(error)),
		}

		if let Some(parent) = path.parent() {
			sync_directory(parent)?;
		}
		self.prune_empty_directories(paths::parent(rel), prune_within)
	}

	/// Removes the directory `rel` when it is empty; anything else is left alone.
	pub fn remove_empty_directory(&self, rel: &str) -> Result<()> {
		if !self.check_ancestors(rel)? {
			return Ok(());
		}
		remove_empty_directory(&self.resolve(rel)).map(drop)
	}

	/// Removes one directory if it is empty; returns whether it is gone.
	fn prune_directory(&self, rel: &str) -> Result<bool> {
		let directory = self.resolve(rel);
		if !remove_empty_directory(&directory)? {
			return Ok(false);
		}
		if let Some(parent) = directory.parent() {
			sync_directory(parent)?;
		}
		Ok(true)
	}

	fn prune_empty_directories(&self, start: &str, prune_within: &str) -> Result<()> {
		let mut current = start;
		while !current.is_empty()
			&& paths::is_under(current, prune_within)
			&& self.prune_directory(current)?
		{
			current = paths::parent(current);
		}
		Ok(())
	}
}

#[cfg(unix)]
fn write_unix_symlink(destination: &Path, target: &[u8]) -> Result<()> {
	use std::os::unix::ffi::OsStrExt;

	let temporary = reserve_temporary_path(destination)?;
	std::os::unix::fs::symlink(OsStr::from_bytes(target), &temporary)
		.map_err(Error::io(&temporary))?;
	replace_file(&temporary, destination).inspect_err(|_| discard(&temporary))
}

fn find_obstruction(root: &Path, rel: &str) -> Result<Option<Obstruction>> {
	let mut current = root.to_path_buf();
	let mut walked = String::new();
	for component in paths::parent(rel).split('/').filter(|c| !c.is_empty()) {
		current.push(component);
		walked = paths::join(&walked, component);
		match classify_ancestor(&current)? {
			Ancestor::Directory => {}
			Ancestor::Missing => return Ok(None),
			Ancestor::Obstruction(kind) => return Ok(Some(Obstruction { path: walked, kind })),
		}
	}
	Ok(None)
}

/// Collects every non-directory below the directory `rel`; `false` means foreign content.
fn collect_files(workspace: &Workspace, rel: &str, output: &mut DirectoryListing) -> Result<bool> {
	let path = workspace.resolve(rel);
	for entry in fs::read_dir(&path).map_err(Error::io(&path))? {
		let entry = entry.map_err(Error::io(&path))?;
		if !collect_entry(workspace, rel, &entry, output)? {
			return Ok(false);
		}
	}
	Ok(true)
}

fn collect_entry(
	workspace: &Workspace,
	rel: &str,
	entry: &fs::DirEntry,
	output: &mut DirectoryListing,
) -> Result<bool> {
	let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
		return Ok(false);
	};
	let child = paths::join(rel, &name);
	if paths::check_repo_path(&child).is_err() {
		return Ok(false);
	}
	let metadata = fs::symlink_metadata(entry.path()).map_err(Error::io(entry.path()))?;
	if is_real_directory(&metadata) {
		output.directories.insert(child.clone());
		return collect_files(workspace, &child, output);
	}
	output.files.insert(child);
	Ok(true)
}

enum Ancestor {
	Directory,
	Missing,
	Obstruction(ObstructionKind),
}

fn classify_ancestor(path: &Path) -> Result<Ancestor> {
	match fs::symlink_metadata(path) {
		Ok(metadata) if is_real_directory(&metadata) => Ok(Ancestor::Directory),
		Ok(metadata) if metadata.is_file() => Ok(Ancestor::Obstruction(ObstructionKind::Replaceable)),
		Ok(metadata) if metadata.is_symlink() => {
			// A link that leads to a directory could redirect every operation below it.
			let leads_to_directory = fs::metadata(path).is_ok_and(|target| target.is_dir());
			Ok(Ancestor::Obstruction(if leads_to_directory {
				ObstructionKind::Unsafe
			} else {
				ObstructionKind::Replaceable
			}))
		}
		Ok(_) => Ok(Ancestor::Obstruction(ObstructionKind::Unsafe)),
		Err(error) if is_absent(&error) => Ok(Ancestor::Missing),
		Err(error) => Err(Error::io(path)(error)),
	}
}

#[cfg(windows)]
fn write_windows_symlink(workspace: &Workspace, rel: &str, target: &[u8]) -> Result<()> {
	use std::os::windows::ffi::OsStringExt;

	let destination = workspace.prepare_destination(rel)?;
	let temporary = reserve_temporary_path(&destination)?;
	let wide: Vec<u16> = String::from_utf8_lossy(target).encode_utf16().collect();
	let target = std::ffi::OsString::from_wide(&wide);
	let result = std::os::windows::fs::symlink_file(&target, &temporary)
		.or_else(|_| std::os::windows::fs::symlink_dir(&target, &temporary));
	match result {
		Ok(()) => replace_file(&temporary, &destination).map_err(|error| {
			discard(&temporary);
			error
		}),
		Err(error) if matches!(error.raw_os_error(), Some(1314 | 1 | 5)) => {
			log::warn!(
				"cannot create a symbolic link at '{rel}': {error}; writing its target as a regular file"
			);
			write_symlink_fallback(workspace, rel, target.to_string_lossy().as_bytes())
		}
		Err(error) => Err(Error::io(&temporary)(error)),
	}
}

#[cfg(not(unix))]
fn write_symlink_fallback(workspace: &Workspace, rel: &str, target: &[u8]) -> Result<()> {
	use std::io::Write;

	workspace.write_file(rel, false, |file| {
		file.write_all(target).map_err(Error::io(rel))
	})
}

#[cfg(unix)]
pub(crate) fn sync_directory(path: &Path) -> Result<()> {
	File::open(path)
		.and_then(|directory| directory.sync_all())
		.map_err(Error::io(path))
}

#[cfg(not(unix))]
pub(crate) fn sync_directory(_path: &Path) -> Result<()> {
	Ok(())
}

pub(crate) fn remove_empty_directory(directory: &Path) -> Result<bool> {
	match fs::remove_dir(directory) {
		Ok(()) => Ok(true),
		Err(error)
			if matches!(
				error.kind(),
				io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
			) =>
		{
			Ok(false)
		}
		Err(error) => Err(Error::io(directory)(error)),
	}
}

#[cfg(unix)]
fn is_executable(metadata: &fs::Metadata) -> bool {
	use std::os::unix::fs::PermissionsExt;
	metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &fs::Metadata) -> bool {
	false
}

fn discard(temporary: &Path) {
	match fs::remove_file(temporary) {
		Ok(()) => {}
		Err(error) if error.kind() == io::ErrorKind::NotFound => {}
		Err(error) => log::warn!(
			"cannot remove temporary file '{}': {error}",
			temporary.display()
		),
	}
}

#[cfg(unix)]
fn set_mode(path: &Path, executable: bool) -> Result<()> {
	use std::os::unix::fs::PermissionsExt;

	let mode = if executable { 0o755 } else { 0o644 };
	fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(Error::io(path))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _executable: bool) -> Result<()> {
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::io::Write;

	const SHA1: HashAlgo = HashAlgo::Sha1;

	fn hashing() -> Hashing<'static> {
		Hashing {
			algo: SHA1,
			git_dir: Path::new("unused"),
		}
	}

	#[test]
	fn source_cache_names_are_portable_and_distinct() {
		assert_eq!(source_cache_name("Core"), "Core");
		assert_eq!(source_cache_name("another source"), "another%20source");
		assert_ne!(source_cache_name("a b"), source_cache_name("a%20b"));
	}

	#[test]
	fn windows_executable_and_symlink_fallbacks_match_upstream() {
		let file = LocalEntry {
			kind: EntryKind::File { executable: false },
			id: blob_id(SHA1, b"target"),
			raw_id: None,
		};
		let executable = crate::git::TreeEntry {
			path: "a".to_owned(),
			kind: EntryKind::File { executable: true },
			id: file.id.clone(),
		};
		assert_eq!(file.matches(&executable), cfg!(not(unix)));
		let link = crate::git::TreeEntry {
			kind: EntryKind::Symlink,
			..executable
		};
		assert_eq!(file.matches(&link), !symlinks_supported());
	}

	fn write_text(ws: &Workspace, name: &str) {
		ws
			.write_file(name, false, |f| {
				f.write_all(name.as_bytes()).map_err(Error::io("x"))
			})
			.unwrap();
	}

	fn workspace() -> (tempfile::TempDir, Workspace) {
		let dir = tempfile::tempdir().unwrap();
		let workspace = Workspace::new(dir.path().to_path_buf());
		(dir, workspace)
	}

	#[test]
	fn writes_and_inspects_files() {
		let (_dir, ws) = workspace();
		assert_eq!(
			ws.inspect("a/b.txt", hashing()).unwrap(),
			LocalState::Missing
		);
		ws
			.write_file("a/b.txt", false, |f| {
				f.write_all(b"hello\n").map_err(Error::io("x"))
			})
			.unwrap();
		assert_eq!(
			ws.inspect("a/b.txt", hashing()).unwrap(),
			LocalState::Entry(LocalEntry {
				kind: EntryKind::File { executable: false },
				id: blob_id(SHA1, b"hello\n"),
				raw_id: None,
			})
		);
		assert_eq!(ws.inspect("a", hashing()).unwrap(), LocalState::Directory);
		assert_eq!(
			ws.inspect("a/b.txt/c", hashing()).unwrap(),
			LocalState::Obstructed(Obstruction {
				path: "a/b.txt".to_owned(),
				kind: ObstructionKind::Replaceable,
			})
		);
	}

	#[test]
	fn remove_prunes_only_inside_boundary() {
		let (dir, ws) = workspace();
		ws
			.write_file("v/x/y/f.txt", false, |f| {
				f.write_all(b"1").map_err(Error::io("x"))
			})
			.unwrap();
		ws.remove("v/x/y/f.txt", "v/x").unwrap();
		assert!(dir.path().join("v").is_dir());
		assert!(!dir.path().join("v/x").exists());
	}

	#[cfg(unix)]
	#[test]
	fn symlinks_are_replaced_not_followed() {
		let (dir, ws) = workspace();
		let outside = tempfile::tempdir().unwrap();
		let victim = outside.path().join("victim");
		fs::write(&victim, "keep").unwrap();
		std::os::unix::fs::symlink(&victim, dir.path().join("f")).unwrap();

		ws
			.write_file("f", false, |f| f.write_all(b"new").map_err(Error::io("x")))
			.unwrap();
		assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
		assert_eq!(fs::read_to_string(dir.path().join("f")).unwrap(), "new");
	}

	#[cfg(unix)]
	#[test]
	fn refuses_to_write_through_symlinked_directories() {
		let (dir, ws) = workspace();
		let outside = tempfile::tempdir().unwrap();
		std::os::unix::fs::symlink(outside.path(), dir.path().join("d")).unwrap();
		assert_eq!(
			ws.inspect("d/f", hashing()).unwrap(),
			LocalState::Obstructed(Obstruction {
				path: "d".to_owned(),
				kind: ObstructionKind::Unsafe,
			})
		);
		let result = ws.write_file("d/f", false, |_| Ok(()));
		assert!(matches!(result, Err(Error::PathBlocked(_))));
	}

	#[cfg(unix)]
	#[test]
	fn refuses_to_remove_through_symlinked_directories() {
		let (dir, ws) = workspace();
		let outside = tempfile::tempdir().unwrap();
		fs::write(outside.path().join("keep"), "safe").unwrap();
		std::os::unix::fs::symlink(outside.path(), dir.path().join("d")).unwrap();
		assert!(matches!(
			ws.remove("d/keep", ""),
			Err(Error::PathBlocked(_))
		));
		assert_eq!(
			fs::read_to_string(outside.path().join("keep")).unwrap(),
			"safe"
		);
	}

	#[cfg(unix)]
	#[test]
	fn replaces_a_symlink_without_touching_its_target() {
		let (dir, ws) = workspace();
		let outside = tempfile::tempdir().unwrap();
		let target = outside.path().join("target");
		fs::write(&target, "safe").unwrap();
		std::os::unix::fs::symlink(&target, dir.path().join("file")).unwrap();
		ws
			.write_file("file", false, |file| {
				file.write_all(b"new").map_err(Error::io("file"))
			})
			.unwrap();
		assert_eq!(fs::read_to_string(&target).unwrap(), "safe");
		assert_eq!(fs::read_to_string(dir.path().join("file")).unwrap(), "new");
	}

	#[test]
	fn temporary_path_reservation_does_not_delete_an_existing_file() {
		let dir = tempfile::tempdir().unwrap();
		let destination = dir.path().join("file");
		let existing = dir
			.path()
			.join(format!(".file.git-tools-{}-0.tmp", std::process::id()));
		fs::write(&existing, "safe").unwrap();
		let reserved = reserve_temporary_path(&destination).unwrap();
		assert_ne!(reserved, existing);
		assert_eq!(fs::read_to_string(&existing).unwrap(), "safe");
	}

	#[cfg(unix)]
	#[test]
	fn refuses_to_create_directories_through_symlinks() {
		let dir = tempfile::tempdir().unwrap();
		let outside = tempfile::tempdir().unwrap();
		std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
		assert!(ensure_real_directory(&dir.path().join("link/child")).is_err());
		assert!(!outside.path().join("child").exists());
	}

	#[test]
	fn replacing_a_file_never_leaves_the_destination_missing() {
		let dir = tempfile::tempdir().unwrap();
		let destination = dir.path().join("f");
		fs::write(&destination, "old").unwrap();
		let (temporary, mut file) = create_temporary_file(&destination).unwrap();
		file.write_all(b"new").unwrap();
		drop(file);
		replace_file(&temporary, &destination).unwrap();
		assert_eq!(fs::read_to_string(&destination).unwrap(), "new");
		assert!(!temporary.exists());
	}

	#[test]
	fn removing_below_a_plain_file_is_a_no_op() {
		let (dir, ws) = workspace();
		fs::write(dir.path().join("f"), "x").unwrap();
		ws.remove("f/child", "").unwrap();
		assert!(dir.path().join("f").is_file());
	}

	#[cfg(unix)]
	#[test]
	fn resolve_path_accepts_links_above_the_project_only() {
		let base = tempfile::tempdir().unwrap();
		let real = base.path().join("real");
		fs::create_dir(&real).unwrap();
		std::os::unix::fs::symlink(&real, base.path().join("alias")).unwrap();

		let resolved = resolve_path(&base.path().join("alias/project/.gitinter")).unwrap();
		assert!(resolved.starts_with(fs::canonicalize(&real).unwrap()));
		assert!(resolved.ends_with("project/.gitinter"));
		let project = resolved.parent().unwrap();
		assert!(ensure_real_directory(project).is_ok());

		std::os::unix::fs::symlink(base.path(), project.join("inner")).unwrap();
		assert!(ensure_real_directory(&project.join("inner/x")).is_err());
	}

	#[test]
	fn batch_hashing_agrees_with_single_file_hashing() {
		let (_dir, ws) = workspace();
		write_text(&ws, "a.txt");
		write_text(&ws, "b.txt");
		ws.prehash(["a.txt", "b.txt"], hashing());
		let LocalState::Entry(entry) = ws.inspect("b.txt", hashing()).unwrap() else {
			panic!("expected a file");
		};
		assert_eq!(entry.id, blob_id(SHA1, b"b.txt"));
	}

	#[test]
	fn resolve_path_applies_parent_components_before_any_check() {
		let base = tempfile::tempdir().unwrap();
		let real = strip_verbatim(fs::canonicalize(base.path()).unwrap());
		let resolved = resolve_path(&base.path().join("new/../.git/cache")).unwrap();
		assert_eq!(resolved, real.join(".git/cache"));
		let plain = resolve_path(&base.path().join("./a/./b")).unwrap();
		assert_eq!(plain, real.join("a/b"));
	}

	#[cfg(unix)]
	#[test]
	fn parent_components_follow_links_that_precede_them() {
		let base = tempfile::tempdir().unwrap();
		let real = fs::canonicalize(base.path()).unwrap();
		fs::create_dir_all(real.join("target/deep")).unwrap();
		std::os::unix::fs::symlink(real.join("target/deep"), real.join("link")).unwrap();
		let resolved = resolve_path(&real.join("link/../x")).unwrap();
		assert_eq!(resolved, real.join("target/x"));
	}

	#[test]
	fn raw_content_matches_even_when_the_project_would_normalize_it() {
		let raw = blob_id(SHA1, b"a\r\nb\r\n");
		let normalized = blob_id(SHA1, b"a\nb\n");
		let entry = LocalEntry {
			kind: EntryKind::File { executable: false },
			id: normalized.clone(),
			raw_id: Some(raw.clone()),
		};
		let upstream = |id: &ObjectId| crate::git::TreeEntry {
			path: "a".to_owned(),
			kind: EntryKind::File { executable: false },
			id: id.clone(),
		};
		assert!(entry.matches(&upstream(&raw)));
		assert!(entry.matches(&upstream(&normalized)));
		assert!(!entry.matches(&upstream(&blob_id(SHA1, b"other"))));
	}

	#[test]
	fn listings_include_empty_directories() {
		let (dir, ws) = workspace();
		fs::create_dir_all(dir.path().join("d/empty")).unwrap();
		fs::create_dir_all(dir.path().join("d/full")).unwrap();
		fs::write(dir.path().join("d/full/f.txt"), "x").unwrap();
		let listing = ws.list_files("d").unwrap().unwrap();
		assert_eq!(listing.files.len(), 1);
		assert!(listing.directories.contains("d/empty"));
		assert!(listing.directories.contains("d/full"));
	}
}
