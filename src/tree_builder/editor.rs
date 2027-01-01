//! Edit a tree by opening only the directories along changed paths.
use super::*;
use crate::object::{Tree, TreeEntry};
use alloc::collections::BTreeMap;

#[derive(Clone, Copy)]
enum Node {
    Stored(FileMode, ObjectId),
    Open(usize),
}

type Directory = BTreeMap<Vec<u8>, Node>;

/// Incremental tree builder for a series of edits to a stored snapshot.
/// Unchanged subtrees retain their original object IDs without being read.
/// Paths are raw, repository-relative bytes. Does not touch an index or
/// working directory.
pub struct TreeEditor<'a, D: ObjectDatabase> {
    odb: &'a D,
    root: Node,
    // Parents precede children, so writing and dropping arbitrarily deep
    // directory hierarchies need no recursion.
    directories: Vec<Directory>,
}

impl<'a, D: ObjectDatabase> TreeEditor<'a, D> {
    /// Start from a tree ID or an empty snapshot.
    pub fn new(odb: &'a D, base: Option<ObjectId>) -> Self {
        let mut editor = Self {
            odb,
            root: Node::Open(0),
            directories: Vec::new(),
        };
        editor.reset(base);
        editor
    }

    /// Discard pending changes and switch to another snapshot.
    pub fn reset(&mut self, base: Option<ObjectId>) {
        self.directories.clear();
        self.root = match base {
            Some(id) => Node::Stored(FileMode::Tree, id),
            None => self.fresh(Directory::new()),
        };
    }

    fn fresh(&mut self, dir: Directory) -> Node {
        let id = self.directories.len();
        self.directories.push(dir);
        Node::Open(id)
    }

    fn open(&mut self, node: Node) -> Result<usize> {
        match node {
            Node::Open(id) => Ok(id),
            Node::Stored(FileMode::Tree, id) => {
                let bytes = self.odb.read_typed(&id, ObjectType::Tree)?;
                let tree = Tree::parse(self.odb.algo(), &bytes)?;
                let dir = tree
                    .entries
                    .into_iter()
                    .map(|e| (e.name, Node::Stored(e.mode, e.id)))
                    .collect();
                let i = self.directories.len();
                self.directories.push(dir);
                Ok(i)
            }
            _ => Err(Error::Parse("expected directory".into())),
        }
    }

    /// Set a leaf or graft an existing subtree. A directory in the way
    /// of a file, or vice versa, is replaced. The caller is responsible
    /// for supplying an object of the right type.
    pub fn set(&mut self, path: &[u8], mode: FileMode, id: ObjectId) -> Result<()> {
        if id.algo() != self.odb.algo() || id.is_zero() {
            return Err(Error::InvalidOid("invalid tree entry ID".into()));
        }
        self.change(path, Some(Node::Stored(mode, id)))
    }

    /// Remove a file or whole subtree. A missing path is a no-op.
    pub fn remove(&mut self, path: &[u8]) -> Result<()> {
        self.change(path, None)
    }

    fn change(&mut self, path: &[u8], value: Option<Node>) -> Result<()> {
        if !crate::index::is_safe_index_path(path) {
            return Err(Error::Parse("invalid tree edit path".into()));
        }
        let mut dir = self.open(self.root)?;
        self.root = Node::Open(dir);
        let mut parts = path.split(|&c| c == b'/').peekable();
        while let Some(name) = parts.next() {
            if parts.peek().is_none() {
                if let Some(node) = value {
                    self.directories[dir].insert(name.to_vec(), node);
                } else {
                    self.directories[dir].remove(name);
                }
                break;
            }
            let child = match self.directories[dir].get(name).copied() {
                Some(Node::Open(i)) => {
                    dir = i;
                    continue;
                }
                Some(node @ Node::Stored(FileMode::Tree, _)) => Node::Open(self.open(node)?),
                _ if value.is_none() => return Ok(()),
                _ => self.fresh(Directory::new()),
            };
            self.directories[dir].insert(name.to_vec(), child);
            if let Node::Open(i) = child {
                dir = i;
            }
        }
        Ok(())
    }

    /// Resolve a path in the edited tree. Requesting an edited directory
    /// writes pending trees to obtain its object ID.
    pub fn get(&mut self, path: &[u8]) -> Result<Option<(FileMode, ObjectId)>> {
        if path.is_empty() {
            return Ok(Some((FileMode::Tree, self.write()?)));
        }
        let mut node = self.root;
        for name in path.split(|&c| c == b'/') {
            let item = match node {
                Node::Open(dir) => self.directories[dir].get(name).copied(),
                Node::Stored(FileMode::Tree, id) => {
                    let bytes = self.odb.read_typed(&id, ObjectType::Tree)?;
                    let tree = Tree::parse(self.odb.algo(), &bytes)?;
                    tree.get(name).map(|e| Node::Stored(e.mode, e.id))
                }
                _ => None,
            };
            let Some(item) = item else { return Ok(None) };
            node = item;
        }
        match node {
            Node::Stored(mode, id) => Ok(Some((mode, id))),
            Node::Open(_) => {
                self.write()?;
                self.get(path)
            }
        }
    }

    /// Write changed directories bottom-up, pruning empty ones. Subsequent
    /// edits start from the resulting tree.
    pub fn write(&mut self) -> Result<ObjectId> {
        let root = match self.root {
            Node::Stored(_, id) => return Ok(id),
            Node::Open(root) => root,
        };
        let mut ids = alloc::vec![None; self.directories.len()];
        let mut live = alloc::vec![false; ids.len()];
        live[root] = true;
        for (i, dir) in self.directories.iter().enumerate() {
            if live[i] {
                for node in dir.values() {
                    if let Node::Open(j) = node {
                        live[*j] = true;
                    }
                }
            }
        }
        for (i, dir) in self.directories.iter().enumerate().rev() {
            if !live[i] {
                continue;
            }
            let mut entries = Vec::with_capacity(dir.len());
            for (name, node) in dir {
                let (mode, id) = match *node {
                    Node::Stored(mode, id) => (mode, id),
                    Node::Open(child) => match ids[child] {
                        Some(id) => (FileMode::Tree, id),
                        None => continue,
                    },
                };
                entries.push(TreeEntry {
                    name: name.clone(),
                    mode,
                    id,
                });
            }
            if !entries.is_empty() || i == root {
                ids[i] = Some(
                    self.odb
                        .write(ObjectType::Tree, &Tree { entries }.serialize())?,
                );
            }
        }
        let id = ids[root].expect("root is always written");
        self.reset(Some(id));
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{odb::MemoryOdb, oid::HashAlgo};
    #[test]
    fn lazy_tree_edits_and_type_changes() {
        let db = MemoryOdb::new(HashAlgo::Sha256);
        let data = db.write(ObjectType::Blob, b"a").unwrap();
        let untouched = ObjectId::from_bytes(db.algo(), &[42; 32]).unwrap();
        let mut tree = TreeEditor::new(&db, None);
        tree.set(b"unavailable", FileMode::Tree, untouched).unwrap();
        tree.set(b"file", FileMode::Regular, data).unwrap();
        let start = tree.write().unwrap();
        tree.set(b"file/inner", FileMode::Executable, data).unwrap();
        let sub = tree.get(b"file").unwrap().unwrap();
        assert_eq!(sub.0, FileMode::Tree);
        tree.set(b"copy", sub.0, sub.1).unwrap();
        tree.remove(b"file/inner").unwrap();
        assert_eq!(tree.get(b"file").unwrap(), None);
        assert_eq!(
            tree.get(b"copy/inner").unwrap(),
            Some((FileMode::Executable, data))
        );
        tree.remove(b"copy").unwrap();
        tree.set(b"file", FileMode::Regular, data).unwrap();
        tree.remove(b"file/missing").unwrap();
        assert_eq!(tree.write().unwrap(), start);
    }
}
