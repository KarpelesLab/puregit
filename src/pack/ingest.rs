//! Decoding and indexing incoming packs. Indexing keeps offsets and ids,
//! with a byte-limited window of expanded bases. A forward reference waits
//! on a row or id, never on an expanded delta or reconstructed object.

use super::*;
use crate::hash::{hash_bytes, hash_object};
use alloc::collections::{BTreeMap, VecDeque};

pub(super) const BASE_CACHE: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Row(usize),
    Id(ObjectId),
}

struct Entry {
    start: usize,
    body: usize,
    size: usize,
    parent: Option<usize>,
    depth: usize,
    resolved: Option<(ObjectId, ObjectType)>,
    payload: Option<Vec<u8>>,
    reused: bool,
}

impl Entry {
    fn new(start: usize, body: usize, size: usize) -> Self {
        Self {
            start,
            body,
            size,
            parent: None,
            depth: 0,
            resolved: None,
            payload: None,
            reused: false,
        }
    }
}

struct Decoder<'a> {
    algo: HashAlgo,
    data: &'a [u8],
    entries: Vec<Entry>,
    ids: BTreeMap<ObjectId, usize>,
    waiting: BTreeMap<Key, Vec<usize>>,
    // External bases are appended in their final compressed representation.
    extra: Vec<u8>,
    window: Option<usize>,
    cached: VecDeque<usize>,
    used: usize,
}

impl Decoder<'_> {
    fn inflate(&self, row: usize) -> Result<Vec<u8>> {
        let e = &self.entries[row];
        let src = if e.body < self.data.len() {
            &self.data[e.body..]
        } else {
            &self.extra[e.body - self.data.len()..]
        };
        compress::inflate_capped(src, e.size)
    }

    // Revisit only the part of a chain missing from the cache. All offsets
    // and lengths were checked when the entry was first decoded.
    fn apply(&mut self, mut base: usize, instructions: &[u8]) -> Result<Vec<u8>> {
        let requested = base;
        let mut chain = Vec::new();
        let mut data = loop {
            let entry = &self.entries[base];
            if let Some(bytes) = &entry.payload {
                if let Some(child) = chain.pop() {
                    break delta::apply_delta(bytes, &self.inflate(child)?)?;
                }
                return delta::apply_delta(bytes, instructions);
            }
            let Some(parent) = entry.parent else {
                break self.inflate(base)?;
            };
            chain.push(base);
            base = parent;
        };
        while let Some(child) = chain.pop() {
            data = delta::apply_delta(&data, &self.inflate(child)?)?;
        }
        let result = delta::apply_delta(&data, instructions)?;
        self.cache(requested, data);
        Ok(result)
    }

    fn cache(&mut self, row: usize, bytes: Vec<u8>) {
        if let Some(limit) = self.window {
            // Allow the most recent base to exceed the window by itself.
            // This keeps a linear chain of large objects linear to decode.
            while self.used.saturating_add(bytes.capacity()) > limit {
                let Some(old) = self.cached.pop_front() else {
                    break;
                };
                // Second chance for a shared base used by many siblings.
                if core::mem::take(&mut self.entries[old].reused) {
                    self.cached.push_back(old);
                    continue;
                }
                self.used -= self.entries[old].payload.take().unwrap().capacity();
            }
            self.used += bytes.capacity();
            self.cached.push_back(row);
        }
        self.entries[row].payload = Some(bytes);
    }

    fn resolve(
        &mut self,
        row: usize,
        ty: ObjectType,
        bytes: Vec<u8>,
        mut known: Option<ObjectId>,
    ) -> Result<()> {
        let mut ready = Vec::new();
        let mut next = (row, bytes);
        loop {
            let (row, bytes) = next;
            let id = known
                .take()
                .unwrap_or_else(|| hash_object(self.algo, ty, &bytes));
            self.entries[row].resolved = Some((id, ty));
            self.cache(row, bytes);
            self.ids.insert(id, row);
            for key in [Key::Row(row), Key::Id(id)] {
                if let Some(children) = self.waiting.remove(&key) {
                    ready.extend(children.into_iter().map(|child| (child, row)));
                }
            }
            let Some((child, base)) = ready.pop() else {
                return Ok(());
            };
            next = (child, self.delta(child, base, &self.inflate(child)?)?);
        }
    }

    fn delta(&mut self, row: usize, base: usize, bytes: &[u8]) -> Result<Vec<u8>> {
        let depth = self.entries[base].depth + 1;
        if depth > MAX_DELTA_CHAIN_DEPTH {
            return Err(Error::Pack("pack: delta chain too deep".into()));
        }
        self.entries[row].depth = depth;
        self.entries[row].parent = Some(base);
        self.entries[base].reused = true;
        self.apply(base, bytes)
    }

    fn push_delta(&mut self, row: usize, key: Key, bytes: Vec<u8>) -> Result<()> {
        let base = match key {
            Key::Id(id) => self.ids.get(&id).copied(),
            Key::Row(i) => self.entries[i].resolved.map(|_| i),
        };
        if let Some(base) = base {
            let ty = self.entries[base].resolved.unwrap().1;
            let data = self.delta(row, base, &bytes)?;
            self.resolve(row, ty, data, None)
        } else {
            self.waiting.entry(key).or_default().push(row);
            Ok(())
        }
    }

    fn complete(&mut self, external: &ExternalResolver<'_>) -> Result<()> {
        let keys: Vec<_> = self.waiting.keys().copied().collect();
        for key in keys {
            let Key::Id(id) = key else { continue };
            if !self.waiting.contains_key(&key) {
                continue;
            }
            let (ty, bytes) = match external(&id) {
                Ok(obj) => obj,
                Err(Error::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            if hash_object(self.algo, ty, &bytes) != id {
                return Err(Error::Pack("pack: wrong external delta base".into()));
            }
            let start = self.data.len() + self.extra.len();
            if self.window.is_some() {
                writer::write_entry_header(&mut self.extra, writer::pack_tag(ty), bytes.len());
            }
            let body = self.data.len() + self.extra.len();
            if self.window.is_some() {
                self.extra.extend_from_slice(&compress::deflate(&bytes)?);
            }
            let row = self.entries.len();
            self.entries.push(Entry::new(start, body, bytes.len()));
            self.resolve(row, ty, bytes, Some(id))?;
        }
        if !self.waiting.is_empty() {
            return Err(Error::Pack("pack: unresolved delta base".into()));
        }
        Ok(())
    }
}

pub(super) struct Decoded {
    pub(super) objects: Vec<ExplodedObject>,
    pub(super) offsets: Vec<usize>,
    extra: Vec<u8>,
    extra_offsets: Vec<(ObjectId, usize)>,
    pub(super) end: usize,
}

pub(super) fn decode(
    data: &[u8],
    algo: HashAlgo,
    external: &ExternalResolver<'_>,
    window: Option<usize>,
) -> Result<Decoded> {
    if data.len() < 12 || !data.starts_with(PACK_SIGNATURE) {
        return Err(Error::Pack("pack: bad signature".into()));
    }
    if !matches!(be32(&data[4..8]), 2 | 3) {
        return Err(Error::Pack("pack: unsupported version".into()));
    }
    let count = be32(&data[8..12]) as usize;
    let reserve = count.min(data.len() / MIN_PACK_ENTRY_SIZE).min(65536);
    let mut decoder = Decoder {
        algo,
        data,
        entries: Vec::with_capacity(reserve),
        ids: BTreeMap::new(),
        waiting: BTreeMap::new(),
        extra: Vec::new(),
        window,
        cached: VecDeque::new(),
        used: 0,
    };
    let mut pos = 12;
    for row in 0..count {
        let start = pos;
        let (kind, size, hdr) = parse_entry_header_at(data, pos)?;
        pos += hdr;
        let base = match kind {
            PackObjectType::OfsDelta => {
                let (dist, n) = read_offset_varint(data, pos)?;
                pos += n;
                let offset = start
                    .checked_sub(dist)
                    .filter(|&v| v >= 12 && v < start)
                    .ok_or_else(|| Error::Pack("pack: invalid ofs-delta base".into()))?;
                let base = decoder
                    .entries
                    .binary_search_by_key(&offset, |e| e.start)
                    .map_err(|_| Error::Pack("pack: invalid ofs-delta base".into()))?;
                Some(Key::Row(base))
            }
            PackObjectType::RefDelta => {
                let id = data
                    .get(pos..pos + algo.raw_len())
                    .ok_or_else(|| Error::Pack("pack: truncated ref-delta base id".into()))?;
                pos += id.len();
                Some(Key::Id(ObjectId::from_bytes(algo, id)?))
            }
            _ => None,
        };
        let (content, len) = compress::inflate_exact(&data[pos..], size)?;
        if content.len() != size {
            return Err(Error::Pack("pack: incorrect object length".into()));
        }
        decoder.entries.push(Entry::new(start, pos, size));
        pos += len;
        match base {
            Some(base) => decoder.push_delta(row, base, content)?,
            None => decoder.resolve(
                row,
                kind.as_object_type().expect("base type"),
                content,
                None,
            )?,
        }
    }
    let end = pos
        .checked_add(algo.raw_len())
        .filter(|&n| n <= data.len())
        .ok_or_else(|| Error::Pack("pack: truncated trailing checksum".into()))?;
    if hash_bytes(algo, &data[..pos]) != data[pos..end] {
        return Err(Error::Pack("pack is corrupt: checksum mismatch".into()));
    }
    decoder.data = &data[..pos];
    decoder.complete(external)?;
    let mut objects = Vec::with_capacity(count);
    let mut offsets = Vec::with_capacity(count);
    let mut extra_offsets = Vec::new();
    for (row, entry) in decoder.entries.into_iter().enumerate() {
        let (id, ty) = entry
            .resolved
            .ok_or_else(|| Error::Pack("pack: missing delta base".into()))?;
        if row < count {
            offsets.push(entry.start);
            objects.push((
                id,
                ty,
                if window.is_none() {
                    entry.payload.unwrap()
                } else {
                    Vec::new()
                },
            ));
        } else {
            extra_offsets.push((id, entry.start));
        }
    }
    Ok(Decoded {
        objects,
        offsets,
        extra: decoder.extra,
        extra_offsets,
        end,
    })
}

/// Validate one pack, compute a v2 index and return the consumed input length.
/// Existing compressed entries are preserved byte-for-byte. With `fix_thin`,
/// append each external base once and recompute the count and checksum. The
/// returned ids are those received over the wire, excluding appended bases.
pub fn index_pack_prefix(
    data: &[u8],
    algo: HashAlgo,
    fix_thin: bool,
    external: &ExternalResolver<'_>,
) -> Result<(PackOutput, Vec<ObjectId>, usize)> {
    let decoded = decode(data, algo, external, Some(BASE_CACHE))?;
    let end = decoded.end;
    let ids = decoded.objects.iter().map(|o| o.0).collect();
    let output = index(data, algo, fix_thin, decoded)?;
    Ok((output, ids, end))
}

fn index(data: &[u8], algo: HashAlgo, fix_thin: bool, decoded: Decoded) -> Result<PackOutput> {
    let Decoded {
        objects,
        mut offsets,
        extra,
        extra_offsets,
        end,
    } = decoded;
    if !fix_thin && !extra_offsets.is_empty() {
        return Err(Error::Pack("pack: thin pack requires --fix-thin".into()));
    }

    let mut meta = Vec::with_capacity(objects.len() + extra_offsets.len());
    let body_len = end - algo.raw_len();
    offsets.push(body_len);
    for ((id, _, _), range) in objects.into_iter().zip(offsets.windows(2)) {
        meta.push((
            id,
            range[0] as u64,
            writer::crc32(&data[range[0]..range[1]]),
        ));
    }
    let mut pack = Vec::with_capacity(end + extra.len());
    pack.extend_from_slice(&data[..body_len]);
    let hash = if extra_offsets.is_empty() {
        data[body_len..end].to_vec()
    } else {
        pack.extend_from_slice(&extra);
        let mut end = pack.len();
        for (id, start) in extra_offsets.into_iter().rev() {
            meta.push((id, start as u64, writer::crc32(&pack[start..end])));
            end = start;
        }
        let count =
            u32::try_from(meta.len()).map_err(|_| Error::Pack("pack: too many objects".into()))?;
        pack[8..12].copy_from_slice(&count.to_be_bytes());
        hash_bytes(algo, &pack)
    };
    pack.extend_from_slice(&hash);
    let idx = writer::build_index(algo, &mut meta, &hash);
    if meta.windows(2).any(|r| r[0].0 == r[1].0) {
        return Err(Error::Pack("pack: duplicate object".into()));
    }
    Ok(PackOutput {
        pack,
        idx,
        hash: ObjectId::from_bytes(algo, &hash)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicted_chains_and_forward_references() {
        for algo in [HashAlgo::Sha1, HashAlgo::Sha256] {
            let blob = |data: &[u8]| hash_object(algo, ObjectType::Blob, data);
            let mut pack = b"PACK\0\0\0\x02\0\0\0\x06".to_vec();
            // First two entries wait on "a" and "ab". Reuse the same
            // chain after unrelated objects evict every one of its rows.
            let mut add = |base: Option<&[u8]>, data: &[u8]| {
                let bytes = match base {
                    Some(base) => delta::create_delta(base, data),
                    None => data.to_vec(),
                };
                writer::write_entry_header(
                    &mut pack,
                    if base.is_some() { 7 } else { 3 },
                    bytes.len(),
                );
                if let Some(base) = base {
                    pack.extend_from_slice(blob(base).as_bytes());
                }
                pack.extend_from_slice(&compress::deflate(&bytes).unwrap());
            };
            add(Some(b"ab"), b"abc");
            add(Some(b"a"), b"ab");
            add(None, b"a");
            add(None, b"unrelated");
            add(Some(b"abc"), b"abcd");
            add(Some(b"ab"), b"abe");
            pack.extend(hash_bytes(algo, &pack));
            let decoded = decode(&pack, algo, &|_| panic!("all bases in pack"), Some(1)).unwrap();
            let expected: &[&[u8]] = &[b"abc", b"ab", b"a", b"unrelated", b"abcd", b"abe"];
            for ((id, _, bytes), data) in decoded.objects.iter().zip(expected) {
                assert_eq!(*id, blob(data));
                assert!(bytes.is_empty());
            }
            let out = index(&pack, algo, false, decoded).unwrap();
            assert_eq!(out.pack, pack);
            assert!(
                verify_pack(&out.pack, &out.idx, algo, &|_| unreachable!())
                    .unwrap()
                    .is_ok()
            );
        }
    }
}
