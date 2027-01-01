//! The user's view of history. Keep the underlying store available to
//! connectivity checks, pack writers and both ends of the wire protocol.

use super::*;
use crate::object::Commit;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use std::sync::{Arc, Mutex};

/// Called to install missing objects in the given repository. The handle
/// shares the calling repository's physical store and has no promisor
/// handler or history overrides. It may be used with a client transport.
pub type PromisorHandler = Arc<
    dyn Fn(&mut Repository, &[ObjectId]) -> Result<()> + Send + Sync + core::panic::RefUnwindSafe,
>;

struct Promisor {
    location: Location,
    fetch: PromisorHandler,
    lock: Mutex<()>,
}

pub(super) struct History {
    pub(super) raw: Arc<CombinedOdb<StdFs>>,
    promisor: Option<Promisor>,
    replacements: BTreeMap<ObjectId, ObjectId>,
    grafts: BTreeMap<ObjectId, Vec<ObjectId>>,
}

impl History {
    pub(super) fn new(raw: Arc<CombinedOdb<StdFs>>) -> Self {
        Self {
            raw,
            promisor: None,
            replacements: BTreeMap::new(),
            grafts: BTreeMap::new(),
        }
    }

    fn demand(&self, ids: &[ObjectId]) -> Result<()> {
        let Some(p) = &self.promisor else {
            return Ok(());
        };
        let _guard = p
            .lock
            .lock()
            .map_err(|_| Error::Io("promisor handler failed".into()))?;
        let mut missing: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| !id.is_zero() && id.algo() == self.raw.algo() && !self.raw.contains(id))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        missing.sort_unstable();
        missing.dedup();
        let mut view = Repository::with_store(p.location.clone(), self.raw.clone());
        (p.fetch)(&mut view, &missing)?;
        if let Some(id) = missing.iter().find(|id| !self.raw.contains(id)) {
            return Err(Error::Protocol(format!("promisor did not provide {id}")));
        }
        Ok(())
    }

    fn resolve(&self, mut id: ObjectId) -> Result<ObjectId> {
        // Like lookup_replace_object, bound both cycles and long chains.
        for _ in 0..5 {
            let Some(next) = self.replacements.get(&id) else {
                return Ok(id);
            };
            id = *next;
        }
        Err(Error::Parse(alloc::format!(
            "replace depth too high for object {id}"
        )))
    }

    pub(super) fn modified(&self) -> bool {
        !self.replacements.is_empty() || !self.grafts.is_empty()
    }
}

impl Repository {
    /// Enable retrieval of missing objects on history reads and queries.
    /// Disabled by default. Physical reads via [`Self::objects`] remain
    /// local, including connectivity checks and transport negotiation.
    /// Calls are serialized. The handler should use the supplied handle
    /// and must not re-enter the original handle.
    pub fn set_promisor_handler(&mut self, handler: Option<PromisorHandler>) {
        self.odb.promisor = handler.map(|fetch| Promisor {
            location: self.location.clone(),
            fetch,
            lock: Mutex::new(()),
        });
    }

    /// Fetch missing objects in one batch, honoring replacement refs.
    /// Without a handler the iterator is never consumed.
    pub fn prefetch_objects(&self, ids: impl IntoIterator<Item = ObjectId>) -> Result<()> {
        if self.odb.promisor.is_none() {
            return Ok(());
        }
        let mut wanted = Vec::new();
        for id in ids {
            let target = self.odb.resolve(id)?;
            if !self.objects().contains_packed(&target) {
                wanted.push(target);
            }
        }
        if wanted.is_empty() {
            return Ok(());
        }
        self.odb.demand(&wanted)
    }

    /// Reads through replace refs. Parsed commits and revision walks also
    /// honour parent lists in `info/grafts`. For the actual objects, including
    /// the bases of pack deltas, use [`Repository::objects`].
    pub fn history(&self) -> &impl ObjectDatabase {
        &self.odb
    }

    pub(crate) fn modified_history(&self) -> bool {
        self.odb.modified()
    }

    /// Ignore replace refs for the lifetime of this repository handle.
    pub fn disable_replacements(&mut self) {
        self.location.no_replace_objects = true;
        self.odb.replacements.clear();
    }

    /// Re-read history overrides, e.g. after changing refs/replace.
    pub fn reload_history(&mut self) -> Result<()> {
        let mut replacements = BTreeMap::new();
        if !self.location.no_replace_objects {
            let refs = self.refs.replace_refs()?;
            if !refs.is_empty()
                && self
                    .effective_config()?
                    .get_bool("core", None, "usereplacerefs")
                    != Some(false)
            {
                for (name, target) in refs {
                    if let Ok(id) = ObjectId::from_hex(self.algo, &name["refs/replace/".len()..]) {
                        replacements.insert(id, target);
                    }
                }
            }
        }
        let mut grafts = BTreeMap::new();
        let fs = StdFs::new(self.common_dir());
        if fs.exists("info/grafts") {
            let data = fs.read("info/grafts")?;
            for line in data.split(|&b| b == b'\n') {
                let Ok(text) = core::str::from_utf8(line) else {
                    continue;
                };
                let mut fields = text
                    .split_ascii_whitespace()
                    .map(|s| ObjectId::from_hex(self.algo, s));
                if let Some(Ok(id)) = fields.next()
                    && let Ok(parents) = fields.collect::<Result<Vec<_>>>()
                {
                    grafts.insert(id, parents);
                }
            }
        }
        self.odb.replacements = replacements;
        self.odb.grafts = grafts;
        Ok(())
    }
}

impl ObjectDatabase for History {
    fn algo(&self) -> HashAlgo {
        self.raw.algo()
    }
    fn contains(&self, id: &ObjectId) -> bool {
        self.resolve(*id).is_ok_and(|target| {
            self.raw.contains(&target)
                || (self.promisor.is_some()
                    && self.demand(&[target]).is_ok()
                    && self.raw.contains(&target))
        })
    }
    fn open_stream(&self, id: &ObjectId) -> Result<crate::odb::ObjectStream> {
        let target = self.resolve(*id)?;
        match self.raw.open_stream(&target) {
            Err(Error::NotFound(_)) if self.promisor.is_some() => {
                self.demand(&[target])?;
                self.raw.open_stream(&target)
            }
            result => result,
        }
    }

    fn read(&self, id: &ObjectId) -> Result<(ObjectType, Vec<u8>)> {
        let target = self.resolve(*id)?;
        match self.raw.read(&target) {
            Err(Error::NotFound(_)) if self.promisor.is_some() => {
                self.demand(&[target])?;
                self.raw.read(&target)
            }
            result => result,
        }
    }
    fn write(&self, ty: ObjectType, payload: &[u8]) -> Result<ObjectId> {
        self.raw.write(ty, payload)
    }
    fn read_object(&self, id: &ObjectId) -> Result<Object> {
        let (ty, payload) = self.read(id)?;
        let mut object = Object::parse(self.algo(), ty, &payload)?;
        if let Object::Commit(c) = &mut object
            && let Some(parents) = self.grafts.get(id)
        {
            c.parents.clone_from(parents);
        }
        Ok(object)
    }
    fn read_typed(&self, id: &ObjectId, expected: ObjectType) -> Result<Vec<u8>> {
        let (actual, bytes) = self.read(id)?;
        if actual != expected {
            return Err(Error::UnexpectedType { expected, actual });
        }
        if expected == ObjectType::Commit
            && let Some(parents) = self.grafts.get(id)
        {
            let mut commit = Commit::parse(self.algo(), &bytes)?;
            commit.parents.clone_from(parents);
            return Ok(commit.serialize());
        }
        Ok(bytes)
    }
}
