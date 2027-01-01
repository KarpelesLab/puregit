//! Ordered tree comparisons without building a full map on either side.
use super::*;
use crate::object::tree::{EntryRef, cmp_names, parse_entry};

/// How to continue after reporting a change to [`visit_tree_changes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeVisit {
    /// Visit a changed directory's children, or continue after a leaf.
    Descend,
    /// Move on to the next sibling, skipping any children.
    Skip,
    /// End the entire traversal now.
    Stop,
}

struct Cursor {
    id: Option<ObjectId>,
    bytes: Vec<u8>,
    at: usize,
}

impl Cursor {
    fn open(
        odb: &impl ObjectDatabase,
        id: Option<ObjectId>,
        active: &mut BTreeSet<ObjectId>,
    ) -> Result<Self> {
        let bytes = if let Some(id) = id {
            if !active.insert(id) {
                return Err(Error::Parse(alloc::format!("cyclic tree at {id}")));
            }
            odb.read_typed(&id, ObjectType::Tree)?
        } else {
            Vec::new()
        };
        Ok(Self { id, bytes, at: 0 })
    }

    fn peek(&self, algo: HashAlgo) -> Result<Option<(EntryRef<'_>, usize)>> {
        if self.at == self.bytes.len() {
            return Ok(None);
        }
        let (e, rest) = parse_entry(algo, &self.bytes[self.at..])?;
        Ok(Some((e, self.bytes.len() - rest.len())))
    }
}

/// Visit changed tree entries in Git order. A missing root denotes an empty
/// tree. Equal subtrees are skipped by id. Path bytes are root-relative and
/// reused between calls. Directories and leaves with the same name sort at
/// different positions, so file/directory replacements are two events.
/// Return [`TreeVisit::Descend`] for directories to include their children.
///
/// Requires Git's canonical entry order. Memory usage depends on the payloads
/// along the active path. Traversal uses a heap stack even for deep trees.
pub fn visit_tree_changes(
    odb: &impl ObjectDatabase,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    mut visit: impl FnMut(
        &[u8],
        Option<(FileMode, ObjectId)>,
        Option<(FileMode, ObjectId)>,
    ) -> TreeVisit,
) -> Result<()> {
    if old == new {
        return Ok(());
    }
    let (mut left, mut right) = (BTreeSet::new(), BTreeSet::new());
    let mut stack = alloc::vec![(
        0usize,
        Cursor::open(odb, old, &mut left)?,
        Cursor::open(odb, new, &mut right)?
    )];
    let mut path = Vec::new();
    let algo = odb.algo();
    while let Some((len, a, b)) = stack.last_mut() {
        let (mut x, mut y) = (a.peek(algo)?, b.peek(algo)?);
        if let (Some((u, _)), Some((v, _))) = (x, y) {
            match cmp_names(u.name, u.mode, v.name, v.mode) {
                core::cmp::Ordering::Less => y = None,
                core::cmp::Ordering::Greater => x = None,
                core::cmp::Ordering::Equal => (),
            }
        }
        let Some((entry, _)) = x.or(y) else {
            if let Some(id) = a.id {
                left.remove(&id);
            }
            if let Some(id) = b.id {
                right.remove(&id);
            }
            stack.pop();
            continue;
        };
        let [old, new] = [x, y].map(|side| side.map(|(e, _)| (e.mode, e.id)));
        if old != new {
            path.truncate(*len);
            if *len > 0 {
                path.push(b'/');
            }
            path.extend_from_slice(entry.name);
        }
        let dir = entry.mode.is_tree();
        let (next_a, next_b) = (x.map_or(a.at, |e| e.1), y.map_or(b.at, |e| e.1));
        a.at = next_a;
        b.at = next_b;
        if old == new {
            continue;
        }
        match visit(&path, old, new) {
            TreeVisit::Stop => break,
            TreeVisit::Descend if dir => {
                let a = Cursor::open(odb, old.map(|e| e.1), &mut left)?;
                let b = Cursor::open(odb, new.map(|e| e.1), &mut right)?;
                stack.push((path.len(), a, b));
            }
            _ => (),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::TreeEntry;
    use crate::odb::MemoryOdb;

    #[test]
    fn directory_file_swaps_and_unchanged_missing_subtrees() {
        use FileMode::{Regular, Tree as Directory};
        for algo in [HashAlgo::Sha1, HashAlgo::Sha256] {
            let db = MemoryOdb::new(algo);
            let leaf = db.write(ObjectType::Blob, b"file").unwrap();
            let missing = ObjectId::zero(algo);
            let tree = |items: &[(&[u8], FileMode, ObjectId)]| {
                let entries = items
                    .iter()
                    .map(|&(name, mode, id)| TreeEntry {
                        name: name.to_vec(),
                        mode,
                        id,
                    })
                    .collect();
                db.write(ObjectType::Tree, &Tree { entries }.serialize())
                    .unwrap()
            };
            let sub = tree(&[(b"child", Regular, leaf)]);
            let old = tree(&[(b"foo", Regular, leaf), (b"same", Directory, missing)]);
            let new = tree(&[
                (b"foo", Directory, sub),
                (b"foo.txt", Regular, leaf),
                (b"same", Directory, missing),
            ]);
            let changes = diff_trees(&db, Some(&old), Some(&new)).unwrap();
            assert_eq!(
                changes
                    .iter()
                    .map(|c| (c.path.as_slice(), c.change))
                    .collect::<Vec<_>>(),
                [
                    (b"foo".as_slice(), TreeChange::Deleted),
                    (b"foo.txt", TreeChange::Added),
                    (b"foo/child", TreeChange::Added)
                ]
            );
            let mut calls = 0;
            visit_tree_changes(&db, None, Some(new), |_, _, _| {
                calls += 1;
                TreeVisit::Stop
            })
            .unwrap();
            assert_eq!(calls, 1);
            assert!(diff_trees(&db, None, Some(&new)).is_err());
        }
    }
}
