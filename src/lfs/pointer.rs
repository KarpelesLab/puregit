//! The Git LFS pointer-file format.
//!
//! A pointer is a tiny text blob committed in place of a large file:
//!
//! ```text
//! version https://git-lfs.github.com/spec/v1
//! oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393
//! size 12345
//! ```
//!
//! The first line is always `version`; the remaining keys are sorted
//! alphabetically (`oid`, then `size` for v1). The object id is the lowercase
//! hex SHA-256 of the *file content* (not a git object hash). This module
//! parses, serializes, and cheaply detects that format.
//!
//! **What counts as a pointer** matters beyond parsing: the clean filter leaves
//! a file that already is one alone (see [`Pointer::for_clean`]), and takes
//! anything else for content to be stored. [`Pointer::parse`] therefore accepts
//! exactly what `git lfs` does, which is a little more than the canonical form
//! above: blank lines, CRLF line ends and surrounding whitespace, the two
//! version URLs used before v1, and `ext-<digit>-<name>` lines (left by pointer
//! extensions) before `size`. Keys that are unknown, repeated or out of order
//! make it an ordinary file.

use alloc::string::String;
use alloc::vec::Vec;
use purecrypto::hash::{Digest, Sha256};

use crate::error::{Error, Result};

/// The v1 pointer version URL (the first line's value).
pub const VERSION_URL: &str = "https://git-lfs.github.com/spec/v1";

/// Pre-release version URLs that `git lfs` still takes for v1.
const VERSION_ALIASES: [&str; 2] = [
    "http://git-media.io/v/2",
    "https://hawser.github.com/spec/v1",
];

/// The size at which a blob is no longer considered as a possible pointer: a
/// pointer is *less than* 1024 bytes long, as the Git LFS specification has it.
/// This keeps detection cheap.
pub const MAX_POINTER_LEN: usize = 1024;

/// A parsed LFS pointer: the content's SHA-256 (lowercase hex) and byte size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pointer {
    /// Lowercase hex SHA-256 of the file content (64 chars).
    pub oid: String,
    /// The content size in bytes.
    pub size: u64,
}

/// A transformation recorded by an LFS pointer. The digest identifies
/// the input to the clean operation, checked when smudging in reverse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extension {
    /// Zero-based position among transformations that changed the content.
    pub priority: u8,
    /// Extension name, looked up in trusted configuration.
    pub name: String,
    /// Lowercase SHA-256 of the bytes before this transformation.
    pub oid: String,
}

impl Pointer {
    /// Builds the pointer for a piece of content (hashes it with SHA-256).
    pub fn for_content(content: &[u8]) -> Pointer {
        let digest = Sha256::digest(content);
        Pointer {
            oid: hex_lower(digest.as_ref()),
            size: content.len() as u64,
        }
    }

    /// Hash a file or other byte stream in constant space.
    #[cfg(feature = "std")]
    pub fn from_reader(input: impl std::io::Read) -> Result<Pointer> {
        Self::copy_and_hash(input, std::io::sink())
    }

    /// Copy a stream while computing its size and SHA-256 in constant space.
    #[cfg(feature = "std")]
    pub fn copy_and_hash(
        mut input: impl std::io::Read,
        mut output: impl std::io::Write,
    ) -> Result<Pointer> {
        let mut hash = Sha256::new();
        let mut size = 0u64;
        let mut buf = [0; 64 * 1024];
        loop {
            match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    size = size
                        .checked_add(n as u64)
                        .ok_or_else(|| Error::Io("LFS file too large".into()))?;
                    output.write_all(&buf[..n])?;
                    hash.update(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Pointer {
            oid: hex_lower(hash.finalize().as_ref()),
            size,
        })
    }

    /// The `sha256:<hex>` object id string used in the LFS API and pointer.
    pub fn oid_with_algo(&self) -> String {
        let mut s = String::with_capacity(7 + self.oid.len());
        s.push_str("sha256:");
        s.push_str(&self.oid);
        s
    }

    /// The `ab/cd/<oid>` storage sub-path git-lfs uses under `lfs/objects/`,
    /// or an error if `oid` is not a well-formed SHA-256.
    ///
    /// `Pointer` has public fields, so an oid may reach here without having
    /// gone through [`Pointer::parse`] (e.g. constructed from a batch result).
    /// The byte-index slices below (`&oid[..2]`, `&oid[2..4]`) would panic on a
    /// multibyte char at a non-boundary, and a raw oid could otherwise carry
    /// `..`/`/` traversal segments into a path join. We therefore require the
    /// strict 64-char lowercase-hex shape first, making both unreachable.
    pub fn storage_path(&self) -> Result<String> {
        let oid = &self.oid;
        if oid.len() != 64 || !oid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Error::InvalidOid(alloc::format!(
                "lfs oid is not 64 lowercase hex chars: {oid:?}"
            )));
        }
        Ok(alloc::format!("{}/{}/{}", &oid[..2], &oid[2..4], oid))
    }

    /// Serializes to the canonical pointer bytes (keys sorted, trailing `\n`).
    pub fn serialize(&self) -> Vec<u8> {
        alloc::format!(
            "version {VERSION_URL}\noid sha256:{}\nsize {}\n",
            self.oid,
            self.size
        )
        .into_bytes()
    }

    /// What the clean filter makes of a file's `content`: the pointer that
    /// stands in for it, or `None` if the content is to be recorded as it is.
    ///
    /// That is the case for an empty file, and for one that already is a
    /// pointer — a tracked file whose object was never downloaded. Making a
    /// pointer to *that* would record the pointer's text as the file's content
    /// and lose the reference to the real one.
    pub fn for_clean(content: &[u8]) -> Option<Pointer> {
        if content.is_empty() || Pointer::parse(content).is_ok() {
            return None;
        }
        Some(Pointer::for_content(content))
    }

    /// Cheaply tests whether `blob` *looks like* a pointer (small, and starts
    /// with a known version line). Use [`Pointer::parse`] to fully validate.
    pub fn is_pointer(blob: &[u8]) -> bool {
        blob.len() < MAX_POINTER_LEN
            && blob
                .trim_ascii_start()
                .strip_prefix(b"version ")
                .is_some_and(|rest| {
                    core::iter::once(VERSION_URL)
                        .chain(VERSION_ALIASES)
                        .any(|url| rest.starts_with(url.as_bytes()))
                })
    }

    /// Parses a pointer blob, validating the order of the lines, the version,
    /// the `sha256:` oid (64 lowercase hex chars), and the numeric size. See
    /// the module docs for how far it may stray from the canonical form.
    pub fn parse(blob: &[u8]) -> Result<Pointer> {
        Self::parse_with_extensions(blob).map(|(pointer, _)| pointer)
    }

    /// Serialize with extensions in ascending priority order. Check each
    /// extension key and digest and enforce the pointer size limit.
    pub fn serialize_with_extensions(&self, extensions: &[Extension]) -> Result<Vec<u8>> {
        let mut lines = alloc::format!("version {VERSION_URL}\n");
        let mut ordered: Vec<_> = extensions.iter().collect();
        ordered.sort_unstable_by_key(|e| e.priority);
        for e in ordered {
            if e.name.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(Error::Parse("lfs pointer: invalid extension name".into()));
            }
            lines.push_str(&alloc::format!(
                "ext-{}-{} sha256:{}\n",
                e.priority,
                e.name,
                e.oid
            ));
        }
        lines.push_str(&alloc::format!(
            "oid sha256:{}\nsize {}\n",
            self.oid,
            self.size
        ));
        let bytes = lines.into_bytes();
        Self::parse_with_extensions(&bytes)?;
        Ok(bytes)
    }

    /// Parse the pointer and the extensions in clean order. Only undoing
    /// these steps in reverse gives back the original file content.
    pub fn parse_with_extensions(blob: &[u8]) -> Result<(Pointer, Vec<Extension>)> {
        if blob.len() >= MAX_POINTER_LEN {
            return Err(Error::Parse("lfs pointer: too large".into()));
        }
        let text =
            core::str::from_utf8(blob).map_err(|_| Error::Parse("lfs pointer: non-utf8".into()))?;

        // The keys still expected, in order.
        let mut expected = ["version", "oid", "size"].into_iter().peekable();
        let mut oid = "";
        let mut size = "";
        // The priorities (the digit) of the extensions seen; each is unique.
        let mut extensions: Vec<Extension> = Vec::new();
        for line in text.trim().lines().filter(|l| !l.is_empty()) {
            let (key, value) = line
                .split_once(' ')
                .ok_or_else(|| Error::Parse("lfs pointer: malformed line".into()))?;
            if expected.peek() == Some(&key) {
                expected.next();
                match key {
                    "version" if value != VERSION_URL && !VERSION_ALIASES.contains(&value) => {
                        return Err(Error::Parse("lfs pointer: wrong version".into()));
                    }
                    "oid" => oid = parse_oid(value)?,
                    "size" => size = value,
                    _ => {}
                }
                continue;
            }
            // Only extensions may come in between, and nothing after `size`.
            let priority = extension_priority(key)
                .filter(|p| {
                    expected.peek().is_some() && !extensions.iter().any(|e| e.priority == *p)
                })
                .ok_or_else(|| Error::Parse("lfs pointer: unexpected line".into()))?;
            extensions.push(Extension {
                priority,
                name: key[6..].into(),
                oid: parse_oid(value)?.into(),
            });
        }
        if let Some(key) = expected.next() {
            return Err(Error::Parse(alloc::format!("lfs pointer: missing {key}")));
        }
        // A signed 64-bit number to `git lfs`, though never negative.
        let size: i64 = size
            .parse()
            .map_err(|_| Error::Parse("lfs pointer: invalid size".into()))?;
        let size =
            u64::try_from(size).map_err(|_| Error::Parse("lfs pointer: negative size".into()))?;

        let pointer = Pointer {
            oid: oid.into(),
            size,
        };
        extensions.sort_unstable_by_key(|e| e.priority);
        Ok((pointer, extensions))
    }
}

/// The hex digits of a `sha256:<64 lowercase hex digits>` value.
fn parse_oid(value: &str) -> Result<&str> {
    value
        .strip_prefix("sha256:")
        .filter(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        })
        .ok_or_else(|| Error::Parse("lfs pointer: invalid sha256 oid".into()))
}

/// The priority digit of an extension key, `ext-<digit>-<name>`. As in `git
/// lfs`, only the first character of the name is checked.
fn extension_priority(key: &str) -> Option<u8> {
    match key.strip_prefix("ext-")?.as_bytes() {
        [digit @ b'0'..=b'9', b'-', first, ..]
            if first.is_ascii_alphanumeric() || *first == b'_' =>
        {
            Some(*digit - b'0')
        }
        _ => None,
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_content_matches_known_sha256() {
        // SHA-256 of "hello\n".
        let p = Pointer::for_content(b"hello\n");
        assert_eq!(
            p.oid,
            "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
        );
        assert_eq!(p.size, 6);
        assert_eq!(
            p.storage_path().unwrap(),
            "58/91/5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
        );
    }

    #[test]
    fn storage_path_rejects_bad_oid() {
        // E2/C2: an oid with a multibyte char at a non-boundary must error, not
        // panic on the byte-index slice; traversal/short/uppercase oids too.
        for bad in [
            "aé23",
            "ab",
            "",
            "../../etc/passwd",
            "ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        ] {
            let p = Pointer {
                oid: bad.into(),
                size: 1,
            };
            assert!(
                p.storage_path().is_err(),
                "storage_path({bad:?}) should err"
            );
        }
    }

    #[test]
    fn serialize_parse_roundtrip() {
        let p = Pointer::for_content(b"some large content here");
        let bytes = p.serialize();
        assert!(Pointer::is_pointer(&bytes));
        let back = Pointer::parse(&bytes).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn detects_and_rejects() {
        let good = b"version https://git-lfs.github.com/spec/v1\noid sha256:5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03\nsize 6\n";
        assert!(Pointer::is_pointer(good));
        assert!(Pointer::parse(good).is_ok());

        assert!(!Pointer::is_pointer(b"just a normal file\n"));
        // Wrong version.
        assert!(
            Pointer::parse(b"version https://example.com/v9\noid sha256:00\nsize 1\n").is_err()
        );
        // Uppercase / short oid rejected.
        assert!(
            Pointer::parse(b"version https://git-lfs.github.com/spec/v1\noid sha256:ABC\nsize 1\n")
                .is_err()
        );
    }
    /// The accepted and rejected forms `git lfs clean` was observed to tell
    /// apart (`tests/interop_lfs_case.rs` compares with the real one).
    #[test]
    fn only_what_git_lfs_takes_for_a_pointer_passes_the_clean_filter() {
        const O: &str = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
        let v = alloc::format!("version {VERSION_URL}\n");
        let good = alloc::format!("{v}oid sha256:{O}\nsize 12345\n");
        let padded = |n: usize| alloc::format!("{good}{}", "\n".repeat(n - good.len()));
        for text in [
            good.clone(),
            good.replace('\n', "\r\n"),
            alloc::format!("\n  {}\n", good.replace('\n', "\n\n")),
            good.replace(VERSION_URL, VERSION_ALIASES[0]),
            alloc::format!("{v}ext-1-b sha256:{O}\next-0-a sha256:{O}\noid sha256:{O}\nsize 1"),
            padded(MAX_POINTER_LEN - 1),
            String::new(),
        ] {
            assert_eq!(Pointer::for_clean(text.as_bytes()), None, "{text:?}");
        }
        for text in [
            alloc::format!("{v}size 1\noid sha256:{O}\n"),
            alloc::format!("{good}foo bar\n"),
            alloc::format!("{good}{v}"),
            alloc::format!("{v}ext-0-b sha256:{O}\next-0-a sha256:{O}\noid sha256:{O}\nsize 1"),
            alloc::format!("{v}ext-10-a sha256:{O}\noid sha256:{O}\nsize 1"),
            alloc::format!("{v}oid sha256:{O}\nsize -1\n"),
            alloc::format!("{v}oid sha256:{O}\nsize 9223372036854775808\n"),
            alloc::format!("{v}oid sha256:{O}\n"),
            padded(MAX_POINTER_LEN),
        ] {
            let pointer = Pointer::for_clean(text.as_bytes());
            assert_eq!(
                pointer,
                Some(Pointer::for_content(text.as_bytes())),
                "{text:?}"
            );
        }
        let ext = alloc::format!("{v}ext-0-a sha256:{O}\noid sha256:{O}\nsize 1");
        let (p, steps) = Pointer::parse_with_extensions(ext.as_bytes()).unwrap();
        assert_eq!(steps[0].name, "a");
        assert_eq!(steps[0].priority, 0);
        assert_eq!(
            p.serialize_with_extensions(&steps).unwrap(),
            alloc::format!("{ext}\n").as_bytes()
        );
        assert!(
            Pointer::parse_with_extensions(good.as_bytes())
                .unwrap()
                .1
                .is_empty()
        );
    }
}
