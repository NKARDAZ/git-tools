//! Git object ids and blob hashing for both SHA-1 and SHA-256 repositories.

use std::fmt;
use std::io::{self, Read};

use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::error::{Error, Result};

/// Hash algorithm of a git repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HashAlgo {
	/// The default object format: 40 hexadecimal digits.
	#[default]
	Sha1,
	/// The `sha256` object format: 64 hexadecimal digits.
	Sha256,
}

impl HashAlgo {
	/// Detects the algorithm from the length of a hexadecimal object id.
	pub fn from_hex_len(len: usize) -> Option<Self> {
		match len {
			40 => Some(Self::Sha1),
			64 => Some(Self::Sha256),
			_ => None,
		}
	}

	/// Name used by `git init --object-format` and `extensions.objectformat`.
	pub fn git_name(self) -> &'static str {
		match self {
			Self::Sha1 => "sha1",
			Self::Sha256 => "sha256",
		}
	}
}

/// Appends the two hexadecimal digits of `byte` to `out`.
pub(crate) fn push_hex_byte(out: &mut String, byte: u8, uppercase: bool) {
	for nibble in [byte >> 4, byte & 0x0f] {
		// INVARIANT: a nibble is always below 16, so it is a valid hexadecimal digit.
		let digit = char::from_digit(u32::from(nibble), 16).unwrap_or('0');
		out.push(if uppercase {
			digit.to_ascii_uppercase()
		} else {
			digit
		});
	}
}

/// Full hexadecimal git object id, always lowercase.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId(String);

impl ObjectId {
	/// Parses and validates an object id.
	pub fn parse(text: &str) -> Result<Self> {
		let lowered = text.trim().to_ascii_lowercase();
		if HashAlgo::from_hex_len(lowered.len()).is_some()
			&& lowered.bytes().all(|b| b.is_ascii_hexdigit())
		{
			Ok(Self(lowered))
		} else {
			Err(Error::InvalidObjectId(text.to_owned()))
		}
	}

	fn from_digest(digest: &[u8]) -> Self {
		let mut hex = String::with_capacity(digest.len() * 2);
		for byte in digest {
			push_hex_byte(&mut hex, *byte, false);
		}
		Self(hex)
	}

	/// Returns the hexadecimal representation.
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Returns the hash algorithm this id belongs to.
	pub fn algo(&self) -> HashAlgo {
		HashAlgo::from_hex_len(self.0.len()).unwrap_or_default()
	}
}

impl fmt::Display for ObjectId {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

enum Hasher {
	Sha1(Sha1),
	Sha256(Sha256),
}

impl Hasher {
	fn blob(algo: HashAlgo, len: u64) -> Self {
		let mut hasher = match algo {
			HashAlgo::Sha1 => Self::Sha1(Sha1::new()),
			HashAlgo::Sha256 => Self::Sha256(Sha256::new()),
		};
		hasher.update(b"blob ");
		hasher.update(len.to_string().as_bytes());
		hasher.update(b"\0");
		hasher
	}

	fn update(&mut self, data: &[u8]) {
		match self {
			Self::Sha1(hasher) => hasher.update(data),
			Self::Sha256(hasher) => hasher.update(data),
		}
	}

	fn finish(self) -> ObjectId {
		match self {
			Self::Sha1(hasher) => ObjectId::from_digest(hasher.finalize().as_slice()),
			Self::Sha256(hasher) => ObjectId::from_digest(hasher.finalize().as_slice()),
		}
	}
}

/// Computes the git blob id of `len` bytes read from `reader`.
pub fn blob_id_from_reader<R: Read>(
	algo: HashAlgo,
	mut reader: R,
	len: u64,
) -> io::Result<ObjectId> {
	let mut hasher = Hasher::blob(algo, len);
	let mut buffer = vec![0u8; 64 * 1024];
	loop {
		let read = reader.read(&mut buffer)?;
		if read == 0 {
			break;
		}
		hasher.update(buffer.get(..read).unwrap_or_default());
	}
	Ok(hasher.finish())
}

/// Computes the git blob id of in-memory content.
pub fn blob_id(algo: HashAlgo, content: &[u8]) -> ObjectId {
	let mut hasher = Hasher::blob(algo, content.len() as u64);
	hasher.update(content);
	hasher.finish()
}

#[cfg(test)]
mod tests {
	use super::*;

	const SHA1_ID: &str = "78981922613b2afb6025042ff6bd878ac1994e85";

	#[test]
	fn parses_ids_of_both_algorithms() {
		assert_eq!(ObjectId::parse(SHA1_ID).unwrap().algo(), HashAlgo::Sha1);
		assert_eq!(
			ObjectId::parse(&"a".repeat(64)).unwrap().algo(),
			HashAlgo::Sha256
		);
		assert!(ObjectId::parse("abc").is_err());
		assert!(ObjectId::parse(&"g".repeat(40)).is_err());
		assert_eq!(
			ObjectId::parse(&SHA1_ID.to_uppercase()).unwrap().as_str(),
			SHA1_ID
		);
	}

	#[test]
	fn computes_git_blob_ids() {
		// `printf 'hello\n' | git hash-object --stdin`
		assert_eq!(
			blob_id(HashAlgo::Sha1, b"hello\n").as_str(),
			"ce013625030ba8dba906f756967f9e9ca394464a"
		);
		let streamed = blob_id_from_reader(HashAlgo::Sha1, &b"hello\n"[..], 6).unwrap();
		assert_eq!(streamed, blob_id(HashAlgo::Sha1, b"hello\n"));
		assert_eq!(blob_id(HashAlgo::Sha256, b"hello\n").as_str().len(), 64);
	}
}
