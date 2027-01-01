//! Writing packfiles and their indexes.
//!
//! [`PackWriter`] serializes a set of objects into a version-2 packfile and the
//! matching v2 `.idx`. Each object is delta-compressed against a small window of
//! recent same-type objects (`OFS_DELTA`, via [`super::delta::create_delta`])
//! when that yields a smaller on-pack stream, and stored as its own zlib stream
//! otherwise. Objects registered via [`PackWriter::add_external_base`] — objects
//! the receiver already has — can serve as `REF_DELTA` bases without being
//! written, producing a *thin* pack for push/fetch. The pack this produces is
//! read back by [`super::Pack`] / [`super::PackIndex`], and is exactly what a
//! fetch/push/serve path streams to a peer.
//!
//! The `.idx` carries the per-object CRC-32 git stores for integrity, computed
//! over each object's on-pack bytes (header + compressed data).

use crate::hash::hash_bytes;
use alloc::borrow::Cow;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use purecrypto::hash::{Digest, Sha1, Sha256};

use crate::compress;
use crate::error::Result;
use crate::hash::hash_object;
use crate::object::ObjectType;
use crate::oid::{HashAlgo, ObjectId};

/// Accumulates objects and emits a packfile plus its index.
pub struct PackWriter {
    algo: HashAlgo,
    /// Unique objects to write, keyed by id (dedup on insert).
    entries: Vec<Entry>,
    ids: BTreeSet<ObjectId>,
    /// Objects the *receiver* already has, offered as `REF_DELTA` bases but not
    /// written to the pack — this is what makes a "thin" pack (see
    /// [`PackWriter::add_external_base`]).
    external_bases: Vec<Entry>,
}

#[derive(Clone)]
struct Entry {
    id: ObjectId,
    ty: ObjectType,
    payload: Vec<u8>,
}

enum Input<'a> {
    Buffered(Cow<'a, Entry>),
    #[cfg(feature = "std")]
    Stream(crate::odb::ObjectStream),
}

/// The packfile type tag for an `OFS_DELTA` entry.
const OFS_DELTA_TAG: u8 = 6;

/// The packfile type tag for a `REF_DELTA` entry (base referenced by object id).
const REF_DELTA_TAG: u8 = 7;

/// How many external (thin-pack) bases of a matching type to try per object.
const EXTERNAL_BASE_WINDOW: usize = 16;

/// Objects larger than this are never deltified (and never used as a base): the
/// `create_delta` base index holds one entry per base byte, so we bound its cost
/// and memory. Larger objects are stored raw — still correct, just not deltified.
pub(super) const MAX_DELTA_SIZE: usize = 1 << 20;

/// How many recent same-type bases to try deltifying each object against.
const DELTA_WINDOW: usize = 10;

/// A candidate delta base: a full (undeltified) object already written to the
/// pack, referenced by its type, byte offset, and index into `entries`.
struct BaseCand<'a> {
    offset: u64,
    entry: Cow<'a, Entry>,
}

/// Encodes an `OFS_DELTA` base distance the way [`super::Pack`] decodes it: a
/// big-endian base-128 varint with the "-1 per continuation" bias.
fn encode_ofs(mut ofs: u64) -> Vec<u8> {
    let mut buf = alloc::vec![(ofs & 0x7f) as u8];
    ofs >>= 7;
    while ofs != 0 {
        ofs -= 1;
        buf.push(0x80 | (ofs & 0x7f) as u8);
        ofs >>= 7;
    }
    buf.reverse();
    buf
}

impl PackWriter {
    /// Creates an empty writer naming objects with `algo`.
    pub fn new(algo: HashAlgo) -> Self {
        PackWriter {
            algo,
            entries: Vec::new(),
            ids: BTreeSet::new(),
            external_bases: Vec::new(),
        }
    }

    /// Registers an object the receiver already has as a candidate `REF_DELTA`
    /// base. It is **not** written to the pack; if a written object deltifies
    /// well against it, that object is emitted as a `REF_DELTA` referencing this
    /// base by id — producing a *thin* pack (smaller to send, resolved by the
    /// receiver against its own copy of the base). Only useful for push/fetch
    /// response packs the peer will unpack against its existing objects.
    pub fn add_external_base(&mut self, ty: ObjectType, payload: &[u8]) -> ObjectId {
        let id = hash_object(self.algo, ty, payload);
        // Only the first window of eligible bases of each type can ever
        // be selected. Don't retain the entire history of the remote.
        if payload.len() <= MAX_DELTA_SIZE
            && self.external_bases.iter().filter(|e| e.ty == ty).count() < EXTERNAL_BASE_WINDOW
            && !self.external_bases.iter().any(|e| e.id == id)
        {
            self.external_bases.push(Entry {
                id,
                ty,
                payload: payload.to_vec(),
            });
        }
        id
    }

    /// Adds an object, returning its id. Adding the same object twice is a
    /// no-op (the pack contains one copy).
    pub fn add(&mut self, ty: ObjectType, payload: &[u8]) -> ObjectId {
        let id = hash_object(self.algo, ty, payload);
        if self.ids.insert(id) {
            self.entries.push(Entry {
                id,
                ty,
                payload: payload.to_vec(),
            });
        }
        id
    }

    /// As [`Self::add`], taking ownership of an inflated object without copying it.
    pub fn add_owned(&mut self, ty: ObjectType, payload: Vec<u8>) -> ObjectId {
        let id = hash_object(self.algo, ty, &payload);
        if self.ids.insert(id) {
            self.entries.push(Entry { id, ty, payload });
        }
        id
    }

    /// The number of distinct objects queued.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no objects are queued.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Serializes the pack and index, returning `(pack_bytes, idx_bytes)`.
    ///
    /// The two share a trailer hash (the pack checksum), so they form a valid
    /// matched pair: write them as `pack-<hash>.pack` / `pack-<hash>.idx`.
    pub fn finish(&self) -> Result<PackOutput> {
        let mut pack = Vec::new();
        let entries = self
            .entries
            .iter()
            .map(|entry| Ok(Input::Buffered(Cow::Borrowed(entry))));
        let (hash, idx) = self.encode(entries, true, |bytes| {
            pack.extend_from_slice(bytes);
            Ok(())
        })?;
        Ok(PackOutput { pack, idx, hash })
    }

    fn encode<'a>(
        &self,
        entries: impl ExactSizeIterator<Item = Result<Input<'a>>>,
        indexed: bool,
        emit: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<(ObjectId, Vec<u8>)> {
        match self.algo {
            HashAlgo::Sha1 => self.encode_with::<Sha1>(entries, indexed, emit),
            HashAlgo::Sha256 => self.encode_with::<Sha256>(entries, indexed, emit),
        }
    }

    fn encode_with<'a, D: Digest>(
        &self,
        entries: impl ExactSizeIterator<Item = Result<Input<'a>>>,
        indexed: bool,
        mut emit: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<(ObjectId, Vec<u8>)> {
        let count = u32::try_from(entries.len())
            .map_err(|_| crate::Error::Pack("pack: too many objects".into()))?;
        let mut hash = D::new();
        let mut header = b"PACK\0\0\0\x02\0\0\0\0".to_vec();
        header[8..].copy_from_slice(&count.to_be_bytes());
        hash.update(&header);
        emit(&header)?;
        let id_len = self.algo.raw_len();
        let mut meta = Vec::with_capacity(if indexed { entries.len() } else { 0 });
        // Retain only recent non-delta bases, separately by type. The
        // queued API borrows these, while the streaming API owns them.
        let mut windows: [Vec<BaseCand<'_>>; 4] = core::array::from_fn(|_| Vec::new());
        let mut offset = 12u64;
        for e in entries {
            header.clear();
            #[cfg(not(feature = "std"))]
            let Input::Buffered(e) = e?;
            #[cfg(feature = "std")]
            let e = match e? {
                Input::Buffered(entry) => entry,
                Input::Stream(stream) => {
                    // Only the index-free writer queues streams. Large
                    // objects never enter the delta window.
                    debug_assert!(!indexed && stream.size() > MAX_DELTA_SIZE);
                    write_entry_header(&mut header, pack_tag(stream.object_type()), stream.size());
                    let mut send = |bytes: &[u8]| {
                        emit(bytes)?;
                        hash.update(bytes);
                        offset += bytes.len() as u64;
                        Ok(())
                    };
                    send(&header)?;
                    compress_stream(stream, send)?;
                    continue;
                }
            };
            let id = e.id;
            let raw = compress::deflate(&e.payload)?;
            let bases = &mut windows[pack_tag(e.ty) as usize - 1];

            // Consider deltifying against a small window of same-type bases:
            // recent in-pack full objects (OFS_DELTA) and receiver-held external
            // objects (REF_DELTA, for a thin pack). Pick the smallest on-pack
            // encoding that beats the raw stream. `best` holds
            // (compressed delta, prefix bytes, uncompressed delta len, tag).
            let mut best: Option<(Vec<u8>, Vec<u8>, usize, u8)> = None;
            if (50..=MAX_DELTA_SIZE).contains(&e.payload.len()) {
                let better = |z: &[u8], pfx: &[u8], cur: &Option<(Vec<u8>, Vec<u8>, usize, u8)>| {
                    z.len() + pfx.len() < raw.len()
                        && cur
                            .as_ref()
                            .is_none_or(|b| z.len() + pfx.len() < b.0.len() + b.1.len())
                };
                // In-pack OFS_DELTA candidates.
                for cand in bases.iter().rev() {
                    let base = &cand.entry.payload;
                    let delta = super::delta::create_delta(base, &e.payload);
                    let zdelta = compress::deflate(&delta)?;
                    let ofs = encode_ofs(offset - cand.offset);
                    if better(&zdelta, &ofs, &best) {
                        best = Some((zdelta, ofs, delta.len(), OFS_DELTA_TAG));
                    }
                }
                // External (thin-pack) REF_DELTA candidates.
                for base in self
                    .external_bases
                    .iter()
                    .filter(|b| b.ty == e.ty && b.payload.len() <= MAX_DELTA_SIZE)
                    .take(EXTERNAL_BASE_WINDOW)
                {
                    let delta = super::delta::create_delta(&base.payload, &e.payload);
                    let zdelta = compress::deflate(&delta)?;
                    let id_bytes = base.id.as_bytes()[..id_len].to_vec();
                    if better(&zdelta, &id_bytes, &best) {
                        best = Some((zdelta, id_bytes, delta.len(), REF_DELTA_TAG));
                    }
                }
            }

            let body = match best {
                Some((zdelta, prefix, delta_len, tag)) => {
                    write_entry_header(&mut header, tag, delta_len);
                    header.extend_from_slice(&prefix);
                    zdelta
                }
                None => {
                    write_entry_header(&mut header, pack_tag(e.ty), e.payload.len());
                    if (50..=MAX_DELTA_SIZE).contains(&e.payload.len()) {
                        if bases.len() == DELTA_WINDOW {
                            bases.remove(0);
                        }
                        bases.push(BaseCand { offset, entry: e });
                    }
                    raw
                }
            };
            if indexed {
                let mut crc = compcol::checksum::Crc32::new();
                crc.update(&header);
                crc.update(&body);
                meta.push((id, offset, crc.finalize()));
            }
            for chunk in [&header, &body] {
                hash.update(chunk);
                emit(chunk)?;
                offset += chunk.len() as u64;
            }
        }
        let digest = hash.finalize();
        let hash = ObjectId::from_bytes(self.algo, digest.as_ref())?;
        emit(hash.as_bytes())?;
        let idx = if indexed {
            build_index(self.algo, &mut meta, hash.as_bytes())
        } else {
            Vec::new()
        };
        Ok((hash, idx))
    }
}

/// Emit a pack one entry at a time, without retaining every expanded object
/// or constructing an index. `external` lists candidate bases already present
/// at the receiver. Pass an empty iterator for a self-contained pack.
/// Discard any partial bytes if this returns an error.
pub fn stream_pack<'a>(
    odb: &impl crate::odb::ObjectDatabase,
    ids: &BTreeSet<ObjectId>,
    external: impl IntoIterator<Item = &'a ObjectId>,
    emit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<ObjectId> {
    let mut writer = PackWriter::new(odb.algo());
    if !ids.is_empty() {
        for id in external {
            if ids.contains(id) {
                continue;
            }
            #[cfg(feature = "std")]
            if let Ok(stream) = odb.open_stream(id) {
                let ty = stream.object_type();
                if writer
                    .external_bases
                    .iter()
                    .filter(|base| base.ty == ty)
                    .count()
                    < EXTERNAL_BASE_WINDOW
                    && let Ok(Some(payload)) = stream.read_if_small(MAX_DELTA_SIZE)
                {
                    writer.add_external_base(ty, &payload);
                }
            }
            #[cfg(not(feature = "std"))]
            if let Ok((ty, payload)) = odb.read(id) {
                writer.add_external_base(ty, &payload);
            }
        }
    }
    let entries = ids.iter().map(|&id| {
        #[cfg(feature = "std")]
        let (ty, payload) = {
            let stream = odb.open_stream(&id)?;
            if stream.id() != id {
                return Err(crate::Error::InvalidOid(alloc::format!(
                    "pack: replaced object {id}"
                )));
            }
            if stream.size() > MAX_DELTA_SIZE {
                return Ok(Input::Stream(stream));
            }
            let ty = stream.object_type();
            let mut bytes = Vec::with_capacity(stream.size());
            stream.copy_to(&mut bytes)?;
            (ty, bytes)
        };
        #[cfg(not(feature = "std"))]
        let (ty, payload) = {
            let (ty, payload) = odb.read(&id)?;
            crate::hash::verify(&id, ty, &payload)?;
            (ty, payload)
        };
        Ok(Input::Buffered(Cow::Owned(Entry { id, ty, payload })))
    });
    writer.encode(entries, false, emit).map(|(hash, _)| hash)
}

// Bridge the streaming zlib writer to the fallible pack consumer. Keep
// the original error, and prevent finish-on-drop from retrying a failed
// callback or sending any more data after cancellation.
#[cfg(feature = "std")]
fn compress_stream(
    stream: crate::odb::ObjectStream,
    emit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    struct Sink<F> {
        emit: F,
        error: Option<crate::Error>,
    }
    impl<F: FnMut(&[u8]) -> Result<()>> std::io::Write for Sink<F> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.error.is_none() {
                match (self.emit)(bytes) {
                    Ok(()) => return Ok(bytes.len()),
                    Err(e) => self.error = Some(e),
                }
            }
            Err(std::io::Error::other("pack output stopped"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut sink = Sink { emit, error: None };
    let result = (|| {
        let mut encoder = compcol::io::EncoderWriter::new(&mut sink, compcol::zlib::Encoder::new());
        stream.copy_to(&mut encoder)?;
        encoder.finish()?;
        Ok(())
    })();
    sink.error.map_or(result, Err)
}

/// The result of [`PackWriter::finish`]: the two files and their shared name.
pub struct PackOutput {
    /// The `.pack` bytes.
    pub pack: Vec<u8>,
    /// The `.idx` bytes.
    pub idx: Vec<u8>,
    /// The pack trailer hash — use its hex as the `pack-<hash>` filename stem.
    pub hash: ObjectId,
}

/// Builds the v2 `.idx` from per-object `(id, offset, crc)` metadata.
pub(super) fn build_index(
    algo: HashAlgo,
    meta: &mut [(ObjectId, u64, u32)],
    pack_hash: &[u8],
) -> Vec<u8> {
    let id_len = algo.raw_len();
    meta.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut idx = Vec::new();
    idx.extend_from_slice(b"\xfftOc");
    idx.extend_from_slice(&2u32.to_be_bytes());

    // Fanout: cumulative count of objects whose first id byte is <= n.
    let mut fanout = [0u32; 256];
    for (id, _, _) in meta.iter() {
        let first = id.as_bytes()[0] as usize;
        fanout[first] += 1;
    }
    let mut acc = 0u32;
    for slot in fanout.iter_mut() {
        acc += *slot;
        *slot = acc;
    }
    for count in fanout {
        idx.extend_from_slice(&count.to_be_bytes());
    }

    // Sorted object ids.
    for (id, _, _) in meta.iter() {
        idx.extend_from_slice(&id.as_bytes()[..id_len]);
    }
    // CRC-32 of each object's pack bytes.
    for (_, _, crc) in meta.iter() {
        idx.extend_from_slice(&crc.to_be_bytes());
    }
    // Offsets: 31-bit inline, or a high-bit-flagged index into the 64-bit table.
    let mut large: Vec<u64> = Vec::new();
    for (_, offset, _) in meta.iter() {
        if *offset < 0x8000_0000 {
            idx.extend_from_slice(&(*offset as u32).to_be_bytes());
        } else {
            let large_idx = large.len() as u32;
            idx.extend_from_slice(&(0x8000_0000 | large_idx).to_be_bytes());
            large.push(*offset);
        }
    }
    for off in large {
        idx.extend_from_slice(&off.to_be_bytes());
    }

    // Trailer: the pack hash, then the idx's own hash over everything above.
    idx.extend_from_slice(pack_hash);
    let idx_hash = hash_bytes(algo, &idx);
    idx.extend_from_slice(&idx_hash);
    idx
}

/// Writes a packfile entry header: the type tag and the uncompressed size as
/// git's little-endian base-128 (low 4 bits in the first byte).
pub(super) fn write_entry_header(out: &mut Vec<u8>, tag: u8, size: usize) {
    let mut byte = (tag << 4) | (size & 0x0f) as u8;
    let mut rest = size >> 4;
    if rest != 0 {
        byte |= 0x80;
    }
    out.push(byte);
    while rest != 0 {
        let mut b = (rest & 0x7f) as u8;
        rest >>= 7;
        if rest != 0 {
            b |= 0x80;
        }
        out.push(b);
    }
}

pub(super) fn pack_tag(ty: ObjectType) -> u8 {
    match ty {
        ObjectType::Commit => 1,
        ObjectType::Tree => 2,
        ObjectType::Blob => 3,
        ObjectType::Tag => 4,
    }
}

/// CRC-32 (IEEE 802.3 / zlib polynomial), the variant git stores in `.idx`.
pub(super) fn crc32(data: &[u8]) -> u32 {
    let mut crc = compcol::checksum::Crc32::new();
    crc.update(data);
    crc.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::{Pack, PackIndex};

    #[test]
    fn streaming_matches_queued_output_and_propagates_write_errors() {
        use crate::odb::{MemoryOdb, ObjectDatabase};
        for algo in [HashAlgo::Sha1, HashAlgo::Sha256] {
            let db = MemoryOdb::new(algo);
            let mut ids = BTreeSet::new();
            let mut data = (0..7000).map(|i| (i * 41) as u8).collect::<Vec<_>>();
            for i in 0..14 {
                data[30 * i] ^= 7;
                ids.insert(db.write(ObjectType::Blob, &data).unwrap());
            }
            let mut queued = PackWriter::new(algo);
            for id in &ids {
                let (ty, payload) = db.read(id).unwrap();
                queued.add_owned(ty, payload);
            }
            let expected = queued.finish().unwrap();
            let mut wire = Vec::new();
            let hash = stream_pack(&db, &ids, [], |chunk| {
                wire.extend_from_slice(chunk);
                Ok(())
            })
            .unwrap();
            assert_eq!(expected.hash, hash);
            assert_eq!(expected.pack, wire);
            let err = stream_pack(&db, &ids, [], |_| Err(crate::Error::Io("cancelled".into())));
            assert!(matches!(err, Err(crate::Error::Io(_))));
        }
    }

    #[test]
    fn write_then_read_back() {
        let mut w = PackWriter::new(HashAlgo::Sha1);
        let blob = w.add(ObjectType::Blob, b"hello\n");
        let tree = w.add(ObjectType::Tree, b""); // empty tree payload
        let out = w.finish().unwrap();

        // The pack reads back with the right object count and bytes.
        let pack = Pack::new(out.pack.clone(), HashAlgo::Sha1).unwrap();
        assert_eq!(pack.object_count(), 2);

        let index = PackIndex::parse(HashAlgo::Sha1, &out.idx).unwrap();
        assert_eq!(index.len(), 2);
        assert!(index.contains(&blob));
        assert!(index.contains(&tree));

        // Resolve the blob through the index → pack.
        let never = |_: &ObjectId| -> Result<(ObjectType, Vec<u8>)> {
            panic!("no external bases in this pack")
        };
        let off = index.offset_of(&blob).unwrap();
        let (ty, payload) = pack.read_at(off, &never).unwrap();
        assert_eq!(ty, ObjectType::Blob);
        assert_eq!(payload, b"hello\n");
    }

    #[test]
    fn deltifies_similar_objects_and_reads_back() {
        use crate::pack::explode_pack;

        // Two large, similar blobs: the second should be stored as a delta.
        let base: Vec<u8> = (0..8000u32)
            .map(|i| i.wrapping_mul(2654435761).rotate_left(7) as u8)
            .collect();
        let mut variant = base.clone();
        for b in variant.iter_mut().skip(4000).take(200) {
            *b = b.wrapping_add(1);
        }

        let mut w = PackWriter::new(HashAlgo::Sha1);
        let id_base = w.add(ObjectType::Blob, &base);
        let id_var = w.add(ObjectType::Blob, &variant);
        let out = w.finish().unwrap();

        // The whole pack is smaller than the two raw payloads concatenated —
        // evidence the variant was deltified rather than stored in full.
        assert!(
            out.pack.len() < base.len() + variant.len(),
            "expected delta compression to shrink the pack"
        );

        // Both objects resolve correctly through the index/pack...
        let index = PackIndex::parse(HashAlgo::Sha1, &out.idx).unwrap();
        let pack = Pack::new(out.pack.clone(), HashAlgo::Sha1).unwrap();
        let never = |_: &ObjectId| -> Result<(ObjectType, Vec<u8>)> { panic!("no external bases") };
        let (ty, payload) = pack
            .read_at(index.offset_of(&id_var).unwrap(), &never)
            .unwrap();
        assert_eq!(ty, ObjectType::Blob);
        assert_eq!(payload, variant);

        // ...and via the sequential exploder (the ingest path), with correct ids.
        let objs = explode_pack(&out.pack, HashAlgo::Sha1, &never).unwrap();
        assert_eq!(objs.len(), 2);
        assert!(objs.iter().any(|(id, ty, p)| *id == id_base
            && *ty == ObjectType::Blob
            && p.as_slice() == base.as_slice()));
        assert!(objs.iter().any(|(id, ty, p)| *id == id_var
            && *ty == ObjectType::Blob
            && p.as_slice() == variant.as_slice()));
    }

    #[test]
    fn thin_pack_ref_deltas_against_external_base() {
        use crate::pack::explode_pack;

        // A base the "receiver" has, and a similar object we want to send.
        let base: Vec<u8> = (0..6000u32)
            .map(|i| i.wrapping_mul(2246822519).rotate_left(3) as u8)
            .collect();
        let mut target = base.clone();
        for b in target.iter_mut().skip(3000).take(150) {
            *b = b.wrapping_add(7);
        }

        let mut w = PackWriter::new(HashAlgo::Sha1);
        let base_id = w.add_external_base(ObjectType::Blob, &base);
        let target_id = w.add(ObjectType::Blob, &target);
        let out = w.finish().unwrap();

        // The thin pack holds one object and is far smaller than the raw target.
        let pack = Pack::new(out.pack.clone(), HashAlgo::Sha1).unwrap();
        assert_eq!(pack.object_count(), 1);
        assert!(out.pack.len() < target.len());

        // It cannot be resolved without the external base...
        let index = PackIndex::parse(HashAlgo::Sha1, &out.idx).unwrap();
        let off = index.offset_of(&target_id).unwrap();
        let missing = |_: &ObjectId| -> Result<(ObjectType, Vec<u8>)> {
            Err(crate::error::Error::NotFound(
                crate::error::ObjectKindHint::Object("x".into()),
            ))
        };
        assert!(pack.read_at(off, &missing).is_err());

        // ...but resolves correctly when the receiver supplies the base.
        let base_clone = base.clone();
        let resolver = move |id: &ObjectId| -> Result<(ObjectType, Vec<u8>)> {
            if *id == base_id {
                Ok((ObjectType::Blob, base_clone.clone()))
            } else {
                Err(crate::error::Error::NotFound(
                    crate::error::ObjectKindHint::Object(id.to_hex()),
                ))
            }
        };
        let (ty, payload) = pack.read_at(off, &resolver).unwrap();
        assert_eq!(ty, ObjectType::Blob);
        assert_eq!(payload, target);

        // The sequential exploder resolves it against the same resolver too.
        let objs = explode_pack(&out.pack, HashAlgo::Sha1, &resolver).unwrap();
        assert_eq!(objs.len(), 1);
        assert_eq!(objs[0].0, target_id);
        assert_eq!(objs[0].2, target);
        // The completed pack contains the missing base after the REF_DELTA.
        let (fixed, ids, used) =
            crate::pack::index_pack_prefix(&out.pack, HashAlgo::Sha1, true, &resolver).unwrap();
        assert_eq!(ids, [target_id]);
        assert_eq!(used, out.pack.len());
        let objects = explode_pack(&fixed.pack, HashAlgo::Sha1, &missing).unwrap();
        assert_eq!(objects[0].2, target);
        assert_eq!(objects[1].2, base);
        assert!(
            crate::pack::verify_pack(&fixed.pack, &fixed.idx, HashAlgo::Sha1, &missing)
                .unwrap()
                .is_ok()
        );
        assert!(
            crate::pack::index_pack_prefix(&out.pack, HashAlgo::Sha1, false, &resolver).is_err()
        );
    }

    #[test]
    fn crc32_known_vector() {
        // CRC-32 of "123456789" is 0xCBF43926.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
