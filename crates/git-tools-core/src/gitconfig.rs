//! Parser and writer for the git-config-like syntax used by the configuration and lock files.
//!
//! ```text
//! # comment
//! [section]
//!   key = value            ; trailing comment
//! [section "subsection"]
//!   path = "quoted # value"
//! ```
//!
//! Section and key names are case-insensitive (stored in lowercase); subsections and values are
//! case-sensitive. A value may be quoted; inside quotes `#` and `;` are literal and the escapes
//! `\\`, `\"`, `\n` and `\t` are available. Unquoted values end at `#` or `;`, so paths that
//! contain these characters must be quoted. The same section may appear several times; the
//! parser keeps every occurrence in file order.

use std::path::Path;

use crate::error::{Error, Result};

/// A `key = value` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
	/// The key, in lowercase.
	pub key: String,
	/// The value with quotes and escapes resolved.
	pub value: String,
	/// The 1-based line of the entry.
	pub line: usize,
}

/// A `[name]` or `[name "subsection"]` block with its entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
	/// The section name, in lowercase.
	pub name: String,
	/// The subsection name, if the header has one.
	pub subsection: Option<String>,
	/// The entries of the section in file order.
	pub entries: Vec<Entry>,
	/// The 1-based line of the header.
	pub line: usize,
}

/// Parses a whole document; `origin` is only used in error messages.
pub fn parse(text: &str, origin: &Path) -> Result<Vec<Section>> {
	let mut sections: Vec<Section> = Vec::new();
	let text = text.strip_prefix('\u{feff}').unwrap_or(text);

	for (index, raw) in text.lines().enumerate() {
		let line_number = index + 1;
		let syntax = |message: &str| Error::Syntax {
			path: origin.to_path_buf(),
			line: line_number,
			message: message.to_owned(),
		};

		let line = raw.trim();
		if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
			continue;
		}

		if line.starts_with('[') {
			let (name, subsection) = parse_header(line).map_err(syntax)?;
			sections.push(Section {
				name,
				subsection,
				entries: Vec::new(),
				line: line_number,
			});
			continue;
		}

		let Some(section) = sections.last_mut() else {
			return Err(syntax("entry outside of any section"));
		};
		let (key, value) = parse_entry(line).map_err(syntax)?;
		section.entries.push(Entry {
			key,
			value,
			line: line_number,
		});
	}
	Ok(sections)
}

fn is_name_char(c: char) -> bool {
	c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
}

fn parse_header(line: &str) -> std::result::Result<(String, Option<String>), &'static str> {
	let mut chars = line.strip_prefix('[').unwrap_or(line).chars().peekable();

	let mut name = String::new();
	while let Some(&c) = chars.peek() {
		if !is_name_char(c) {
			break;
		}
		name.push(c.to_ascii_lowercase());
		chars.next();
	}
	if name.is_empty() {
		return Err("section name is missing");
	}

	while chars.next_if(|c| c.is_whitespace()).is_some() {}

	let mut subsection = None;
	if chars.next_if_eq(&'"').is_some() {
		let mut value = String::new();
		loop {
			match chars.next() {
				None => return Err("unterminated subsection name"),
				Some('"') => break,
				Some('\\') => match chars.next() {
					Some(escaped) => value.push(escaped),
					None => return Err("unterminated subsection name"),
				},
				Some(c) => value.push(c),
			}
		}
		subsection = Some(value);
		while chars.next_if(|c| c.is_whitespace()).is_some() {}
	}

	if chars.next() != Some(']') {
		return Err("expected ']' at the end of the section header");
	}
	while chars.next_if(|c| c.is_whitespace()).is_some() {}
	match chars.next() {
		None | Some('#' | ';') => Ok((name, subsection)),
		Some(_) => Err("unexpected text after the section header"),
	}
}

fn parse_entry(line: &str) -> std::result::Result<(String, String), &'static str> {
	let key_end = line
		.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
		.unwrap_or(line.len());
	let (key, rest) = line.split_at(key_end);
	if !key.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
		return Err("expected a key name");
	}
	let Some(value) = rest.trim_start().strip_prefix('=') else {
		return Err("expected 'key = value'");
	};
	Ok((key.to_ascii_lowercase(), parse_value(value)?))
}

fn parse_value(raw: &str) -> std::result::Result<String, &'static str> {
	let mut value = String::new();
	let mut keep = 0;
	let mut in_quotes = false;
	let mut escaped = false;

	for c in raw.trim_start().chars() {
		if escaped {
			value.push(match c {
				'n' => '\n',
				't' => '\t',
				'"' | '\\' => c,
				_ => return Err("unknown escape sequence"),
			});
			keep = value.len();
			escaped = false;
			continue;
		}
		match c {
			'\\' => escaped = true,
			'"' => {
				in_quotes = !in_quotes;
				keep = value.len();
			}
			'#' | ';' if !in_quotes => break,
			_ if in_quotes => {
				value.push(c);
				keep = value.len();
			}
			_ => push_unquoted(&mut value, &mut keep, c),
		}
	}
	if escaped {
		return Err("dangling backslash");
	}
	if in_quotes {
		return Err("unterminated quoted value");
	}
	value.truncate(keep);
	Ok(value)
}

fn push_unquoted(value: &mut String, keep: &mut usize, c: char) {
	value.push(c);
	if !c.is_whitespace() {
		*keep = value.len();
	}
}

/// Appends a section with quoted values to `out`.
pub fn write_section(
	out: &mut String,
	name: &str,
	subsection: Option<&str>,
	entries: &[(&str, &str)],
) {
	out.push('[');
	out.push_str(name);
	if let Some(subsection) = subsection {
		out.push_str(" \"");
		out.push_str(&subsection.replace('\\', "\\\\").replace('"', "\\\""));
		out.push('"');
	}
	out.push_str("]\n");
	for (key, value) in entries {
		out.push_str("  ");
		write_entry(out, key, value);
		out.push('\n');
	}
}

/// Appends a key and its quoted value without indentation or a trailing newline.
pub fn write_entry(out: &mut String, key: &str, value: &str) {
	out.push_str(key);
	out.push_str(" = \"");
	out.push_str(
		&value
			.replace('\\', "\\\\")
			.replace('"', "\\\"")
			.replace('\n', "\\n")
			.replace('\t', "\\t"),
	);
	out.push('"');
}

#[cfg(test)]
mod tests {
	use super::*;

	fn parse_text(text: &str) -> Result<Vec<Section>> {
		parse(text, Path::new("test"))
	}

	#[test]
	fn parses_sections_entries_and_comments() {
		let sections = parse_text(
			r#"
# leading comment
[Source "graphics"]
  repository = "https://example.com/x"   # trailing comment
  branch = main
[artifact "graphics"]
  source = "a/b.svg" ; single file
  target = assets/logo.svg
[artifact "graphics"]
  source = ui
  target = assets/ui
"#,
		)
		.unwrap();

		assert_eq!(sections.len(), 3);
		let mut parsed = sections.iter();
		let source = parsed.next().unwrap();
		assert_eq!(source.name, "source");
		assert_eq!(source.subsection.as_deref(), Some("graphics"));
		assert_eq!(
			source.entries.first().unwrap().value,
			"https://example.com/x"
		);
		assert_eq!(source.entries.get(1).unwrap().value, "main");
		assert_eq!(
			parsed.next().unwrap().entries.first().unwrap().value,
			"a/b.svg"
		);
		let artifact = parsed.next().unwrap().entries.get(1).unwrap();
		assert_eq!(artifact.value, "assets/ui");
		assert_eq!(artifact.line, 11);
	}

	#[test]
	fn handles_quoting_and_escapes() {
		let sections = parse_text(
			"[s]\n a = \"x # y\"\n b = \"q\\\"uote\\\\\"\n c = \"  keep  \"\n d = plain value  \n",
		)
		.unwrap();
		let values: Vec<_> = sections
			.first()
			.unwrap()
			.entries
			.iter()
			.map(|e| e.value.as_str())
			.collect();
		assert_eq!(values, ["x # y", "q\"uote\\", "  keep  ", "plain value"]);
	}

	#[test]
	fn supports_escaped_subsections_and_spaces() {
		let sections = parse_text("[source \"another \\\"source\\\"\"]\n").unwrap();
		assert_eq!(
			sections.first().unwrap().subsection.as_deref(),
			Some("another \"source\"")
		);
	}

	#[test]
	fn reports_line_numbers() {
		let error = parse_text("[ok]\n a = 1\n b\n").unwrap_err();
		assert!(matches!(error, Error::Syntax { line: 3, .. }), "{error}");
		assert!(parse_text("a = 1\n").is_err());
		assert!(parse_text("[open\n").is_err());
		assert!(parse_text("[s \"x]\n").is_err());
		assert!(parse_text("[s]\n a = \"open\n").is_err());
		assert!(parse_text("[s]\n a = \\q\n").is_err());
		assert!(parse_text("[s] junk\n").is_err());
	}

	#[test]
	fn writer_output_parses_back() {
		let mut text = String::new();
		write_section(
			&mut text,
			"source",
			Some("we\"ird\\name"),
			&[("commit", "abc \"x\" # y")],
		);
		let sections = parse_text(&text).unwrap();
		let section = sections.first().unwrap();
		assert_eq!(section.subsection.as_deref(), Some("we\"ird\\name"));
		assert_eq!(section.entries.first().unwrap().value, "abc \"x\" # y");
	}
}
