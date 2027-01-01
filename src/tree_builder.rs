//! Building tree objects from a flat path list (`git write-tree`).
//!
//! The staging index is a flat, sorted list of `path → (mode, blob id)`. A
//! commit, however, points at a *tree*, which is a nested directory structure.
//! [`write_tree_from_index`] turns the former into the latter: it groups index
//! entries by directory, writes a tree object for each directory bottom-up
//! (children before parents, as content-addressing requires), and returns the
//! id of the root tree.
//!
//! Only stage-0 entries are used — an index with unresolved merge conflicts
//! (stages 1–3) cannot be turned into a tree, which mirrors git refusing
//! `write-tree` on a conflicted index.

mod editor;
pub use editor::TreeEditor;

use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::index::Index;
use crate::object::ObjectType;
use crate::object::tree::{FileMode, append_entry, cmp_names};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;

/// Writes the tree objects described by `index` into `odb`, returning the root
/// tree id. Errors if the index has conflict-stage entries.
pub fn write_tree_from_index<D: ObjectDatabase>(odb: &D, index: &Index) -> Result<ObjectId> {
    tree_from_index(index, &|bytes| odb.write(ObjectType::Tree, bytes))
}

/// Compute the tree ID a write of this index would produce, without
/// reading objects or writing any intermediate trees to the database.
pub fn hash_tree_from_index(index: &Index) -> Result<ObjectId> {
    tree_from_index(index, &|bytes| {
        Ok(crate::hash::hash_object(
            index.algo,
            ObjectType::Tree,
            bytes,
        ))
    })
}

fn tree_from_index(index: &Index, store: &impl Fn(&[u8]) -> Result<ObjectId>) -> Result<ObjectId> {
    if index.entries.iter().any(|e| e.stage != 0) {
        return Err(Error::Reference(
            "cannot write-tree: index has unmerged (conflict) entries".into(),
        ));
    }
    let file =
        |e: &'_ crate::index::IndexEntry| e.extended_flags & crate::index::EXT_INTENT_TO_ADD == 0;
    // Parsed indexes are already in tree order, with a real trailing
    // slash on sparse directories. Only sort pointers for unsorted input.
    if index.entries.is_sorted_by(|a, b| a.path <= b.path) {
        build(
            store,
            index.entries.iter().filter(|e| file(e)).map(index_entry),
        )
    } else {
        let mut sorted: Vec<_> = index.entries.iter().filter(|e| file(e)).collect();
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        build(store, sorted.into_iter().map(index_entry))
    }
}

fn index_entry(e: &crate::index::IndexEntry) -> Result<(&[u8], FileMode, ObjectId)> {
    let path = if e.is_sparse_directory() {
        &e.path[..e.path.len() - 1]
    } else {
        &e.path
    };
    Ok((path, FileMode::from_mode_bits(e.mode)?, e.id))
}

/// Builds nested tree objects from a flat `(path, mode, id)` entry list (paths
/// are `/`-joined, relative to the root) and returns the root tree id. The
/// entries are sorted by path internally, so any order is accepted. This is the
/// tree-construction primitive shared by `write-tree` and the merge machinery.
pub fn write_tree_from_entries<D: ObjectDatabase>(
    odb: &D,
    mut entries: Vec<(Vec<u8>, FileMode, ObjectId)>,
) -> Result<ObjectId> {
    entries.sort_by(|a, b| cmp_names(&a.0, a.1, &b.0, b.1));
    build(
        &|bytes| odb.write(ObjectType::Tree, bytes),
        entries
            .iter()
            .map(|(path, mode, id)| Ok((path.as_slice(), *mode, *id))),
    )
}

/// One open directory. Its prefix always includes the trailing slash,
/// except for the root whose prefix is empty.
struct Directory<'a> {
    prefix: &'a [u8],
    bytes: Vec<u8>,
}

fn finish(
    store: &impl Fn(&[u8]) -> Result<ObjectId>,
    stack: &mut Vec<Directory<'_>>,
) -> Result<()> {
    let dir = stack.pop().unwrap();
    let parent = stack.last_mut().unwrap();
    let id = store(&dir.bytes)?;
    let name = &dir.prefix[parent.prefix.len()..dir.prefix.len() - 1];
    append_entry(&mut parent.bytes, FileMode::Tree, name, &id);
    Ok(())
}

/// Consume sorted paths once. As soon as a path leaves a directory its
/// payload is complete and can be written directly into the object store.
fn build<'a>(
    store: &impl Fn(&[u8]) -> Result<ObjectId>,
    entries: impl IntoIterator<Item = Result<(&'a [u8], FileMode, ObjectId)>>,
) -> Result<ObjectId> {
    let mut stack = alloc::vec![Directory {
        prefix: b"",
        bytes: Vec::new()
    }];
    for entry in entries {
        let (path, mode, id) = entry?;
        while !path.starts_with(stack.last().unwrap().prefix) {
            finish(store, &mut stack)?;
        }
        let mut start = stack.last().unwrap().prefix.len();
        while let Some(slash) = path[start..].iter().position(|&b| b == b'/') {
            if slash == 0 || path[start..start + slash].contains(&0) {
                return Err(Error::Parse("tree: invalid directory name".into()));
            }
            start += slash + 1;
            stack.push(Directory {
                prefix: &path[..start],
                bytes: Vec::new(),
            });
        }
        if start == path.len() || path[start..].contains(&0) {
            return Err(Error::Parse("tree: invalid file name".into()));
        }
        append_entry(
            &mut stack.last_mut().unwrap().bytes,
            mode,
            &path[start..],
            &id,
        );
    }
    while stack.len() > 1 {
        finish(store, &mut stack)?;
    }
    store(&stack[0].bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::IndexEntry;
    use crate::odb::MemoryOdb;
    use crate::oid::HashAlgo;

    fn entry(path: &[u8], id: ObjectId) -> IndexEntry {
        IndexEntry {
            ctime: (0, 0),
            mtime: (0, 0),
            dev: 0,
            ino: 0,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            size: 0,
            id,
            stage: 0,
            assume_valid: false,
            extended_flags: 0,
            path: path.to_vec(),
        }
    }

    #[test]
    fn deep_path_and_shared_directory_prefixes() {
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let blob = odb.write(ObjectType::Blob, b"x").unwrap();
        let mut path = b"a/".repeat(4096);
        path.push(b'f');
        let mut index = Index::new(HashAlgo::Sha1);
        index.entries.push(entry(&path, blob));
        index.entries.push(entry(b"a.txt", blob));
        index.entries.push(entry(b"a0", blob));
        index.entries.push(entry(b"a-b", blob));
        let expected = hash_tree_from_index(&index).unwrap();
        assert!(!odb.contains(&expected));
        let id = write_tree_from_index(&odb, &index).unwrap();
        assert_eq!(expected, id);
        let crate::object::Object::Tree(root) = odb.read_object(&id).unwrap() else {
            panic!()
        };
        let names: Vec<_> = root.entries.iter().map(|e| e.name.as_slice()).collect();
        assert_eq!(names, [b"a-b".as_slice(), b"a.txt", b"a", b"a0"]);
        let files = crate::walk::flatten_tree(&odb, &id).unwrap();
        assert_eq!(files.len(), 4);
        assert_eq!(files.get(&path), Some(&(FileMode::Regular, blob)));
        let mut flat = files
            .into_iter()
            .filter(|(p, _)| *p != path)
            .map(|(p, (mode, id))| (p, mode, id))
            .collect::<Vec<_>>();
        flat.push((b"a".to_vec(), FileMode::Tree, root.get(b"a").unwrap().id));
        assert_eq!(write_tree_from_entries(&odb, flat).unwrap(), id);
    }

    #[test]
    fn builds_nested_tree() {
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let blob = odb.write(ObjectType::Blob, b"x").unwrap();

        let mut index = Index::new(HashAlgo::Sha1);
        index.entries.push(entry(b"README", blob));
        index.entries.push(entry(b"src/main.rs", blob));
        index.entries.push(entry(b"src/lib.rs", blob));

        let root_id = write_tree_from_index(&odb, &index).unwrap();

        // Root has README (blob) and src (tree).
        let root = match odb.read_object(&root_id).unwrap() {
            crate::object::Object::Tree(t) => t,
            _ => panic!("root is not a tree"),
        };
        assert_eq!(root.entries.len(), 2);
        let src = root.get(b"src").expect("src entry");
        assert_eq!(src.mode, FileMode::Tree);

        // The src subtree has both files.
        let sub = match odb.read_object(&src.id).unwrap() {
            crate::object::Object::Tree(t) => t,
            _ => panic!("src is not a tree"),
        };
        assert_eq!(sub.entries.len(), 2);
        assert!(sub.get(b"main.rs").is_some());
        assert!(sub.get(b"lib.rs").is_some());
    }
}
