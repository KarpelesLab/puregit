//! The combined loose + packed object database.
//!
//! A real on-disk repository stores objects two ways: as individual zlib loose
//! files (`objects/ab/cdef…`) and inside packfiles (`objects/pack/*.pack` with
//! their `*.idx`). [`CombinedOdb`] presents both as a single
//! [`ObjectDatabase`]: a read consults the loose store first, then every pack
//! index; a write always lands as a new loose object.
//!
//! Pack delta resolution (`REF_DELTA`) may reference a base that lives in
//! another pack or in the loose store — including, for a *thin* pack received
//! over the wire, an object the receiver already had. [`CombinedOdb`] supplies
//! itself as the resolver, so a delta chain is followed across every backend.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ObjectKindHint, Result};
use crate::oid::{HashAlgo, ObjectId};
use crate::pack::{Pack, PackIndex};
use crate::vfs::Vfs;

use super::{LooseOdb, ObjectDatabase};

#[cfg(feature = "std")]
use std::sync::{Arc, RwLock};

#[cfg(feature = "std")]
type PackList = RwLock<Vec<Arc<LoadedPack>>>;
#[cfg(not(feature = "std"))]
type PackList = Vec<LoadedPack>;

#[cfg(any(feature = "server", all(feature = "client", feature = "std")))]
#[derive(Default, Clone)]
pub(crate) struct Incoming {
    loose:
        alloc::rc::Rc<alloc::collections::BTreeMap<ObjectId, (crate::object::ObjectType, Vec<u8>)>>,
    packed: Option<Arc<LoadedPack>>,
}

#[cfg(any(feature = "server", all(feature = "client", feature = "std")))]
impl Incoming {
    pub(crate) fn from_file(pack: crate::pack::FilePack, index: PackIndex) -> Self {
        Self {
            packed: Some(Arc::new(LoadedPack {
                pack: Storage::Disk(pack),
                index,
            })),
            ..Self::default()
        }
    }

    pub(crate) fn attach<V: Vfs + Clone>(&self, odb: &CombinedOdb<V>) {
        odb.attach_loaded(self.packed.as_ref().expect("packed quarantine").clone());
    }

    pub(crate) fn unpack(
        data: &[u8],
        algo: HashAlgo,
        limit: usize,
        external: &crate::pack::ExternalResolver<'_>,
    ) -> Result<(Self, Vec<ObjectId>, Option<Vec<u8>>)> {
        let count = data
            .get(8..12)
            .ok_or_else(|| Error::Pack("pack: truncated header".into()))?;
        let mut store = Self::default();
        if (u32::from_be_bytes(count.try_into().unwrap()) as usize) < limit {
            let (objects, n) = crate::pack::explode_pack_prefix(data, algo, external)?;
            if n != data.len() {
                return Err(Error::Pack("unexpected bytes after pack".into()));
            }
            let ids = objects.iter().map(|o| o.0).collect();
            store.loose = alloc::rc::Rc::new(
                objects
                    .into_iter()
                    .map(|(id, ty, bytes)| (id, (ty, bytes)))
                    .collect(),
            );
            return Ok((store, ids, None));
        }
        let (out, ids, n) = crate::pack::index_pack_prefix(data, algo, true, external)?;
        if n != data.len() {
            return Err(Error::Pack("unexpected bytes after pack".into()));
        }
        store.packed = Some(Arc::new(LoadedPack {
            index: PackIndex::parse(algo, &out.idx)?,
            pack: Storage::Memory(Pack::new(out.pack, algo)?),
        }));
        Ok((store, ids, Some(out.idx)))
    }

    pub(crate) fn contains_key(&self, id: &ObjectId) -> bool {
        self.packed
            .as_ref()
            .map_or_else(|| self.loose.contains_key(id), |p| p.index.contains(id))
    }

    pub(crate) fn get(
        &self,
        id: &ObjectId,
    ) -> Option<Result<(crate::object::ObjectType, Vec<u8>)>> {
        let Some(p) = &self.packed else {
            return self.loose.get(id).cloned().map(Ok);
        };
        let offset = p.index.offset_of(id)?;
        Some(p.read(offset, &|_| {
            Err(Error::Pack("missing base in completed pack".into()))
        }))
    }

    pub(crate) fn install<V: Vfs + Clone>(&self, odb: &CombinedOdb<V>, idx: &[u8]) -> Result<()> {
        odb.install_loaded(
            self.packed.as_ref().expect("packed quarantine").clone(),
            idx,
        )
    }
}

// A synchronous update hook may look up proposed objects through its repository
// handle. Scope this view to the invoking thread and store, even during unwinding.
#[cfg(any(feature = "server", all(feature = "client", feature = "std")))]
std::thread_local! {
    static PENDING: core::cell::RefCell<Vec<(usize,Incoming)>> = const {core::cell::RefCell::new(Vec::new())};
}

/// One loaded pack: its index (for id→offset lookup) and the pack bytes.
struct LoadedPack {
    index: PackIndex,
    pack: Storage,
}

enum Storage {
    Memory(Pack),
    #[cfg(feature = "std")]
    Disk(crate::pack::FilePack),
}

// A stream keeps its pack alive through a repack. Lock the shared file
// cursor for just one read, never while calling the consumer's writer.
#[cfg(feature = "std")]
struct PackBody {
    loaded: Arc<LoadedPack>,
    pos: usize,
}

#[cfg(feature = "std")]
impl std::io::Read for PackBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = match &self.loaded.pack {
            Storage::Disk(pack) => pack
                .read_chunk(self.pos, buf)
                .map_err(std::io::Error::other)?,
            Storage::Memory(pack) => pack
                .as_bytes()
                .get(self.pos..)
                .unwrap_or_default()
                .read(buf)?,
        };
        self.pos = self
            .pos
            .checked_add(n)
            .ok_or_else(|| std::io::Error::other("pack offset overflow"))?;
        Ok(n)
    }
}

impl LoadedPack {
    fn read(
        &self,
        offset: usize,
        external: &crate::pack::ExternalResolver<'_>,
    ) -> Result<(crate::object::ObjectType, Vec<u8>)> {
        match &self.pack {
            Storage::Memory(pack) => {
                pack.read_at_with(offset, &|id| self.index.offset_of(id), external)
            }
            #[cfg(feature = "std")]
            Storage::Disk(pack) => pack.read(offset, &self.index, external),
        }
    }

    #[cfg(feature = "std")]
    fn checksum(&self) -> Option<ObjectId> {
        match &self.pack {
            Storage::Memory(pack) => pack.checksum(),
            Storage::Disk(pack) => Some(pack.hash),
        }
    }
}

impl Storage {
    fn open(vfs: &impl Vfs, path: &str, algo: HashAlgo) -> Result<Self> {
        #[cfg(feature = "std")]
        if let Some(mut file) = vfs.open_pack_file(path)? {
            use std::io::Read;
            // Avoid keeping one open descriptor for every small push.
            let size = file.metadata()?.len();
            if size >= 512 * 1024 {
                return Ok(Self::Disk(crate::pack::FilePack::open(file, algo)?));
            }
            let mut data = Vec::with_capacity(size as usize);
            file.read_to_end(&mut data)?;
            return Ok(Self::Memory(Pack::new(data, algo)?));
        }
        Ok(Self::Memory(Pack::new(vfs.read(path)?, algo)?))
    }
}

/// A repository object store backed by loose objects plus every packfile.
///
/// Generic over the [`Vfs`] backend, which must be rooted at the `objects/`
/// directory (so loose objects are at `ab/cdef…` and packs at `pack/…`).
pub struct CombinedOdb<V: Vfs + Clone> {
    loose: LooseOdb<V>,
    packs: PackList,
    #[cfg(feature = "std")]
    midx: Option<crate::repository::midx::Lookup>,
    /// Flattened in depth-first order. Writes and maintenance stay local.
    alternates: Vec<CombinedOdb<V>>,
    algo: HashAlgo,
    /// Bound on recursion through delta chains, to stop a maliciously crafted
    /// cyclic `REF_DELTA` from recursing without limit.
    max_delta_depth: usize,
}

impl<V: Vfs + Clone> CombinedOdb<V> {
    /// Opens the combined store over `vfs` (rooted at `objects/`), loading every
    /// pack under `pack/` and every alternate object store listed in
    /// `info/alternates`.
    pub fn open(vfs: V, algo: HashAlgo) -> Result<Self> {
        Self::open_with_alternates(vfs, algo, &[])
    }

    /// Extra (environment) paths have priority over info/alternates.
    pub(crate) fn open_with_alternates(vfs: V, algo: HashAlgo, extra: &[String]) -> Result<Self> {
        let mut db = Self::open_inner(vfs, algo)?;
        let mut seen = BTreeSet::new();
        let root = db.loose.vfs();
        if !extra.is_empty() || root.exists("info/alternates") {
            seen.extend(root.root_identity());
            Self::load_alternates(root, algo, extra, 0, &mut seen, &mut db.alternates);
        }
        Ok(db)
    }

    fn open_inner(vfs: V, algo: HashAlgo) -> Result<Self> {
        let mut packs = Vec::new();
        #[cfg(feature = "std")]
        let mut names = Vec::new();
        if vfs.exists("pack") {
            for entry in vfs.read_dir("pack")? {
                if !entry.name.ends_with(".idx") {
                    continue;
                }
                let stem = &entry.name[..entry.name.len() - 4];
                let idx_path = format!("pack/{}", entry.name);
                let pack_path = format!("pack/{stem}.pack");
                if !vfs.exists(&pack_path) {
                    continue; // .idx without its .pack — skip rather than fail
                }
                let index = PackIndex::parse(algo, &vfs.read(&idx_path)?)?;
                let pack = Storage::open(&vfs, &pack_path, algo)?;
                #[cfg(feature = "std")]
                names.push(entry.name);
                packs.push(LoadedPack { index, pack });
            }
        }

        Ok(CombinedOdb {
            #[cfg(feature = "std")]
            midx: crate::repository::midx::Lookup::open(&vfs, algo, names),
            loose: LooseOdb::new(vfs, algo),
            #[cfg(feature = "std")]
            packs: RwLock::new(packs.into_iter().map(Arc::new).collect()),
            #[cfg(not(feature = "std"))]
            packs,
            alternates: Vec::new(),
            algo,
            max_delta_depth: 50,
        })
    }

    fn load_alternates(
        root: &V,
        algo: HashAlgo,
        extra: &[String],
        depth: usize,
        seen: &mut BTreeSet<Vec<u8>>,
        out: &mut Vec<Self>,
    ) {
        // Git reads the file at depths 0 through 5 inclusive.
        if depth > 5 {
            return;
        }
        let file = root.read("info/alternates").unwrap_or_default();
        let paths = alternate_paths(&file, b'\n');
        for path in extra.iter().chain(&paths) {
            let Ok(sub) = root.open_relative(path) else {
                continue;
            };
            if let Some(key) = sub.root_identity()
                && !seen.insert(key)
            {
                continue;
            }
            if let Ok(store) = Self::open_inner(sub.clone(), algo) {
                out.push(store);
                Self::load_alternates(&sub, algo, &[], depth + 1, seen, out);
            }
        }
    }

    #[cfg(feature = "std")]
    fn packs(&self) -> std::sync::RwLockReadGuard<'_, Vec<Arc<LoadedPack>>> {
        self.packs.read().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(not(feature = "std"))]
    fn packs(&self) -> &[LoadedPack] {
        &self.packs
    }

    #[cfg(feature = "std")]
    pub(crate) fn attach_file(&self, pack: crate::pack::FilePack, index: PackIndex) {
        self.attach_loaded(Arc::new(LoadedPack {
            index,
            pack: Storage::Disk(pack),
        }));
    }

    #[cfg(feature = "std")]
    fn attach_loaded(&self, loaded: Arc<LoadedPack>) {
        let mut packs = self.packs.write().unwrap_or_else(|e| e.into_inner());
        let hash = loaded.checksum();
        if !packs.iter().any(|p| p.checksum() == hash) {
            packs.push(loaded);
        }
    }

    /// Publish a freshly indexed pack and make it visible to this handle
    /// without reading all the other packs from disk again.
    #[cfg(feature = "std")]
    pub(crate) fn install_pack(&self, output: crate::pack::PackOutput) -> Result<()> {
        let index = PackIndex::parse(self.algo, &output.idx)?;
        let pack = Storage::Memory(Pack::new(output.pack, self.algo)?);
        self.install_loaded(Arc::new(LoadedPack { index, pack }), &output.idx)
    }

    #[cfg(feature = "std")]
    fn install_loaded(&self, loaded: Arc<LoadedPack>, idx: &[u8]) -> Result<()> {
        let fs = self.loose.vfs();
        let Storage::Memory(pack) = &loaded.pack else {
            return Err(Error::Pack(
                "expected an in-memory pack for installation".into(),
            ));
        };
        let hash = pack
            .checksum()
            .ok_or_else(|| Error::Pack("missing pack checksum".into()))?;
        let stem = format!("pack/pack-{hash}");
        fs.write(&format!("{stem}.pack"), pack.as_bytes())?;
        fs.write(&format!("{stem}.idx"), idx)?;
        self.attach_loaded(loaded);
        Ok(())
    }

    #[cfg(any(feature = "server", all(feature = "client", feature = "std")))]
    pub(crate) fn during_hook<R>(&self, incoming: Incoming, f: impl FnOnce() -> R) -> R {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                PENDING.with_borrow_mut(|v| {
                    v.pop();
                });
            }
        }
        PENDING.with_borrow_mut(|v| v.push((core::ptr::from_ref(self) as usize, incoming)));
        let _guard = Guard;
        f()
    }

    #[cfg(any(feature = "server", all(feature = "client", feature = "std")))]
    fn pending(&self) -> Option<Incoming> {
        let key = core::ptr::from_ref(self) as usize;
        PENDING.with_borrow(|v| {
            v.iter()
                .rev()
                .find(|(k, _)| *k == key)
                .map(|(_, m)| m.clone())
        })
    }

    /// Ids stored in this object's own packs. No alternates are included.
    pub fn packed_object_ids(&self) -> BTreeSet<ObjectId> {
        let mut ids = BTreeSet::new();
        for p in self.packs().iter() {
            ids.extend((0..p.index.len()).filter_map(|i| p.index.id_at(i)));
        }
        ids
    }

    /// Only marked local packs can supply evidence that an absent object
    /// has been promised. A remote setting alone is insufficient.
    #[cfg(feature = "std")]
    pub(crate) fn promisor_object_ids(&self) -> BTreeSet<ObjectId> {
        let mut ids = BTreeSet::new();
        for p in self.packs().iter() {
            if let Some(hash) = p.checksum()
                && self
                    .loose
                    .vfs()
                    .exists(&format!("pack/pack-{hash}.promisor"))
            {
                ids.extend((0..p.index.len()).filter_map(|i| p.index.id_at(i)));
            }
        }
        ids
    }

    /// Find at most two distinct matches for an abbreviated id. Two suffice
    /// to distinguish an ambiguous name. Inspect only the relevant loose
    /// directory and the start of the matching range in each pack.
    pub fn prefix_matches(&self, prefix: &str) -> Result<Vec<ObjectId>> {
        if prefix.len() < 2
            || prefix.len() > self.algo.hex_len()
            || !prefix.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(Error::InvalidOid(prefix.into()));
        }
        let prefix = prefix.to_ascii_lowercase();
        let mut lower = prefix.clone();
        while lower.len() < self.algo.hex_len() {
            lower.push('0')
        }
        let lower = ObjectId::from_hex(self.algo, &lower)?;
        let mut ids = Vec::new();
        for db in core::iter::once(self).chain(&self.alternates) {
            for pack in db.packs().iter() {
                let idx = &pack.index;
                let mut row = idx.lower_bound(&lower);
                while let Some(id) = idx.id_at(row) {
                    if !id.to_hex().starts_with(&prefix) {
                        break;
                    }
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                    if ids.len() == 2 {
                        return Ok(ids);
                    }
                    row += 1;
                }
            }
            let fs = db.loose.vfs();
            let dir = &prefix[..2];
            if !fs.exists(dir) {
                continue;
            }
            for file in fs.read_dir(dir)? {
                if file.name.len() + 2 == self.algo.hex_len()
                    && file.name.starts_with(&prefix[2..])
                    && let Ok(id) = ObjectId::from_hex(self.algo, &format!("{dir}{}", file.name))
                    && !ids.contains(&id)
                {
                    ids.push(id);
                    if ids.len() == 2 {
                        return Ok(ids);
                    }
                }
            }
        }
        Ok(ids)
    }

    /// All ids visible to revision lookup, including borrowed objects.
    /// Uses the already loaded indexes and deduplicates redundant copies.
    pub fn object_ids(&self) -> Result<Vec<ObjectId>> {
        let mut ids = BTreeSet::new();
        for db in core::iter::once(self).chain(&self.alternates) {
            for pack in db.packs().iter() {
                ids.extend((0..pack.index.len()).filter_map(|i| pack.index.id_at(i)));
            }
            let fs = db.loose.vfs();
            if !fs.exists("") {
                continue;
            }
            for dir in fs.read_dir("")? {
                if dir.name.len() != 2
                    || !dir.name.bytes().all(|b| b.is_ascii_hexdigit())
                    || dir.file_type != crate::vfs::FileType::Dir
                {
                    continue;
                }
                for file in fs.read_dir(&dir.name)? {
                    if file.name.len() + 2 == self.algo.hex_len()
                        && let Ok(id) =
                            ObjectId::from_hex(self.algo, &format!("{}{}", dir.name, file.name))
                    {
                        ids.insert(id);
                    }
                }
            }
        }
        Ok(ids.into_iter().collect())
    }

    /// The number of packs loaded.
    pub fn pack_count(&self) -> usize {
        self.packs().len()
    }

    /// Total entries across local pack indexes, counting duplicate objects
    /// once per pack. Does not allocate a set of object IDs.
    pub fn packed_object_count(&self) -> usize {
        self.packs().iter().map(|p| p.index.len()).sum()
    }

    /// Whether the object is in a local pack, excluding alternate stores.
    pub fn contains_packed(&self, id: &ObjectId) -> bool {
        self.packed_location(id).is_some()
    }

    /// Other object stores in lookup order, excluding the local one.
    pub fn alternate_stores(&self) -> impl Iterator<Item = &V> {
        self.alternates.iter().map(|db| db.loose.vfs())
    }

    /// Try the pack named by the MIDX, checking its own index for the
    /// authoritative offset. A stale hint or a newer pack falls back to
    /// searching the other indexes, including any attached since open.
    fn packed_location(&self, id: &ObjectId) -> Option<(usize, usize)> {
        let packs = self.packs();
        #[cfg(feature = "std")]
        if let Some(slot) = self.midx.as_ref().and_then(|m| m.slot(id))
            && let Some(offset) = packs.get(slot).and_then(|p| p.index.offset_of(id))
        {
            return Some((slot, offset));
        }
        packs
            .iter()
            .enumerate()
            .find_map(|(i, p)| Some((i, p.index.offset_of(id)?)))
    }

    /// Reads an object, tracking delta-resolution depth so cyclic or
    /// pathologically deep `REF_DELTA` chains are rejected.
    fn read_depth(
        &self,
        id: &ObjectId,
        depth: usize,
    ) -> Result<(crate::object::ObjectType, Vec<u8>)> {
        if depth > self.max_delta_depth {
            return Err(Error::Pack("delta chain too deep (possible cycle)".into()));
        }
        if self.loose.contains(id) {
            return self.loose.read(id);
        }
        // Release the read lock before following an external base. It can
        // lead back here while a simultaneous push waits for the write lock.
        if let Some((slot, offset)) = self.packed_location(id) {
            // The list is append-only for the life of this store.
            #[cfg(feature = "std")]
            let lp = Arc::clone(&self.packs()[slot]);
            #[cfg(not(feature = "std"))]
            let lp = &self.packs()[slot];
            let resolver = |base: &ObjectId| self.read_depth(base, depth + 1);
            return lp.read(offset, &resolver);
        }
        // Not in this store: try each alternate object store.
        for alt in &self.alternates {
            if let Ok(obj) = alt.read_depth(id, depth) {
                return Ok(obj);
            }
        }
        Err(Error::NotFound(ObjectKindHint::Object(id.to_hex())))
    }
}

/// Split an alternates file or environment list. A C-quoted pathname may
/// contain the separator itself, and unquoted spaces belong to the name.
pub(crate) fn alternate_paths(mut input: &[u8], separator: u8) -> Vec<String> {
    let mut paths = Vec::new();
    while !input.is_empty() {
        if let Some((quoted, rest)) = crate::lfs::attributes::unquote_c(input)
            && (rest.is_empty() || rest.first() == Some(&separator))
        {
            if !quoted.is_empty()
                && let Ok(path) = String::from_utf8(quoted)
            {
                paths.push(path);
            }
            input = rest.get(1..).unwrap_or_default();
            continue;
        }
        let end = input
            .iter()
            .position(|b| *b == separator)
            .unwrap_or(input.len());
        let path = &input[..end];
        input = input.get(end + 1..).unwrap_or_default();
        if !path.is_empty()
            && !path.starts_with(b"#")
            && let Ok(path) = core::str::from_utf8(path)
        {
            paths.push(path.into());
        }
    }
    paths
}

impl<V: Vfs + Clone> ObjectDatabase for CombinedOdb<V> {
    fn algo(&self) -> HashAlgo {
        self.algo
    }

    fn contains(&self, id: &ObjectId) -> bool {
        #[cfg(any(feature = "server", all(feature = "client", feature = "std")))]
        if self.pending().is_some_and(|m| m.contains_key(id)) {
            return true;
        }
        self.loose.contains(id)
            || self.packed_location(id).is_some()
            || self.alternates.iter().any(|alt| alt.contains(id))
    }

    #[cfg(feature = "std")]
    fn open_stream(&self, id: &ObjectId) -> Result<super::ObjectStream> {
        #[cfg(any(feature = "server", feature = "client"))]
        if let Some(pending) = self.pending()
            && let Some(result) = pending.get(id)
        {
            return Ok(super::ObjectStream::buffered(*id, result?));
        }
        if self.loose.contains(id) {
            return self.loose.open_stream(id);
        }
        if let Some((slot, offset)) = self.packed_location(id) {
            let loaded = Arc::clone(&self.packs()[slot]);
            let header = match &loaded.pack {
                Storage::Disk(pack) => pack.full_header(offset)?,
                Storage::Memory(pack) => pack.full_header(offset)?,
            };
            if let Some((ty, size, pos)) = header {
                let reader = super::stream::decoder(PackBody { loaded, pos });
                return Ok(super::ObjectStream::new(*id, ty, size, reader));
            }
            let data = loaded.read(offset, &|base| self.read_depth(base, 1))?;
            return Ok(super::ObjectStream::buffered(*id, data));
        }
        for alternate in &self.alternates {
            match alternate.open_stream(id) {
                Err(Error::NotFound(_)) => continue,
                result => return result,
            }
        }
        Err(Error::NotFound(ObjectKindHint::Object(id.to_hex())))
    }

    fn read(&self, id: &ObjectId) -> Result<(crate::object::ObjectType, Vec<u8>)> {
        #[cfg(any(feature = "server", all(feature = "client", feature = "std")))]
        if let Some(objects) = self.pending()
            && let Some(object) = objects.get(id)
        {
            return object;
        }
        self.read_depth(id, 0)
    }

    fn write(&self, ty: crate::object::ObjectType, payload: &[u8]) -> Result<ObjectId> {
        // New objects always land loose; packing is an explicit maintenance op.
        self.loose.write(ty, payload)
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::object::ObjectType;
    use crate::vfs::StdFs;

    #[test]
    fn reads_loose_through_combined() {
        let dir = std::env::temp_dir().join(format!("puregit-combined-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Stage a loose object via the loose backend.
        let loose = LooseOdb::new(StdFs::new(&dir), HashAlgo::Sha1);
        let id = loose.write(ObjectType::Blob, b"hello\n").unwrap();

        // The combined store (no packs) finds it.
        let odb = CombinedOdb::open(StdFs::new(&dir), HashAlgo::Sha1).unwrap();
        assert_eq!(odb.pack_count(), 0);
        assert!(odb.contains(&id));
        let (ty, payload) = odb.read(&id).unwrap();
        assert_eq!(ty, ObjectType::Blob);
        assert_eq!(payload, b"hello\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_through_an_alternate_object_store() {
        let base = std::env::temp_dir().join(format!("puregit-alt-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&base);
        let main_obj = base.join("main");
        let alt_obj = base.join("alt");
        std::fs::create_dir_all(&main_obj).unwrap();
        std::fs::create_dir_all(&alt_obj).unwrap();

        // An object living only in the alternate store.
        let alt = LooseOdb::new(StdFs::new(&alt_obj), HashAlgo::Sha1);
        let id = alt.write(ObjectType::Blob, b"in the alternate\n").unwrap();

        // The main store does not have it...
        let plain = CombinedOdb::open(StdFs::new(&main_obj), HashAlgo::Sha1).unwrap();
        assert!(!plain.contains(&id));

        // ...until info/alternates points at the alternate objects dir.
        std::fs::create_dir_all(main_obj.join("info")).unwrap();
        std::fs::write(
            main_obj.join("info/alternates"),
            format!("{}\n", alt_obj.display()),
        )
        .unwrap();
        let odb = CombinedOdb::open(StdFs::new(&main_obj), HashAlgo::Sha1).unwrap();
        assert!(odb.contains(&id));
        assert_eq!(odb.read(&id).unwrap().1, b"in the alternate\n");

        let _ = std::fs::remove_dir_all(&base);
    }
}
