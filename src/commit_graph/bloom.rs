//! Git's changed-path Bloom filters. Each filter describes the tree
//! difference with the first parent, including directory prefixes.
use super::*;
use crate::object::{FileMode, Tree};

const HASHES: u32 = 7;
const BITS: u32 = 10;

// Git uses two seeded MurmurHash3 x86_32 values and derives all k positions
// from them. Version one sign-extends bytes on signed-char platforms.
fn murmur(data: &[u8], mut h: u32, version: u32) -> u32 {
    let k = |chunk: &[u8]| {
        let mut k = 0u32;
        for (i, &b) in chunk.iter().enumerate() {
            let v = if version == 1 {
                b as i8 as u32
            } else {
                b as u32
            };
            // The original code combines whole words with OR and the
            // final partial word with XOR. Sign extension makes this matter.
            if chunk.len() == 4 {
                k |= v << (8 * i);
            } else {
                k ^= v << (8 * i);
            }
        }
        k.wrapping_mul(0xcc9e2d51)
            .rotate_left(15)
            .wrapping_mul(0x1b873593)
    };
    let (blocks, tail) = data.as_chunks::<4>();
    for block in blocks {
        h ^= k(block);
        h = h.rotate_left(13).wrapping_mul(5).wrapping_add(0xe6546b64);
    }
    if !tail.is_empty() {
        h ^= k(tail);
    }
    h ^= data.len() as u32;
    h = (h ^ (h >> 16)).wrapping_mul(0x85ebca6b);
    h = (h ^ (h >> 13)).wrapping_mul(0xc2b2ae35);
    h ^ (h >> 16)
}

fn positions(key: &[u8], version: u32, n: u32, bytes: usize) -> impl Iterator<Item = usize> {
    let a = murmur(key, 0x293ae76f, version);
    let b = murmur(key, 0x7e646e2c, version);
    (0..n).map(move |i| a.wrapping_add(i.wrapping_mul(b)) as usize % (bytes * 8))
}

#[derive(Default)]
pub(super) struct Filters {
    pub index: Vec<u8>,
    pub data: Vec<u8>,
}

impl Filters {
    pub fn parse(index: &[u8], data: &[u8], count: usize) -> Result<Self> {
        if index.is_empty() && data.is_empty() {
            return Ok(Self::default());
        }
        let bad = || Error::Pack("commit-graph: malformed Bloom filter data".into());
        if index.len() != count * 4 || data.len() < 12 || data.len() - 12 > usize::MAX / 8 {
            return Err(bad());
        }
        let mut end = 0;
        for row in 0..count {
            let next = word(index, 4 * row) as usize;
            if next < end || next > data.len() - 12 {
                return Err(bad());
            }
            end = next;
        }
        if !(1..=2).contains(&word(data, 0)) || !(1..=32).contains(&word(data, 4)) {
            return Ok(Self::default());
        }
        Ok(Self {
            index: index.to_vec(),
            data: data.to_vec(),
        })
    }

    pub fn maybe(&self, row: usize, path: &[u8]) -> bool {
        if self.index.is_empty() || path.is_empty() {
            return true;
        }
        let start = if row == 0 {
            0
        } else {
            word(&self.index, 4 * (row - 1)) as usize
        };
        let end = word(&self.index, 4 * row) as usize;
        let bytes = &self.data[12 + start..12 + end];
        let version = word(&self.data, 0);
        // Older producers differ on high bytes. A false positive only
        // costs a tree comparison. A false negative would hide history.
        if bytes.is_empty() || (version == 1 && !path.is_ascii()) {
            return true;
        }
        positions(path, version, word(&self.data, 4), bytes.len())
            .all(|pos| bytes[pos / 8] & (1 << (pos % 8)) != 0)
    }

    pub fn new(version: u32) -> Self {
        let mut data = Vec::new();
        for v in [version, HASHES, BITS] {
            data.extend_from_slice(&v.to_be_bytes());
        }
        Self {
            data,
            index: Vec::new(),
        }
    }

    pub fn push<D: ObjectDatabase>(
        &mut self,
        odb: &D,
        old: Option<ObjectId>,
        new: ObjectId,
    ) -> Result<()> {
        let version = word(&self.data, 0);
        let mut paths = Vec::new();
        let mut todo = alloc::vec![(Vec::new(), old, Some(new))];
        let tree = |id: Option<ObjectId>| -> Result<Tree> {
            let Some(id) = id else {
                return Ok(Tree::default());
            };
            let (ty, data) = odb.read(&id)?;
            if ty != ObjectType::Tree {
                return Err(Error::Pack("commit-graph: expected a tree".into()));
            }
            Tree::parse(odb.algo(), &data)
        };
        let mut full = false;
        'dirs: while let Some((prefix, old, new)) = todo.pop() {
            if old == new {
                continue;
            }
            let trees = [tree(old)?, tree(new)?];
            let mut names = BTreeMap::<&[u8], [_; 2]>::new();
            for (side, t) in trees.iter().enumerate() {
                for entry in &t.entries {
                    names.entry(&entry.name).or_insert([None, None])[side] =
                        Some((entry.mode, entry.id));
                }
            }
            for (name, sides) in names {
                if sides[0] == sides[1] {
                    continue;
                }
                let path = [prefix.as_slice(), name].concat();
                if paths.len() >= 512 || path.len() > 4096 {
                    full = true;
                    break 'dirs;
                }
                let dirs =
                    sides.map(|e| e.and_then(|(mode, id)| (mode == FileMode::Tree).then_some(id)));
                if dirs != [None, None] {
                    todo.push(([path.as_slice(), b"/"].concat(), dirs[0], dirs[1]));
                }
                paths.push(path);
            }
        }
        if full {
            self.data.push(0xff);
        } else if paths.is_empty() {
            self.data.push(0);
        } else {
            let len = (paths.len() * BITS as usize).div_ceil(8);
            let start = self.data.len();
            self.data.resize(start + len, 0);
            for path in paths {
                for pos in positions(&path, version, HASHES, len) {
                    self.data[start + pos / 8] |= 1 << (pos % 8);
                }
            }
        }
        let end = u32::try_from(self.data.len() - 12)
            .map_err(|_| Error::Pack("commit-graph: Bloom data too large".into()))?;
        self.index.extend_from_slice(&end.to_be_bytes());
        Ok(())
    }
}
