//! The user's view of history. Keep the underlying store available to
//! connectivity checks, pack writers and both ends of the wire protocol.

use super::*;
use crate::object::Commit;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

pub(super) struct History {
    pub(super) raw: CombinedOdb<StdFs>,
    replacements: BTreeMap<ObjectId, ObjectId>,
    grafts: BTreeMap<ObjectId, Vec<ObjectId>>,
}

impl History {
    pub(super) fn new(raw: CombinedOdb<StdFs>) -> Self {
        Self {
            raw,
            replacements: BTreeMap::new(),
            grafts: BTreeMap::new(),
        }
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
    /// Reads through replace refs. Parsed commits and revision walks also
    /// honour parent lists in `info/grafts`. For the actual objects, including
    /// the bases of pack deltas, use [`Repository::objects`].
    pub fn history(&self) -> &impl ObjectDatabase {
        &self.odb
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
        self.resolve(*id)
            .is_ok_and(|target| self.raw.contains(&target))
    }
    fn read(&self, id: &ObjectId) -> Result<(ObjectType, Vec<u8>)> {
        self.raw.read(&self.resolve(*id)?)
    }
    fn write(&self, ty: ObjectType, payload: &[u8]) -> Result<ObjectId> {
        self.raw.write(ty, payload)
    }
    fn read_object(&self, id: &ObjectId) -> Result<Object> {
        let mut object = self.raw.read_object(&self.resolve(*id)?)?;
        if let Object::Commit(c) = &mut object
            && let Some(parents) = self.grafts.get(id)
        {
            c.parents.clone_from(parents);
        }
        Ok(object)
    }
    fn read_typed(&self, id: &ObjectId, expected: ObjectType) -> Result<Vec<u8>> {
        let bytes = self.raw.read_typed(&self.resolve(*id)?, expected)?;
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
