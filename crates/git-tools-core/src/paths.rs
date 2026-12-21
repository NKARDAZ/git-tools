//! Normalization and validation of repository-relative and workspace-relative paths.
//!
//! All paths handled by the crate are plain `/`-separated strings without leading or trailing
//! slashes; the empty string denotes the root. This keeps the logic platform independent.

use crate::error::{Error, Result};

fn invalid(path: &str, reason: &'static str) -> Error {
	Error::InvalidPath {
		path: path.to_owned(),
		reason,
	}
}

/// Characters that HFS+ ignores when it compares names, so that `.g\u{200c}it` would alias `.git`.
fn is_hfs_ignorable(c: char) -> bool {
	matches!(
		c,
		'\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
	)
}

fn is_git_short_name(name: &str) -> bool {
	name
		.get(..4)
		.is_some_and(|prefix| prefix.eq_ignore_ascii_case("git~"))
		&& name
			.get(4..)
			.is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Checks one path component.
///
/// Names that could alias the `.git` directory or contain control characters are rejected on
/// every platform. Names that only the Windows filesystem cannot represent (device names,
/// alternate data streams, trailing dots and spaces) are rejected when the tool runs on Windows,
/// because only there they cannot be written; other hosts store them without trouble.
fn check_component(whole: &str, component: &str) -> Result<()> {
	if component.chars().any(char::is_control) {
		return Err(invalid(whole, "control characters are not allowed"));
	}
	if component.chars().any(is_hfs_ignorable) {
		return Err(invalid(
			whole,
			"ignorable Unicode characters are not allowed",
		));
	}
	let trimmed = component.trim_end_matches([' ', '.']);
	if trimmed.eq_ignore_ascii_case(".git") || is_git_short_name(trimmed) {
		return Err(invalid(whole, "'.git' directory aliases are not allowed"));
	}
	if cfg!(windows) {
		check_windows_component(whole, component, trimmed)?;
	}
	Ok(())
}

fn check_windows_component(whole: &str, component: &str, trimmed: &str) -> Result<()> {
	if component.contains(':') {
		return Err(invalid(whole, "alternate data streams are not allowed"));
	}
	if trimmed.is_empty() {
		return Err(invalid(
			whole,
			"empty Windows path components are not allowed",
		));
	}
	if trimmed != component {
		return Err(invalid(whole, "trailing dots and spaces are not allowed"));
	}
	let stem = trimmed.split('.').next().unwrap_or(trimmed);
	if is_windows_device_name(stem) {
		return Err(invalid(
			whole,
			"reserved Windows device names are not allowed",
		));
	}
	Ok(())
}

fn is_windows_device_name(stem: &str) -> bool {
	let upper = stem.to_ascii_uppercase();
	matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
		|| upper
			.strip_prefix("COM")
			.or_else(|| upper.strip_prefix("LPT"))
			.is_some_and(|suffix| matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
}

fn normalize(raw: &str) -> Result<String> {
	let mut parts = Vec::new();
	for component in raw.split('/') {
		match component {
			"" | "." => {}
			".." => return Err(invalid(raw, "'..' components are not allowed")),
			other => {
				check_component(raw, other)?;
				parts.push(other);
			}
		}
	}
	Ok(parts.join("/"))
}

/// Normalizes the `remote` part of an import; leading and trailing slashes are ignored.
pub fn normalize_remote(raw: &str) -> Result<String> {
	if raw.contains('\\') {
		return Err(invalid(raw, "repository paths must use '/' separators"));
	}
	normalize(raw)
}

/// Normalizes a project-relative path, which must stay inside the project directory.
///
/// The `.git` directory is always reserved; `reserved` lists further top-level names that the
/// calling tool keeps for itself, such as its working-state directory.
pub fn normalize_local_reserving(raw: &str, reserved: &[&str]) -> Result<String> {
	let unified = raw.replace('\\', "/");
	if unified.starts_with('/') {
		return Err(invalid(raw, "local paths must be relative"));
	}
	if unified
		.split('/')
		.next()
		.is_some_and(|first| first.ends_with(':'))
	{
		return Err(invalid(raw, "drive prefixes are not allowed"));
	}
	let normalized = normalize(&unified)?;
	let first = normalized.split('/').next().unwrap_or_default();
	let taken = first.eq_ignore_ascii_case(".git")
		|| reserved.iter().any(|name| first.eq_ignore_ascii_case(name));
	if taken {
		return Err(invalid(
			raw,
			"the .git directory and the directories of the tools are reserved",
		));
	}
	Ok(normalized)
}

/// Normalizes a project-relative path; see [`normalize_local_reserving`].
pub fn normalize_local(raw: &str) -> Result<String> {
	normalize_local_reserving(raw, &[])
}

/// Validates a path reported by git before it is mapped onto the local filesystem.
pub fn check_repo_path(path: &str) -> Result<()> {
	if path.is_empty() {
		return Err(invalid(path, "empty path"));
	}
	if path.contains('\\') {
		return Err(invalid(
			path,
			"repository paths must not contain backslashes",
		));
	}
	for component in path.split('/') {
		if matches!(component, "" | "." | "..") {
			return Err(invalid(path, "malformed path component"));
		}
		check_component(path, component)?;
	}
	Ok(())
}

/// Returns `true` when `path` equals `dir` or lies inside it. The empty `dir` contains everything.
pub fn is_under(path: &str, dir: &str) -> bool {
	dir.is_empty()
		|| path == dir
		|| path
			.strip_prefix(dir)
			.is_some_and(|rest| rest.starts_with('/'))
}

/// Joins two normalized paths.
pub fn join(base: &str, rest: &str) -> String {
	match (base.is_empty(), rest.is_empty()) {
		(true, _) => rest.to_owned(),
		(_, true) => base.to_owned(),
		_ => format!("{base}/{rest}"),
	}
}

/// Maps a repository path found below `remote` onto the local layout rooted at `local`.
///
/// Returns `None` when `repo_path` is not located at or below `remote`.
pub fn map_to_local(remote: &str, local: &str, repo_path: &str) -> Option<String> {
	let rest = if remote.is_empty() {
		repo_path
	} else if repo_path == remote {
		""
	} else {
		repo_path.strip_prefix(remote)?.strip_prefix('/')?
	};
	Some(join(local, rest))
}

/// Returns the parent of a normalized path (empty string for top-level entries).
pub fn parent(path: &str) -> &str {
	path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// Folds a path the way case-insensitive filesystems compare names.
pub fn fold(path: &str) -> String {
	path.to_uppercase()
}

/// Returns `true` when two local roots are equal or one contains the other.
/// Case is folded because artifact targets must also be safe on case-insensitive filesystems.
pub fn overlaps(a: &str, b: &str) -> bool {
	let a = fold(a);
	let b = fold(b);
	is_under(&a, &b) || is_under(&b, &a)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn normalizes_remote_paths() {
		assert_eq!(normalize_remote("/src//lib/").unwrap(), "src/lib");
		assert_eq!(normalize_remote("").unwrap(), "");
		assert_eq!(normalize_remote(".").unwrap(), "");
		assert!(normalize_remote("a/../b").is_err());
		assert!(normalize_remote("a/.GIT/hooks").is_err());
		assert!(normalize_remote("a/git~1/hooks").is_err());
		assert!(normalize_remote("a/.git./hooks").is_err());
		assert!(normalize_remote("a/.g\u{200c}it/hooks").is_err());
		assert!(normalize_remote("a\nb").is_err());
		assert!(normalize_remote("a/communication").is_ok());
		assert!(normalize_remote("a\\b").is_err());
		assert!(check_repo_path("a\\..\\outside").is_err());
	}

	#[test]
	fn windows_only_names_depend_on_the_host() {
		for name in ["a/file:stream", "a/name.", "a/name ", "a/CON.txt", "a/com1"] {
			assert_eq!(normalize_remote(name).is_err(), cfg!(windows), "{name}");
		}
	}

	#[test]
	fn normalizes_local_paths() {
		assert_eq!(normalize_local("vendor\\lib").unwrap(), "vendor/lib");
		assert_eq!(normalize_local("./").unwrap(), "");
		assert!(normalize_local("/etc").is_err());
		assert!(normalize_local("C:/x").is_err());
		assert!(normalize_local("../x").is_err());
		assert!(normalize_local_reserving(".tool/cache", &[".tool"]).is_err());
		assert!(normalize_local_reserving(".TOOL", &[".tool"]).is_err());
		assert!(normalize_local(".tool/cache").is_ok());
		assert!(normalize_local(".git/config").is_err());
	}

	#[test]
	fn maps_remote_to_local() {
		assert_eq!(
			map_to_local("src", "vendor", "src/a/b.rs").unwrap(),
			"vendor/a/b.rs"
		);
		assert_eq!(
			map_to_local("LICENSE", "third/LICENSE", "LICENSE").unwrap(),
			"third/LICENSE"
		);
		assert_eq!(map_to_local("", "all", "x/y").unwrap(), "all/x/y");
		assert_eq!(map_to_local("src", "", "src/a").unwrap(), "a");
		assert!(map_to_local("src", "v", "srcfoo/a").is_none());
	}

	#[test]
	fn detects_overlaps() {
		assert!(overlaps("a", "a/b"));
		assert!(overlaps("a/b", "a"));
		assert!(overlaps("", "a"));
		assert!(overlaps("Vendor/UI", "vendor/ui"));
		assert!(overlaps("Vendor", "vendor/ui"));
		assert!(overlaps("ß", "SS"));
		assert!(!overlaps("a", "ab"));
	}

	#[test]
	fn computes_parent() {
		assert_eq!(parent("a/b/c"), "a/b");
		assert_eq!(parent("a"), "");
	}
}
