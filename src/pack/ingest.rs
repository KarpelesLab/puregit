//! Single-pass decoding and indexing of incoming packs. Each resolved payload
//! has one owner. A delta whose base follows it waits on an id (or offset)
//! instead of assuming that it is external.

use super::*;
use crate::hash::{hash_bytes, hash_object};
use alloc::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Offset(usize),
    Id(ObjectId),
}

struct Pending {
    row: usize,
    delta: Vec<u8>,
}

struct Decoder {
    algo: HashAlgo,
    objects: Vec<Option<ExplodedObject>>,
    offsets: Vec<usize>,
    bases: BTreeMap<Key, usize>,
    waiting: BTreeMap<Key, Vec<Pending>>,
    external: Vec<ExplodedObject>,
}

impl Decoder {
    /// Completing a base can unlock either kind of delta, recursively. Use
    /// an explicit list to keep arbitrarily long chains off the stack.
    fn resolve(&mut self, row: usize, ty: ObjectType, bytes: Vec<u8>) -> Result<()> {
        let mut ready = alloc::vec![(row, bytes)];
        while let Some((row, data)) = ready.pop() {
            let id = hash_object(self.algo, ty, &data);
            for key in [Key::Offset(self.offsets[row]), Key::Id(id)] {
                self.bases.insert(key, row);
                if let Some(children) = self.waiting.remove(&key) {
                    for p in children {
                        ready.push((p.row, delta::apply_delta(&data, &p.delta)?));
                    }
                }
            }
            self.objects[row] = Some((id, ty, data));
        }
        Ok(())
    }

    fn push_delta(&mut self, row: usize, base: Key, delta: Vec<u8>) -> Result<()> {
        if let Some(&i) = self.bases.get(&base) {
            let (_, ty, data) = self.objects[i].as_ref().expect("resolved base");
            self.resolve(row, *ty, delta::apply_delta(data, &delta)?)
        } else {
            self.waiting
                .entry(base)
                .or_default()
                .push(Pending { row, delta });
            Ok(())
        }
    }

    fn complete(&mut self, resolve_external: &ExternalResolver<'_>) -> Result<()> {
        // Try every remaining id once. A missing id may itself be derived
        // from a different external base, so defer errors until the end.
        let keys: Vec<_> = self.waiting.keys().copied().collect();
        for key in keys {
            let Key::Id(id) = key else { continue };
            if !self.waiting.contains_key(&key) {
                continue;
            }
            let (ty, bytes) = match resolve_external(&id) {
                Ok(obj) => obj,
                Err(Error::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            if hash_object(self.algo, ty, &bytes) != id {
                return Err(Error::Pack("pack: wrong external delta base".into()));
            }
            for p in self.waiting.remove(&key).unwrap_or_default() {
                self.resolve(p.row, ty, delta::apply_delta(&bytes, &p.delta)?)?;
            }
            self.external.push((id, ty, bytes));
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
    external: Vec<ExplodedObject>,
    pub(super) end: usize,
}

pub(super) fn decode(
    data: &[u8],
    algo: HashAlgo,
    external: &ExternalResolver<'_>,
) -> Result<Decoded> {
    if data.len() < 12 || !data.starts_with(PACK_SIGNATURE) {
        return Err(Error::Pack("pack: bad signature".into()));
    }
    if !matches!(be32(&data[4..8]), 2 | 3) {
        return Err(Error::Pack("pack: unsupported version".into()));
    }
    let count = be32(&data[8..12]) as usize;
    let reserve = count.min(data.len() / MIN_PACK_ENTRY_SIZE);
    let mut decoder = Decoder {
        algo,
        objects: Vec::with_capacity(reserve),
        offsets: Vec::with_capacity(reserve),
        bases: BTreeMap::new(),
        waiting: BTreeMap::new(),
        external: Vec::new(),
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
                Some(Key::Offset(offset))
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
        pos += len;
        decoder.offsets.push(start);
        decoder.objects.push(None);
        match base {
            Some(base) => decoder.push_delta(row, base, content)?,
            None => decoder.resolve(row, kind.as_object_type().expect("base type"), content)?,
        }
    }
    let end = pos
        .checked_add(algo.raw_len())
        .filter(|&n| n <= data.len())
        .ok_or_else(|| Error::Pack("pack: truncated trailing checksum".into()))?;
    if hash_bytes(algo, &data[..pos]) != data[pos..end] {
        return Err(Error::Pack("pack is corrupt: checksum mismatch".into()));
    }
    decoder.complete(external)?;
    let objects = decoder
        .objects
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| Error::Pack("pack: missing delta base".into()))?;
    Ok(Decoded {
        objects,
        offsets: decoder.offsets,
        external: decoder.external,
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
    let decoded = decode(data, algo, external)?;
    let end = decoded.end;
    let ids = decoded.objects.iter().map(|o| o.0).collect();
    let output = index(data, algo, fix_thin, decoded)?;
    Ok((output, ids, end))
}

#[cfg(any(feature = "server", all(feature = "client", feature = "std")))]
pub(crate) fn receive_pack(
    data: &[u8],
    algo: HashAlgo,
    limit: usize,
    external: &ExternalResolver<'_>,
) -> Result<(Vec<ExplodedObject>, Option<PackOutput>)> {
    let mut decoded = decode(data, algo, external)?;
    if decoded.end != data.len() {
        return Err(Error::Pack("unexpected bytes after pack".into()));
    }
    if decoded.objects.len() < limit {
        return Ok((decoded.objects, None));
    }
    let mut objects = Vec::with_capacity(decoded.objects.len());
    for (id, ty, bytes) in &mut decoded.objects {
        objects.push((*id, *ty, core::mem::take(bytes)));
    }
    Ok((objects, Some(index(data, algo, true, decoded)?)))
}

fn index(data: &[u8], algo: HashAlgo, fix_thin: bool, decoded: Decoded) -> Result<PackOutput> {
    let Decoded {
        objects,
        mut offsets,
        external,
        end,
    } = decoded;
    if !fix_thin && !external.is_empty() {
        return Err(Error::Pack("pack: thin pack requires --fix-thin".into()));
    }

    let mut meta = Vec::with_capacity(objects.len() + external.len());
    let body_len = end - algo.raw_len();
    offsets.push(body_len);
    for ((id, _, _), range) in objects.into_iter().zip(offsets.windows(2)) {
        meta.push((
            id,
            range[0] as u64,
            writer::crc32(&data[range[0]..range[1]]),
        ));
    }
    let mut pack = data[..body_len].to_vec();
    let hash = if external.is_empty() {
        data[body_len..end].to_vec()
    } else {
        for (id, ty, payload) in external {
            let start = pack.len();
            writer::write_entry_header(&mut pack, writer::pack_tag(ty), payload.len());
            pack.extend_from_slice(&compress::deflate(&payload)?);
            meta.push((id, start as u64, writer::crc32(&pack[start..])));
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
