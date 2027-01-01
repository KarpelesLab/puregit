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

/// How to combine an incoming note with a note already at the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Combine {
    /// Replace the destination, including deleting it for an absent source.
    Overwrite,
    /// Keep an existing destination.
    Ignore,
    /// Separate the two note bodies by a blank line.
    Concatenate,
    /// Sort and deduplicate non-empty lines.
    CatSortUniq,
}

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
        Self::at(repo, name, tip)
    }

    /// Read a historical notes tree. Publishing with [`Self::commit`]
    /// requires the reference to still point to this exact snapshot.
    pub fn at(repo: &'r Repository, name: &str, tip: Option<ObjectId>) -> Result<Self> {
        if !name.starts_with("refs/notes/") || !crate::refs::is_valid_ref_name(name) {
            return Err(Error::Reference("invalid notes ref".into()));
        }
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

    /// Commit used to populate this snapshot, if the reference exists.
    pub fn tip(&self) -> Option<ObjectId> {
        self.tip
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
        self.insert(object, id);
        Ok(id)
    }

    fn insert(&mut self, object: ObjectId, id: ObjectId) {
        self.notes
            .entry(object)
            .or_insert_with(|| (object.to_hex().into_bytes(), id))
            .1 = id;
    }

    /// Combine a note blob from this repository with a destination note.
    /// Reuse the blob directly unless the contents need combining. Returns
    /// false only if neither side had a note.
    pub fn combine(
        &mut self,
        object: ObjectId,
        incoming: Option<ObjectId>,
        strategy: Combine,
    ) -> Result<bool> {
        if object.algo() != self.repo.algo()
            || incoming.is_some_and(|id| id.algo() != self.repo.algo())
        {
            return Err(Error::Reference("wrong object format for note".into()));
        }
        let old = self.get(&object);
        let Some(id) = incoming else {
            if strategy == Combine::Overwrite {
                self.remove(&object);
            }
            return Ok(old.is_some());
        };
        let Some(existing) = old else {
            self.insert(object, id);
            return Ok(true);
        };
        if existing == id || strategy == Combine::Ignore {
            return Ok(true);
        }
        if strategy == Combine::Overwrite {
            self.insert(object, id);
            return Ok(true);
        }
        let mut left = self
            .repo
            .objects()
            .read_typed(&existing, ObjectType::Blob)?;
        let right = self.repo.objects().read_typed(&id, ObjectType::Blob)?;
        if strategy == Combine::CatSortUniq {
            let mut data = Vec::new();
            for line in left
                .split(|&b| b == b'\n')
                .chain(right.split(|&b| b == b'\n'))
                .filter(|s| !s.is_empty())
                .collect::<alloc::collections::BTreeSet<_>>()
            {
                data.extend_from_slice(line);
                data.push(b'\n');
            }
            self.set(object, &data)?;
        } else if left.is_empty() {
            self.insert(object, id);
        } else if !right.is_empty() {
            if !left.ends_with(b"\n") {
                left.push(b'\n');
            }
            left.push(b'\n');
            left.extend_from_slice(&right);
            self.set(object, &left)?;
        }
        Ok(true)
    }

    /// Remove a note. Returns whether it existed.
    pub fn remove(&mut self, object: &ObjectId) -> bool {
        self.notes.remove(object).is_some()
    }

    /// Write one notes commit and advance the reference only if it still
    /// matches the snapshot. The checkout and index are never modified.
    pub fn commit(
        self,
        author: Signature,
        committer: Signature,
        message: Vec<u8>,
    ) -> Result<ObjectId> {
        let name = self.name.clone();
        let repo = self.repo;
        let tip = self.tip;
        let id = self.write_commit(tip.into_iter().collect(), author, committer, message)?;
        repo.refs().update_if(
            &name,
            &Reference::Direct(id),
            &tip.map_or(Expected::Missing, Expected::from),
        )?;
        Ok(id)
    }

    /// Write a notes snapshot without publishing it. This permits a merge
    /// with multiple parents and transactional updates of several refs.
    pub fn write_commit(
        mut self,
        parents: Vec<ObjectId>,
        author: Signature,
        committer: Signature,
        message: Vec<u8>,
    ) -> Result<ObjectId> {
        if parents.iter().any(|id| id.algo() != self.repo.algo()) {
            return Err(Error::Reference(
                "wrong object format for notes commit".into(),
            ));
        }
        self.other.extend(
            self.notes
                .into_values()
                .map(|(path, id)| (path, FileMode::Regular, id)),
        );
        let tree = crate::tree_builder::write_tree_from_entries(self.repo.objects(), self.other)?;
        let commit = Commit {
            tree,
            parents,
            author,
            committer,
            extra_headers: Vec::new(),
            message,
        };
        self.repo
            .write_object(ObjectType::Commit, &commit.serialize())
    }
}
