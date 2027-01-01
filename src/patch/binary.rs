//! Git's binary patch format. Each block contains a zlib-wrapped literal
//! or pack delta, split into base85 lines of up to 52 compressed bytes.
use crate::error::{Error, Result};
use crate::pack::delta::{apply_delta, create_delta};
use alloc::format;
use alloc::vec::Vec;

const ALPHABET: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

/// One direction of a binary patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binary {
    /// Entire replacement contents.
    Literal(Vec<u8>),
    /// Packfile delta instructions to apply to the original contents.
    Delta(Vec<u8>),
}

fn bad() -> Error {
    Error::Parse("corrupt binary patch".into())
}

impl Binary {
    /// Decode one block following `GIT binary patch` or the preceding block.
    /// Bound inflated bytes by both the header and the caller's limit.
    pub fn parse(bytes: &[u8], limit: usize) -> Result<(Self, &[u8])> {
        let end = bytes.iter().position(|&c| c == b'\n').ok_or_else(bad)?;
        let header = core::str::from_utf8(&bytes[..end]).map_err(|_| bad())?;
        let (kind, len) = header.split_once(' ').ok_or_else(bad)?;
        let len: usize = len.parse().map_err(|_| bad())?;
        if len > limit || !matches!(kind, "literal" | "delta") {
            return Err(bad());
        }
        let mut values = [u8::MAX; 256];
        for (n, &c) in ALPHABET.iter().enumerate() {
            values[c as usize] = n as u8;
        }
        let mut rest = &bytes[end + 1..];
        let mut compressed = Vec::new();
        for line in rest.split_inclusive(|&c| c == b'\n') {
            rest = &rest[line.len()..];
            let row = line.strip_suffix(b"\n").ok_or_else(bad)?;
            if row.is_empty() {
                break;
            }
            let count = match row[0] {
                c @ b'A'..=b'Z' => c - b'A' + 1,
                c @ b'a'..=b'z' => c - b'a' + 27,
                _ => return Err(bad()),
            } as usize;
            if row.len() != 1 + count.div_ceil(4) * 5 {
                return Err(bad());
            }
            let at = compressed.len();
            for group in row[1..].as_chunks::<5>().0 {
                let mut word = 0u32;
                for &c in group {
                    let n = values[c as usize];
                    if n == u8::MAX {
                        return Err(bad());
                    }
                    word = word
                        .checked_mul(85)
                        .and_then(|v| v.checked_add(n as u32))
                        .ok_or_else(bad)?;
                }
                compressed.extend(word.to_be_bytes());
            }
            compressed.truncate(at + count);
        }
        let (data, used) = crate::compress::inflate_exact(&compressed, len)?;
        if data.len() != len || used != compressed.len() {
            return Err(bad());
        }
        Ok((
            if kind == "literal" {
                Self::Literal(data)
            } else {
                Self::Delta(data)
            },
            rest,
        ))
    }

    /// Reconstruct the resulting blob.
    pub fn apply(&self, base: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::Literal(v) => Ok(v.clone()),
            Self::Delta(d) => apply_delta(base, d),
        }
    }
}

fn block(out: &mut Vec<u8>, base: &[u8], target: &[u8]) -> Result<()> {
    let mut bytes = crate::compress::deflate(target)?;
    let mut header = format!("literal {}\n", target.len());
    // The delta encoder builds a table of every base position. Bound it
    // separately from the size of the literal being written.
    if (16..=128 * 1024).contains(&base.len()) && (16..=128 * 1024).contains(&target.len()) {
        let delta = create_delta(base, target);
        let compressed = crate::compress::deflate(&delta)?;
        if compressed.len() < bytes.len() {
            header = format!("delta {}\n", delta.len());
            bytes = compressed;
        }
    }
    out.extend(header.as_bytes());
    for row in bytes.chunks(52) {
        let size = row.len() as u8;
        out.push(if size <= 26 {
            b'A' + size - 1
        } else {
            b'a' + (size - 27)
        });
        for group in row.chunks(4) {
            let mut data = [0; 4];
            data[..group.len()].copy_from_slice(group);
            let mut n = u32::from_be_bytes(data);
            let mut encoded = [0; 5];
            for c in encoded.iter_mut().rev() {
                *c = ALPHABET[(n % 85) as usize];
                n /= 85;
            }
            out.extend(encoded);
        }
        out.push(b'\n');
    }
    out.push(b'\n');
    Ok(())
}

/// Generate a reversible binary patch, including the marker line.
pub fn binary_patch(old: &[u8], new: &[u8]) -> Result<Vec<u8>> {
    let mut out = b"GIT binary patch\n".to_vec();
    block(&mut out, old, new)?;
    block(&mut out, new, old)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip_both_directions() {
        let old: Vec<_> = (0..=255).cycle().take(4096).collect();
        let mut new = old.clone();
        new[1024..1027].copy_from_slice(b"new");
        let data = binary_patch(&old, &new).unwrap();
        let (forward, rest) = Binary::parse(&data[b"GIT binary patch\n".len()..], 4096).unwrap();
        assert!(matches!(forward, Binary::Delta(_)));
        assert_eq!(forward.apply(&old).unwrap(), new);
        let (reverse, rest) = Binary::parse(rest, 4096).unwrap();
        assert!(rest.is_empty());
        assert_eq!(reverse.apply(&new).unwrap(), old);
    }
    #[test]
    fn corrupt_base85() {
        assert!(Binary::parse(b"literal 4\nD~~~~~\n\n", 4).is_err());
        assert!(Binary::parse(b"literal 4\nLcmZR`&r1aW0+Ink\n\n", 3).is_err());
        assert_eq!(
            Binary::parse(b"literal 4\nLcmZR`&r1aW0+Ink\n\n", 4)
                .unwrap()
                .0
                .apply(b"")
                .unwrap(),
            b"\0one"
        );
    }
}
