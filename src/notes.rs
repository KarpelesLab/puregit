//! Notes stored as blobs in a separate history under `refs/notes/`.
//! Reading a notes tree once makes lookups during a log walk inexpensive.
use crate::Repository;
use crate::error::{Error, Result};
use crate::object::{Commit, FileMode, ObjectType, Signature};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::refs::{Expected, Reference};
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// A snapshot of a notes reference. Edits are private until [`Self::commit`].
pub struct Notes<'r> {
    repo: &'r Repository,
    name: String,
    tip: Option<ObjectId>,
    notes: BTreeMap<ObjectId, (Vec<u8>, ObjectId)>,
    other: Vec<(Vec<u8>, FileMode, ObjectId)>,
}

impl<'r> Notes<'r> {
    /// Read a named notes tree, accepting both flat and fanned-out names.
    /// A missing reference starts an empty notes history.
    pub fn open(repo: &'r Repository, name: &str) -> Result<Self> {
        if !name.starts_with("refs/notes/") || !crate::refs::is_valid_ref_name(name) {
            return Err(Error::Reference("invalid notes ref".into()));
        }
        let tip = match repo.refs().lookup(name) {
            Ok(Reference::Direct(id)) => Some(id),
            Err(Error::NotFound(_)) => None,
            Ok(Reference::Symbolic(_)) => {
                return Err(Error::Reference("symbolic notes ref".into()));
            }
            Err(e) => return Err(e),
        };
        let mut notes = BTreeMap::new();
        let mut other = Vec::new();
        if let Some(id) = tip {
            let tree = repo.commit_tree(&id)?;
            for (path, (mode, blob)) in crate::walk::flatten_tree(repo.objects(), &tree)? {
                let key = path
                    .iter()
                    .copied()
                    .filter(|&c| c != b'/')
                    .collect::<Vec<_>>();
                if mode == FileMode::Regular
                    && key.len() == repo.algo().hex_len()
                    && key.iter().all(u8::is_ascii_hexdigit)
                {
                    let object = ObjectId::from_hex(repo.algo(), &String::from_utf8_lossy(&key))?;
                    if notes.insert(object, (path, blob)).is_some() {
                        return Err(Error::Reference("duplicate note for one object".into()));
                    }
                } else {
                    other.push((path, mode, blob));
                }
            }
        }
        Ok(Self {
            repo,
            name: name.to_string(),
            tip,
            notes,
            other,
        })
    }

    /// The reference storing this collection.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Enumerate annotated objects and note blob IDs in object order.
    pub fn iter(&self) -> impl Iterator<Item = (ObjectId, ObjectId)> + '_ {
        self.notes.iter().map(|(id, (_, blob))| (*id, *blob))
    }

    /// The blob ID of an object's note.
    pub fn get(&self, object: &ObjectId) -> Option<ObjectId> {
        self.notes.get(object).map(|v| v.1)
    }

    /// Read the note bytes for one object.
    pub fn read(&self, object: &ObjectId) -> Result<Option<Vec<u8>>> {
        self.get(object)
            .map(|id| self.repo.objects().read_typed(&id, ObjectType::Blob))
            .transpose()
    }

    /// Insert or replace a note, retaining an existing fanout path.
    pub fn set(&mut self, object: ObjectId, content: &[u8]) -> Result<ObjectId> {
        if object.algo() != self.repo.algo() {
            return Err(Error::Reference("wrong object format for note".into()));
        }
        let id = self.repo.write_object(ObjectType::Blob, content)?;
        self.notes
            .entry(object)
            .or_insert_with(|| (object.to_hex().into_bytes(), id))
            .1 = id;
        Ok(id)
    }

    /// Remove a note. Returns whether it existed.
    pub fn remove(&mut self, object: &ObjectId) -> bool {
        self.notes.remove(object).is_some()
    }

    /// Write one notes commit and advance the reference only if it still
    /// matches the snapshot. The checkout and index are never modified.
    pub fn commit(
        mut self,
        author: Signature,
        committer: Signature,
        message: Vec<u8>,
    ) -> Result<ObjectId> {
        self.other.extend(
            self.notes
                .into_values()
                .map(|(path, id)| (path, FileMode::Regular, id)),
        );
        let tree = crate::tree_builder::write_tree_from_entries(self.repo.objects(), self.other)?;
        let commit = Commit {
            tree,
            parents: self.tip.into_iter().collect(),
            author,
            committer,
            extra_headers: Vec::new(),
            message,
        };
        let id = self
            .repo
            .write_object(ObjectType::Commit, &commit.serialize())?;
        self.repo.refs().update_if(
            &self.name,
            &Reference::Direct(id),
            &self.tip.map_or(Expected::Missing, Expected::from),
        )?;
        Ok(id)
    }
}
