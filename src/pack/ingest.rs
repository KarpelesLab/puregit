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

struct Decoder<'a, S: ?Sized> {
    algo: HashAlgo,
    data: &'a S,
    body_end: usize,
    entries: Vec<Entry>,
    ids: BTreeMap<ObjectId, usize>,
    waiting: BTreeMap<Key, Vec<usize>>,
    // External bases are appended in their final compressed representation.
    extra: Vec<u8>,
    window: Option<usize>,
    cached: VecDeque<usize>,
    used: usize,
}

impl<S: Source + ?Sized> Decoder<'_, S> {
    fn inflate(&self, row: usize) -> Result<Vec<u8>> {
        let e = &self.entries[row];
        if e.body < self.body_end {
            Ok(self.data.inflate(e.body, e.size)?.0)
        } else {
            compress::inflate_capped(&self.extra[e.body - self.body_end..], e.size)
        }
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
        bytes: Option<Vec<u8>>,
        id: ObjectId,
    ) -> Result<()> {
        let mut ready = Vec::new();
        let mut next = (row, bytes, id);
        loop {
            let (row, bytes, id) = next;
            self.entries[row].resolved = Some((id, ty));
            if let Some(bytes) = bytes {
                self.cache(row, bytes);
            }
            self.ids.insert(id, row);
            for key in [Key::Row(row), Key::Id(id)] {
                if let Some(children) = self.waiting.remove(&key) {
                    ready.extend(children.into_iter().map(|child| (child, row)));
                }
            }
            let Some((child, base)) = ready.pop() else {
                return Ok(());
            };
            let bytes = self.delta(child, base, &self.inflate(child)?)?;
            let id = hash_object(self.algo, ty, &bytes);
            next = (child, Some(bytes), id);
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
            let id = hash_object(self.algo, ty, &data);
            self.resolve(row, ty, Some(data), id)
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
            let start = self.body_end + self.extra.len();
            if self.window.is_some() {
                writer::write_entry_header(&mut self.extra, writer::pack_tag(ty), bytes.len());
            }
            let body = self.body_end + self.extra.len();
            if self.window.is_some() {
                self.extra.extend_from_slice(&compress::deflate(&bytes)?);
            }
            let row = self.entries.len();
            self.entries.push(Entry::new(start, body, bytes.len()));
            self.resolve(row, ty, Some(bytes), id)?;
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
    let count = check_header(data)? as usize;
    decode_from(data, algo, count, data.len(), external, window, |pos, _| {
        if hash_bytes(algo, &data[..pos]) != data[pos..pos + algo.raw_len()] {
            return Err(Error::Pack("pack is corrupt: checksum mismatch".into()));
        }
        Ok(())
    })
}

fn decode_from<S: Source + ?Sized>(
    data: &S,
    algo: HashAlgo,
    count: usize,
    len: usize,
    external: &ExternalResolver<'_>,
    window: Option<usize>,
    verify: impl FnOnce(usize, &[Entry]) -> Result<()>,
) -> Result<Decoded> {
    let reserve = count.min(len / MIN_PACK_ENTRY_SIZE).min(65536);
    let mut decoder = Decoder {
        algo,
        data,
        body_end: len,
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
        let frame = data.frame(start, algo)?;
        let size = frame.size;
        pos = frame.body;
        // Full objects larger than the delta window rarely serve as a
        // base. Keep only their offset and ID. A later delta can reload
        // one on demand using the ordinary cache miss path.
        if window.is_some()
            && size > writer::MAX_DELTA_SIZE
            && let Base::Full(ty) = frame.base
        {
            let (id, consumed) = data.hash_full(pos, algo, ty, size)?;
            decoder.entries.push(Entry::new(start, pos, size));
            pos += consumed;
            decoder.resolve(row, ty, None, id)?;
            continue;
        }
        let (content, len) = data.inflate(pos, size)?;
        if content.len() != size {
            return Err(Error::Pack("pack: incorrect object length".into()));
        }
        decoder.entries.push(Entry::new(start, pos, size));
        pos += len;
        match frame.base {
            Base::Full(ty) => {
                let id = hash_object(algo, ty, &content);
                decoder.resolve(row, ty, Some(content), id)?;
            }
            Base::Id(id) => decoder.push_delta(row, Key::Id(id), content)?,
            Base::Offset(offset) => {
                let base = decoder
                    .entries
                    .binary_search_by_key(&offset, |e| e.start)
                    .map_err(|_| Error::Pack("pack: invalid ofs-delta base".into()))?;
                decoder.push_delta(row, Key::Row(base), content)?;
            }
        }
    }
    let end = pos
        .checked_add(algo.raw_len())
        .filter(|&n| n <= len)
        .ok_or_else(|| Error::Pack("pack: truncated trailing checksum".into()))?;
    verify(pos, &decoder.entries)?;
    decoder.body_end = pos;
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

/// Verify a single seekable pack, returning its index, received ids and
/// final checksum. With `fix_thin`, a *private writable* file is required:
/// missing bases are appended in place after verifying the original pack.
/// Never pass a published pack with `fix_thin` enabled.
#[cfg(feature = "std")]
pub fn index_pack_file(
    file: &mut std::fs::File,
    algo: HashAlgo,
    fix_thin: bool,
    external: &ExternalResolver<'_>,
) -> Result<(Vec<u8>, Vec<ObjectId>, ObjectId)> {
    use std::io::{Seek, SeekFrom, Write};
    let len = usize::try_from(file.metadata()?.len())
        .map_err(|_| Error::Pack("pack: file too large".into()))?;
    let source = FilePack::open(file.try_clone()?, algo)?;
    let mut crcs = Vec::new();
    let decoded = decode_from(
        &source,
        algo,
        source.count,
        len,
        external,
        Some(BASE_CACHE),
        |end, entries| {
            if end + algo.raw_len() != len {
                return Err(Error::Pack("unexpected bytes after pack".into()));
            }
            let mut reader = source.at(0)?;
            let hash = file_checksum(&mut *reader, algo, end, entries, &mut crcs)?;
            if hash != source.hash {
                return Err(Error::Pack("pack is corrupt: checksum mismatch".into()));
            }
            Ok(())
        },
    )?;
    let mut hash = source.hash;
    drop(source);
    let mut ids = Vec::with_capacity(decoded.objects.len());
    let mut meta = Vec::with_capacity(decoded.objects.len() + decoded.extra_offsets.len());
    for (((id, _, _), start), crc) in decoded.objects.into_iter().zip(decoded.offsets).zip(crcs) {
        ids.push(id);
        meta.push((id, start as u64, crc));
    }
    if !decoded.extra_offsets.is_empty() {
        if !fix_thin {
            return Err(Error::Pack("pack: thin pack requires --fix-thin".into()));
        }
        let body = len - algo.raw_len();
        let mut stop = body + decoded.extra.len();
        for (id, start) in decoded.extra_offsets.into_iter().rev() {
            meta.push((
                id,
                start as u64,
                writer::crc32(&decoded.extra[start - body..stop - body]),
            ));
            stop = start;
        }
        let count =
            u32::try_from(meta.len()).map_err(|_| Error::Pack("pack: too many objects".into()))?;
        file.seek(SeekFrom::Start(8))?;
        file.write_all(&count.to_be_bytes())?;
        file.seek(SeekFrom::Start(body as u64))?;
        file.write_all(&decoded.extra)?;
        file.rewind()?;
        hash = checksum_file(file, algo, body + decoded.extra.len())?;
        file.write_all(hash.as_bytes())?;
    }
    let idx = writer::build_index(algo, &mut meta, hash.as_bytes());
    if meta.windows(2).any(|r| r[0].0 == r[1].0) {
        return Err(Error::Pack("pack: duplicate object".into()));
    }
    Ok((idx, ids, hash))
}

#[cfg(feature = "std")]
pub(crate) fn checksum_file(
    reader: &mut impl std::io::Read,
    algo: HashAlgo,
    body_len: usize,
) -> Result<ObjectId> {
    file_checksum(reader, algo, body_len, &[], &mut Vec::new())
}

// Hash the pack and all of its compressed entries in one sequential pass.
#[cfg(feature = "std")]
fn file_checksum(
    reader: &mut impl std::io::Read,
    algo: HashAlgo,
    end: usize,
    entries: &[Entry],
    crcs: &mut Vec<u32>,
) -> Result<ObjectId> {
    use purecrypto::hash::{Digest, Sha1, Sha256};
    fn run<D: Digest>(
        reader: &mut impl std::io::Read,
        algo: HashAlgo,
        end: usize,
        entries: &[Entry],
        crcs: &mut Vec<u32>,
    ) -> Result<ObjectId> {
        let mut digest = D::new();
        let mut buf = [0u8; 32768];
        let mut pos = 0;
        for stop in entries.iter().map(|e| e.start).chain(core::iter::once(end)) {
            let mut crc = compcol::checksum::Crc32::new();
            let is_entry = pos != 0;
            while pos < stop {
                let take = (stop - pos).min(buf.len());
                reader.read_exact(&mut buf[..take])?;
                digest.update(&buf[..take]);
                if is_entry {
                    crc.update(&buf[..take]);
                }
                pos += take;
            }
            if is_entry {
                crcs.push(crc.finalize());
            }
        }
        ObjectId::from_bytes(algo, digest.finalize().as_ref())
    }
    match algo {
        HashAlgo::Sha1 => run::<Sha1>(reader, algo, end, entries, crcs),
        HashAlgo::Sha256 => run::<Sha256>(reader, algo, end, entries, crcs),
    }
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
