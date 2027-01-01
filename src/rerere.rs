//! Record and reuse a resolution of the same textual conflict.
//!
//! Git identifies a conflict by the two sides of each hunk, in byte
//! order, without labels, ancestor text or surrounding context. The
//! normalized file retains that context so a three-way merge can carry
//! unrelated edits forward when applying a remembered resolution.
use crate::diff::{Merge3Options, merge3_with};
use crate::hash::hash_bytes;
use crate::oid::{HashAlgo, ObjectId};
use alloc::vec::Vec;

/// A conflicted file in the format used for an rr-cache preimage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preimage {
    /// Raw conflict digest, used as the rr-cache directory name.
    pub id: ObjectId,
    /// Normalized conflict markers and the original surrounding bytes.
    pub data: Vec<u8>,
}

/// Classification of a worktree file with respect to conflict markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Image {
    /// No conflict regions remain.
    Resolved,
    /// One or more complete conflict regions.
    Conflicted(Preimage),
    /// Unbalanced or out-of-order conflict markers. Do not learn from this file.
    Incomplete,
}

#[derive(Default, PartialEq, Eq)]
enum Side {
    #[default]
    Left,
    Ancestor,
    Right,
}

#[derive(Default)]
struct Region {
    side: Side,
    left: Vec<u8>,
    right: Vec<u8>,
}

fn append(out: &mut Vec<u8>, regions: &mut [Region], bytes: &[u8]) {
    if let Some(top) = regions.last_mut() {
        match top.side {
            Side::Left => top.left.extend(bytes),
            Side::Right => top.right.extend(bytes),
            Side::Ancestor => (),
        }
    } else {
        out.extend(bytes);
    }
}

/// Normalize ordinary, diff3 or zdiff3 conflict markers of the specified
/// width. Nested conflicts are sorted inside their enclosing side.
pub fn normalize(algo: HashAlgo, data: &[u8], width: usize) -> Image {
    if width == 0 || crate::diff::is_binary(data) {
        return Image::Incomplete;
    }
    let mut regions = Vec::<Region>::new();
    let mut out = Vec::new();
    let mut digest = Vec::new();
    for line in data.split_inclusive(|&b| b == b'\n') {
        let marker = line[0];
        if !b"<|=>".contains(&marker)
            || !line.get(width).is_some_and(u8::is_ascii_whitespace)
            || !line[..width].iter().all(|&c| c == marker)
        {
            append(&mut out, &mut regions, line);
            continue;
        }
        if marker == b'<' {
            regions.push(Region::default());
            continue;
        }
        let Some(region) = regions.last_mut() else {
            // A separator by itself is common in ordinary text.
            append(&mut out, &mut regions, line);
            continue;
        };
        match marker {
            b'|' if region.side == Side::Left => region.side = Side::Ancestor,
            b'=' if region.side != Side::Right => region.side = Side::Right,
            b'>' if region.side == Side::Right => {
                let mut region = regions.pop().unwrap();
                if region.left > region.right {
                    core::mem::swap(&mut region.left, &mut region.right);
                }
                if regions.is_empty() {
                    for bytes in [&region.left, &region.right] {
                        digest.extend(bytes);
                        digest.push(0);
                    }
                }
                let mut normalized = Vec::new();
                for (mark, text) in [
                    (b'<', &region.left[..]),
                    (b'=', &region.right[..]),
                    (b'>', &[][..]),
                ] {
                    normalized.resize(normalized.len() + width, mark);
                    normalized.push(b'\n');
                    normalized.extend(text);
                }
                append(&mut out, &mut regions, &normalized);
            }
            _ => return Image::Incomplete,
        }
    }
    if !regions.is_empty() {
        Image::Incomplete
    } else if digest.is_empty() {
        Image::Resolved
    } else {
        let id = ObjectId::from_bytes(algo, &hash_bytes(algo, &digest))
            .expect("hash length matches algorithm");
        Image::Conflicted(Preimage { id, data: out })
    }
}

impl Preimage {
    /// Apply a resolution using its original preimage as the common base.
    /// Return nothing if the changed context prevents a clean merge.
    pub fn replay(&self, original: &[u8], resolution: &[u8]) -> Option<Vec<u8>> {
        if self.data == original {
            return Some(resolution.to_vec());
        }
        let merged = merge3_with(original, &self.data, resolution, &Merge3Options::new());
        (!merged.conflicted).then_some(merged.merged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_order_and_ancestor() {
        let input =
            b"header\n<<<<<<< HEAD\nqux\n||||||| base\nfoo\n=======\nbar\n>>>>>>> other\nfooter\n";
        let Image::Conflicted(p) = normalize(HashAlgo::Sha1, input, 7) else {
            panic!()
        };
        assert_eq!(p.id.to_hex(), "8a806e15fd3475aff91c3c44f4019660015e5b19");
        assert_eq!(
            p.data,
            b"header\n<<<<<<<\nbar\n=======\nqux\n>>>>>>>\nfooter\n"
        );
        assert_eq!(
            normalize(HashAlgo::Sha1, &p.data, 7),
            Image::Conflicted(p.clone())
        );
        assert_eq!(
            normalize(HashAlgo::Sha1, &input[..33], 7),
            Image::Incomplete
        );
        assert_eq!(
            normalize(HashAlgo::Sha1, b"text\n=======\n", 7),
            Image::Resolved
        );
    }

    #[test]
    fn changed_context_and_multiple_hunks() {
        let a = b"one\ntwo\n<<< A\na\n===\nb\n>>> B\nthree\n<<< A\ny\n===\nx\n>>> B\n";
        let b = b"new\ntwo\n<<< B\nb\n===\na\n>>> A\nthree\n<<< B\nx\n===\ny\n>>> A\n";
        let Image::Conflicted(old) = normalize(HashAlgo::Sha256, a, 3) else {
            panic!()
        };
        let Image::Conflicted(new) = normalize(HashAlgo::Sha256, b, 3) else {
            panic!()
        };
        assert_eq!(old.id, new.id);
        assert_eq!(
            new.replay(&old.data, b"one\ntwo\nboth\nthree\nlast\n")
                .unwrap(),
            b"new\ntwo\nboth\nthree\nlast\n"
        );
        assert!(new.replay(&old.data, b"entirely different\n").is_none());
    }
}
