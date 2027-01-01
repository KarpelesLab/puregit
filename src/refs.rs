//! References — branches, tags, `HEAD`, and the ref store.
//!
//! A reference is a named pointer. It is either *direct* (it holds an
//! [`ObjectId`]) or *symbolic* (it holds the name of another ref, like `HEAD →
//! refs/heads/main`). On disk a ref is either a "loose" file under
//! `refs/…` (or a top-level pseudo-ref like `HEAD`) containing one line, or an
//! entry in the consolidated `packed-refs` file.
//!
//! This module owns:
//! - [`is_valid_ref_name`] — git's reference-name rules (`git-check-ref-format`).
//! - [`Reference`] — the direct/symbolic value, with [`Reference::parse`] for a
//!   loose ref file's contents.
//! - [`parse_packed_refs`] — the `packed-refs` file format (incl. peeled tags).
//! - [`RefStore`] — a [`crate::vfs::Vfs`]-backed store that resolves and updates refs.
//!
//! # Several writers
//!
//! Refs are written the way git does it, so that both can work on a repository
//! at the same time. Whoever creates `<ref>.lock` may write the ref: the new value
//! goes into that file, which is then renamed. Deleting a ref takes
//! `packed-refs.lock` as well. A lock held by somebody else is waited for, for a
//! moment.
//!
//! That alone keeps the files intact, but not the work of others: a value that
//! was read, thought about and written back may have been replaced in the
//! meantime. [`RefStore::update_if`] and [`RefStore::delete_if`] take the value
//! the ref is supposed to have, and check it with the lock held.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::error::{Error, ObjectKindHint, Result};
use crate::oid::{HashAlgo, ObjectId};
use crate::vfs::Vfs;
#[cfg(feature = "std")]
mod migrate;
mod reftable;

/// The value of a reference: a direct object id or a pointer to another ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reference {
    /// Points directly at an object.
    Direct(ObjectId),
    /// Points at another reference by name (`ref: refs/heads/main`).
    Symbolic(String),
}

impl Reference {
    /// Parses the contents of a loose ref file.
    ///
    /// A symbolic ref is `ref: <target>\n`; otherwise the file holds a single
    /// hex object id. Trailing whitespace is tolerated.
    pub fn parse(algo: HashAlgo, contents: &[u8]) -> Result<Self> {
        let text = core::str::from_utf8(contents)
            .map_err(|_| Error::Reference("non-utf8 ref contents".to_string()))?
            .trim();
        if let Some(target) = text.strip_prefix("ref:") {
            let target = target.trim();
            if !is_valid_ref_name(target) {
                return Err(Error::Reference(format!(
                    "symbolic ref target is not a valid name: {target:?}"
                )));
            }
            Ok(Reference::Symbolic(target.to_string()))
        } else {
            Ok(Reference::Direct(ObjectId::from_hex(algo, text)?))
        }
    }

    /// Serializes the ref to its loose-file contents (with trailing newline).
    pub fn to_file_contents(&self) -> Vec<u8> {
        let mut s = match self {
            Reference::Direct(id) => id.to_hex(),
            Reference::Symbolic(target) => format!("ref: {target}"),
        };
        s.push('\n');
        s.into_bytes()
    }
}

/// Validates a reference name against git's rules (a subset of
/// `git-check-ref-format`): no `..`, no leading/trailing or doubled `/`, no
/// control or special characters (` `, `~`, `^`, `:`, `?`, `*`, `[`, `\`), no
/// component starting with `.` or ending in `.lock`, and not the single
/// character `@`.
pub fn is_valid_ref_name(name: &str) -> bool {
    if name.is_empty() || name == "@" {
        return false;
    }
    if name.starts_with('/') || name.ends_with('/') || name.contains("//") {
        return false;
    }
    if name.contains("..") || name.contains("@{") {
        return false;
    }
    if name.ends_with('.') || name.ends_with(".lock") {
        return false;
    }
    for component in name.split('/') {
        if component.is_empty() || component.starts_with('.') || component.ends_with(".lock") {
            return false;
        }
    }
    for &b in name.as_bytes() {
        match b {
            0..=0x20 | 0x7f => return false, // control chars and space
            b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\' => return false,
            _ => {}
        }
    }
    true
}

/// One parsed entry from a `packed-refs` file: the ref name, its object id, and
/// (for annotated tags) the peeled commit id from the following `^…` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedRef {
    /// The full ref name (e.g. `refs/tags/v1.0`).
    pub name: String,
    /// The object the ref points at.
    pub id: ObjectId,
    /// For an annotated tag, the underlying commit (the `^<oid>` peel line).
    pub peeled: Option<ObjectId>,
}

/// `packed`, the contents of a `packed-refs` file, without the ref `name`, or
/// `None` if it is not in there. Everything else stays as it is, whether it is
/// understood here or not.
fn without_packed_ref(packed: &[u8], name: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(packed.len());
    let mut dropping = false;
    let mut found = false;
    for line in packed.split_inclusive(|&b| b == b'\n') {
        // A line with a peeled tag belongs to the one before.
        if !line.starts_with(b"^") {
            let text = line.trim_ascii_end();
            dropping = !text.starts_with(b"#")
                && (text.iter().position(|&b| b == b' '))
                    .is_some_and(|at| &text[at + 1..] == name.as_bytes());
            found |= dropping;
        }
        if !dropping {
            out.extend_from_slice(line);
        }
    }
    found.then_some(out)
}

/// Parses a `packed-refs` file into its entries.
///
/// The format is a `# pack-refs with: …` header line, then `"<oid> <name>"`
/// lines, each optionally followed by a `"^<oid>"` line giving the peeled
/// target of an annotated tag.
pub fn parse_packed_refs(algo: HashAlgo, contents: &[u8]) -> Result<Vec<PackedRef>> {
    let text = core::str::from_utf8(contents)
        .map_err(|_| Error::Reference("non-utf8 packed-refs".to_string()))?;
    let mut out: Vec<PackedRef> = Vec::new();
    // Tracks whether the most recent ref line was skipped for an invalid name,
    // so a following `^<oid>` peel line is dropped with it rather than being
    // mis-attached to an earlier, valid ref.
    let mut last_skipped = false;
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(peel) = line.strip_prefix('^') {
            let id = ObjectId::from_hex(algo, peel.trim())?;
            if last_skipped {
                // The ref this peel belongs to was rejected; ignore the peel.
                continue;
            }
            let last = out
                .last_mut()
                .ok_or_else(|| Error::Reference("packed-refs: peel line without ref".into()))?;
            last.peeled = Some(id);
            continue;
        }
        let (oid, name) = line
            .split_once(' ')
            .ok_or_else(|| Error::Reference("packed-refs: malformed line".into()))?;
        let name = name.trim();
        // A `packed-refs` file can come from an untrusted remote (it is written
        // during fetch/clone). Unlike the loose-ref write path, names here were
        // stored unchecked (D5); a malformed name (`..`, control chars, an
        // absolute-looking path) must not become a resolvable ref. Match git and
        // skip such lines rather than aborting the whole parse.
        if !is_valid_ref_name(name) {
            last_skipped = true;
            continue;
        }
        last_skipped = false;
        out.push(PackedRef {
            name: name.to_string(),
            id: ObjectId::from_hex(algo, oid.trim())?,
            peeled: None,
        });
    }
    Ok(out)
}

/// Follow annotated tags to the object stored alongside the direct ID.
fn peel_ref(odb: &impl crate::odb::ObjectDatabase, id: ObjectId) -> Result<Option<ObjectId>> {
    let mut target = id;
    let mut seen = alloc::collections::BTreeSet::new();
    loop {
        let (kind, bytes) = odb.read(&target)?;
        if kind != crate::object::ObjectType::Tag {
            return Ok((target != id).then_some(target));
        }
        if !seen.insert(target) {
            return Err(Error::Reference("tag cycle".into()));
        }
        target = crate::object::Tag::parse(odb.algo(), &bytes)?.object;
    }
}

/// The directories of refs that each worktree has for itself.
const PER_WORKTREE_DIRS: [&str; 3] = ["refs/bisect", "refs/worktree", "refs/rewritten"];

/// Whether each worktree has a ref `name` of its own, as `git-worktree(1)`
/// lays down: true for `HEAD` and every other name outside `refs/`, and below
/// `refs/bisect/`, `refs/worktree/` and `refs/rewritten/`. All other refs are
/// shared between the worktrees of a repository.
pub fn is_per_worktree_ref(name: &str) -> bool {
    !(name == "refs" || name.starts_with("refs/"))
        || PER_WORKTREE_DIRS.iter().any(|dir| {
            name.strip_prefix(dir)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

/// A [`crate::vfs::Vfs`]-backed reference store rooted at the git directory.
///
/// Resolves loose refs first, then falls back to `packed-refs`, and follows
/// symbolic refs (with a depth limit) to a final object id.
///
/// In a linked worktree there are two directories to consider: the worktree's
/// own holds `HEAD` and what else [`is_per_worktree_ref`] says, the common one
/// everything else, `packed-refs` included (see
/// [`with_common`](Self::with_common)). From any worktree,
/// `main-worktree/HEAD` and `worktrees/<id>/HEAD` name the refs of another.
#[derive(Debug, Clone)]
pub struct RefStore<V: Vfs> {
    vfs: V,
    /// The common directory, if that is not where `vfs` is rooted.
    common: Option<V>,
    tables: bool,
    algo: HashAlgo,
}

const MAX_SYMREF_DEPTH: usize = 5;

/// What a ref must be like for [`RefStore::update_if`] or
/// [`RefStore::delete_if`] to go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expected {
    /// Whatever it is.
    Any,
    /// It must not exist, so that nobody else's is replaced.
    Missing,
    /// It must have this value.
    Value(Reference),
}

impl From<ObjectId> for Expected {
    /// The ref must point directly at `id`.
    fn from(id: ObjectId) -> Self {
        Expected::Value(Reference::Direct(id))
    }
}

/// For how many milliseconds to wait for the lock of a ref, and for that of
/// `packed-refs`. These are git's defaults.
const REF_LOCK_TIMEOUT: u64 = 100;
const PACKED_REFS_TIMEOUT: u64 = 1000;

/// Creates the lock file `lock` with `contents`, waiting for up to `timeout`
/// milliseconds if there is one.
fn take_lock<V: Vfs>(vfs: &V, lock: &str, contents: &[u8], timeout: u64) -> Result<()> {
    let mut waited = 0;
    let mut pause = 1;
    loop {
        let Err(e) = vfs.create_new(lock, contents) else {
            return Ok(());
        };
        // Without a lock in the way, something else is wrong. It may pass, such
        // as an empty directory being removed at the wrong moment.
        let limit = if vfs.exists(lock) {
            timeout
        } else {
            timeout.min(30)
        };
        // There is no clock to wait by without `std`.
        if cfg!(not(feature = "std")) || waited >= limit {
            return Err(e);
        }
        #[cfg(feature = "std")]
        std::thread::sleep(core::time::Duration::from_millis(pause));
        waited += pause;
        pause = (pause * 2).min(20);
    }
}

/// The lock on a ref: until it is dropped, nobody else writes this ref. See
/// [`RefStore::lock`].
pub(crate) struct RefLock<'a, V: Vfs> {
    store: &'a RefStore<V>,
    name: String,
    /// The directory the ref is in, its path there, and that of the lock file.
    vfs: &'a V,
    path: String,
    lock: String,
    held: bool,
}

impl<V: Vfs> RefLock<'_, V> {
    /// Fails unless the ref is as `expected`.
    pub(crate) fn check(&self, expected: &Expected) -> Result<()> {
        let wrong = |is: String| {
            Err(Error::Reference(format!(
                "cannot lock ref {:?}: {is}",
                self.name
            )))
        };
        let show = |value: &Reference| match value {
            Reference::Direct(id) => id.to_hex(),
            Reference::Symbolic(target) => target.clone(),
        };
        if *expected == Expected::Any {
            return Ok(());
        }
        match (self.store.lookup(&self.name), expected) {
            (Err(Error::NotFound(_)), Expected::Missing) => Ok(()),
            (Err(Error::NotFound(_)), _) => wrong("it does not exist".to_string()),
            (Err(e), _) => wrong(format!("{e}")),
            (Ok(_), Expected::Missing) => wrong("reference already exists".to_string()),
            (Ok(is), Expected::Value(value)) if is != *value => {
                wrong(format!("is at {} but expected {}", show(&is), show(value)))
            }
            (Ok(_), _) => Ok(()),
        }
    }

    /// Gives the ref the value it was locked for.
    pub(crate) fn commit(mut self) -> Result<()> {
        // Refs `<name>/…` that are gone may have left directories behind.
        remove_empty_dirs(self.vfs, &self.path);
        self.vfs.rename(&self.lock, &self.path)?;
        self.held = false;
        Ok(())
    }

    /// Deletes the ref.
    pub(crate) fn delete(self) -> Result<()> {
        const PACKED: &str = "packed-refs";
        const LOCK: &str = "packed-refs.lock";
        // `packed-refs` has no refs that a linked worktree has for itself.
        let common = self.store.common();
        if !core::ptr::eq(self.vfs, common) {
            return self.delete_loose();
        }
        // The lock is needed even if the ref is not in there: somebody may be
        // about to move it there. For the same reason it is held to the end.
        take_lock(common, LOCK, b"", PACKED_REFS_TIMEOUT).map_err(|_| locked_by_others(PACKED))?;
        let result = self
            .delete_packed(common, PACKED)
            .and_then(|()| self.delete_loose());
        let _ = common.remove_file(LOCK);
        result
    }

    /// Takes the ref out of the file `packed`. This comes before deleting the
    /// loose ref, or an old value would show up for a moment.
    fn delete_packed(&self, common: &V, packed: &str) -> Result<()> {
        if common.exists(packed)
            && let Some(rest) = without_packed_ref(&common.read(packed)?, &self.path)
        {
            common.write(packed, &rest)?;
        }
        Ok(())
    }

    fn delete_loose(&self) -> Result<()> {
        match self.vfs.metadata(&self.path) {
            Ok(crate::vfs::FileType::Dir) => Ok(()),
            Err(_) if !self.vfs.exists(&self.path) => Ok(()),
            _ => self.vfs.remove_file(&self.path),
        }
    }
}

impl<V: Vfs> Drop for RefLock<'_, V> {
    fn drop(&mut self) {
        if self.held {
            let _ = self.vfs.remove_file(&self.lock);
            prune_empty_parents(self.vfs, &self.path);
        }
    }
}

/// One operation on a named ref. Symbolic refs are operated on directly.
#[derive(Clone, Debug)]
pub enum RefChange {
    /// Write a loose ref.
    Set(Reference),
    /// Remove both loose and packed values.
    Delete,
    /// Check the expected value without changing anything.
    Verify,
}

/// An edit for [`RefStore::prepare`].
#[derive(Clone, Debug)]
pub struct RefEdit {
    /// Fully qualified name.
    pub name: String,
    /// Required previous value.
    pub expected: Expected,
    /// Action after every check succeeds.
    pub change: RefChange,
}

/// Prepared ref edits. Dropping this without calling [`Self::commit`] aborts.
pub struct RefTransaction<'a, V: Vfs> {
    tables: Vec<reftable::Update<'a, V>>,
    locks: Vec<(RefLock<'a, V>, RefChange)>,
    packed: Option<(&'a V, Option<Vec<u8>>)>,
}

impl<V: Vfs> Drop for RefTransaction<'_, V> {
    fn drop(&mut self) {
        if let Some((fs, _)) = self.packed.take() {
            let _ = fs.remove_file("packed-refs.lock");
        }
    }
}

impl<V: Vfs> RefTransaction<'_, V> {
    /// Publish the verified edits. As with Git's files backend, individual
    /// renames are atomic. An I/O failure during publication can leave some
    /// edits visible and readers can observe an intermediate state.
    pub fn commit(mut self) -> Result<()> {
        for table in self.tables.drain(..) {
            table.commit()?;
        }
        if let Some((fs, Some(data))) = &self.packed {
            fs.write("packed-refs", data)?;
        }
        for (lock, change) in self.locks.drain(..) {
            match change {
                RefChange::Set(_) => lock.commit()?,
                RefChange::Delete => lock.delete_loose()?,
                RefChange::Verify => (),
            }
        }
        Ok(())
    }
}

impl<V: Vfs> RefStore<V> {
    /// Lock the requested refs in name order and check their expected values.
    /// Duplicate edits, namespace conflicts, or failed checks release every
    /// lock and leave all refs untouched. Callers validate object existence.
    pub fn prepare(&self, edits: &[RefEdit]) -> Result<RefTransaction<'_, V>> {
        let mut tx = RefTransaction {
            locks: Vec::new(),
            packed: None,
            tables: Vec::new(),
        };
        if self.tables {
            tx.tables = self.prepare_tables(edits)?;
            return Ok(tx);
        }
        let mut ordered = BTreeMap::new();
        for edit in edits {
            if !is_valid_ref_name(&edit.name)
                || !(edit.name.starts_with("refs/")
                    || edit
                        .name
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b == b'_'))
            {
                return Err(Error::Reference(format!(
                    "invalid ref name {:?}",
                    edit.name
                )));
            }
            if ordered.insert(edit.name.as_str(), edit).is_some() {
                return Err(Error::Reference(format!(
                    "multiple updates for ref {:?}",
                    edit.name
                )));
            }
        }
        let mut deletes = alloc::collections::BTreeSet::new();
        let mut existing = None;
        for (&name, edit) in &ordered {
            let value = match &edit.change {
                RefChange::Set(value) => {
                    if let Reference::Symbolic(target) = value
                        && (!is_valid_ref_name(target) || !target.starts_with("refs/"))
                    {
                        return Err(Error::Reference(format!("invalid target {target:?}")));
                    }
                    Some(value)
                }
                RefChange::Delete | RefChange::Verify => None,
            };
            let lock = self.lock(name, value)?;
            lock.check(&edit.expected)?;
            if value.is_some()
                && name.starts_with("refs/")
                && !matches!(
                    lock.vfs.metadata(&lock.path),
                    Ok(crate::vfs::FileType::File)
                )
            {
                if existing.is_none() {
                    existing = Some(self.list()?);
                }
                let refs = existing.as_ref().unwrap();
                let prefix = format!("{name}/");
                if name.match_indices('/').any(|(at, _)| {
                    refs.contains_key(&name[..at]) || ordered.contains_key(&name[..at])
                }) || refs
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|(other, _)| other.starts_with(&prefix))
                    || ordered
                        .range(prefix.as_str()..)
                        .next()
                        .is_some_and(|(other, _)| other.starts_with(&prefix))
                {
                    return Err(Error::Reference(format!("conflicting ref name {name:?}")));
                }
            }
            if matches!(edit.change, RefChange::Delete) && core::ptr::eq(lock.vfs, self.common()) {
                deletes.insert(name.as_bytes());
            }
            tx.locks.push((lock, edit.change.clone()));
        }
        if !deletes.is_empty() {
            let fs = self.common();
            take_lock(fs, "packed-refs.lock", b"", PACKED_REFS_TIMEOUT)
                .map_err(|_| locked_by_others("packed-refs"))?;
            tx.packed = Some((fs, None));
            if fs.exists("packed-refs") {
                let bytes = fs.read("packed-refs")?;
                let mut drop_line = false;
                let mut kept = Vec::with_capacity(bytes.len());
                for line in bytes.split_inclusive(|b| *b == b'\n') {
                    if !line.starts_with(b"^") {
                        let text = line.trim_ascii_end();
                        drop_line = !text.starts_with(b"#")
                            && text
                                .iter()
                                .position(|b| *b == b' ')
                                .is_some_and(|at| deletes.contains(&text[at + 1..]));
                    }
                    if !drop_line {
                        kept.extend_from_slice(line);
                    }
                }
                if kept.len() != bytes.len() {
                    tx.packed = Some((fs, Some(kept)));
                }
            }
        }
        Ok(tx)
    }
}

fn locked_by_others(name: &str) -> Error {
    Error::Reference(format!(
        "cannot lock ref {name:?}: it is already locked (another update in progress?)"
    ))
}

/// Removes the directories that the ref at `path` was in as long as they are
/// empty, but not `refs/heads` and its like.
pub(crate) fn prune_empty_parents<V: Vfs>(vfs: &V, path: &str) {
    for (at, _) in path.rmatch_indices('/') {
        let dir = &path[..at];
        let below = dir.split_once("refs/").map_or("", |(_, rest)| rest);
        if !below.contains('/') || vfs.remove_empty_dir(dir).is_err() {
            return;
        }
    }
}

/// Removes `dir` if it is a directory without any files in it, only further
/// directories.
pub(crate) fn remove_empty_dirs<V: Vfs>(vfs: &V, dir: &str) {
    if !matches!(vfs.metadata(dir), Ok(crate::vfs::FileType::Dir)) {
        return;
    }
    for entry in vfs.read_dir(dir).unwrap_or_default() {
        remove_empty_dirs(vfs, &format!("{dir}/{}", entry.name));
    }
    let _ = vfs.remove_empty_dir(dir);
}

impl<V: Vfs> RefStore<V> {
    /// Creates a ref store over a VFS rooted at the git directory (so it reads
    /// `HEAD`, `refs/…`, and `packed-refs` directly).
    pub fn new(vfs: V, algo: HashAlgo) -> Self {
        RefStore {
            tables: vfs.exists("reftable/tables.list"),
            vfs,
            common: None,
            algo,
        }
    }

    /// Creates the ref store of a linked worktree: `vfs` is rooted at its own
    /// git directory, `common` at the one it shares with the other worktrees.
    pub fn with_common(vfs: V, common: V, algo: HashAlgo) -> Self {
        RefStore {
            tables: common.exists("reftable/tables.list"),
            vfs,
            common: Some(common),
            algo,
        }
    }

    /// Whether references are stored in an immutable reftable stack.
    pub fn is_reftable(&self) -> bool {
        self.tables
    }

    fn stack(&self, logs: bool) -> Result<reftable::Stack> {
        let mut stack = reftable::Stack::load(self.common(), self.algo, logs)?;
        if self.common.is_some() {
            stack.refs.retain(|name, _| !is_per_worktree_ref(name));
            stack.logs.retain(|(name, _), _| !is_per_worktree_ref(name));
            if self.vfs.exists("reftable/tables.list") {
                let local = reftable::Stack::load(&self.vfs, self.algo, logs)?;
                stack.refs.extend(
                    local
                        .refs
                        .into_iter()
                        .filter(|(name, _)| is_per_worktree_ref(name)),
                );
                stack.logs.extend(
                    local
                        .logs
                        .into_iter()
                        .filter(|((name, _), _)| is_per_worktree_ref(name)),
                );
            }
        }
        Ok(stack)
    }

    /// Read one reflog, including a qualified worktree name. Only the
    /// stack that owns the log needs to be opened.
    pub fn table_log(&self, name: &str) -> Result<Option<Vec<u8>>> {
        if !self.tables {
            return Ok(None);
        }
        let (fs, path) = self.table_root(name)?;
        if !fs.exists("reftable/tables.list") {
            return Ok(None);
        }
        let mut result = None;
        let stack = reftable::Stack::load(&*fs, self.algo, true)?;
        for ((key, _), line) in stack.logs {
            if key == path {
                result.get_or_insert_with(Vec::new).extend(line);
            }
        }
        Ok(result)
    }

    /// Reconstruct file-format reflog data from the table stack, oldest first.
    pub fn table_logs(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut logs = BTreeMap::<String, Vec<u8>>::new();
        if self.tables {
            for ((name, _), line) in self.stack(true)?.logs {
                logs.entry(name).or_default().extend(line);
            }
        }
        Ok(logs)
    }

    #[cfg(feature = "std")]
    pub(crate) fn append_table_log(&self, name: &str, line: &[u8]) -> Result<()> {
        let (fs, path) = self.table_root(name)?;
        reftable::Update::log(&*fs, self.algo, path, line)
    }

    #[cfg(feature = "std")]
    pub(crate) fn edit_table_log(
        &self,
        name: &str,
        expected: &[u8],
        entries: &[Option<&[u8]>],
        tip: Option<(ObjectId, Option<ObjectId>)>,
    ) -> Result<()> {
        let (fs, path) = self.table_root(name)?;
        reftable::Update::edit_log(&*fs, self.algo, path, expected, entries, tip)
    }

    /// The directory with the refs all worktrees share.
    fn common(&self) -> &V {
        self.common.as_ref().unwrap_or(&self.vfs)
    }

    /// Where the ref `name` lives: the directory, and its path in there.
    fn place<'a>(&self, name: &'a str) -> (&V, &'a str) {
        // The refs of another worktree. Naming a shared ref in this way is
        // possible too, and means just that ref.
        if let Some(rest) = name.strip_prefix("main-worktree/") {
            return (self.common(), rest);
        }
        if let Some(rest) = name
            .strip_prefix("worktrees/")
            .and_then(|r| r.split_once('/'))
            .map(|(_, rest)| rest)
        {
            let shared = !is_per_worktree_ref(rest);
            return (self.common(), if shared { rest } else { name });
        }
        if is_per_worktree_ref(name) {
            (&self.vfs, name)
        } else {
            (self.common(), name)
        }
    }

    /// Reads a single ref's value without following symrefs. Consults the loose
    /// file first, then `packed-refs`. Returns [`Error::NotFound`] if neither
    /// has it.
    pub fn lookup(&self, name: &str) -> Result<Reference> {
        let (vfs, path) = self.place(name);
        if self.tables && !matches!(path, "MERGE_HEAD" | "FETCH_HEAD") {
            let (vfs, path) = self.table_root(name)?;
            let missing = || Error::NotFound(ObjectKindHint::Reference(name.into()));
            if !vfs.exists("reftable/tables.list") {
                return Err(missing());
            }
            return reftable::lookup(&*vfs, self.algo, path)?.ok_or_else(missing);
        }
        // A directory is what refs `<name>/…` are in, or have left behind.
        if vfs.exists(path) && !matches!(vfs.metadata(path), Ok(crate::vfs::FileType::Dir)) {
            match vfs.read(path) {
                Ok(contents) => return Reference::parse(self.algo, &contents),
                Err(e) if vfs.exists(path) => return Err(e),
                // Just moved to `packed-refs`.
                Err(_) => {}
            }
        }
        for entry in self.packed()? {
            if entry.name == path {
                return Ok(Reference::Direct(entry.id));
            }
        }
        Err(Error::NotFound(ObjectKindHint::Reference(name.to_string())))
    }

    /// Resolves a ref all the way to an object id, following symbolic refs.
    pub fn resolve(&self, name: &str) -> Result<ObjectId> {
        let mut current = name.to_string();
        for _ in 0..MAX_SYMREF_DEPTH {
            match self.lookup(&current)? {
                Reference::Direct(id) => return Ok(id),
                Reference::Symbolic(target) => current = target,
            }
        }
        Err(Error::Reference(format!(
            "symref chain too deep starting at {name}"
        )))
    }

    /// The ref that `name` leads to: itself, unless it is a symbolic ref. That
    /// ref need not exist, as when `HEAD` is on a branch without any commits.
    pub fn follow(&self, name: &str) -> Result<String> {
        let mut current = name.to_string();
        for _ in 0..=MAX_SYMREF_DEPTH {
            match self.lookup(&current) {
                Ok(Reference::Symbolic(target)) => current = target,
                _ => return Ok(current),
            }
        }
        Err(Error::Reference(format!(
            "symref chain too deep starting at {name}"
        )))
    }

    /// Locks the ref `name`, to write `value` to it or, if there is none, to
    /// delete it. Nothing changes until the lock is told so, and dropping it
    /// releases the ref as it was.
    pub(crate) fn lock(&self, name: &str, value: Option<&Reference>) -> Result<RefLock<'_, V>> {
        if self.tables {
            return Err(Error::Unsupported(
                "loose ref lock on a reftable repository".into(),
            ));
        }
        if !is_valid_ref_name(name) {
            return Err(Error::Reference(format!("invalid ref name {name:?}")));
        }
        // A ref name can never end in `.lock` (see `is_valid_ref_name`), so the
        // lock never collides with a real ref.
        let (vfs, path) = self.place(name);
        let lock = format!("{path}.lock");
        let contents = value.map(Reference::to_file_contents).unwrap_or_default();
        take_lock(vfs, &lock, &contents, REF_LOCK_TIMEOUT).map_err(|_| locked_by_others(name))?;
        Ok(RefLock {
            store: self,
            name: name.to_string(),
            vfs,
            path: path.to_string(),
            lock,
            held: true,
        })
    }

    /// Writes a ref's value as a loose ref file (creating parent dirs). This
    /// does not update `packed-refs`; a loose ref shadows any packed entry of
    /// the same name, which is exactly git's precedence.
    ///
    /// A symbolic ref is not followed but replaced; see [`follow`](Self::follow).
    /// Whatever the ref was before is gone: use [`update_if`](Self::update_if)
    /// if the new value is based on an earlier one.
    pub fn update(&self, name: &str, value: &Reference) -> Result<()> {
        self.update_if(name, value, &Expected::Any)
    }

    /// [`update`](Self::update), provided that the ref is as `expected`, which is
    /// checked with the ref locked. Otherwise it fails with
    /// [`Error::Reference`], having changed nothing.
    pub fn update_if(&self, name: &str, value: &Reference, expected: &Expected) -> Result<()> {
        if self.tables {
            return self
                .prepare(&[RefEdit {
                    name: name.into(),
                    expected: expected.clone(),
                    change: RefChange::Set(value.clone()),
                }])?
                .commit();
        }
        let lock = self.lock(name, Some(value))?;
        lock.check(expected)?;
        lock.commit()
    }

    /// Deletes a ref, whether it is a loose one or in `packed-refs`, or both. If
    /// there is none, nothing happens. A symbolic ref is deleted itself, not
    /// what it leads to.
    pub fn delete(&self, name: &str) -> Result<()> {
        self.delete_if(name, &Expected::Any)
    }

    /// [`delete`](Self::delete), provided that the ref is as `expected`, which is
    /// checked with the ref locked. Otherwise it fails with
    /// [`Error::Reference`], having changed nothing.
    pub fn delete_if(&self, name: &str, expected: &Expected) -> Result<()> {
        if self.tables {
            return self
                .prepare(&[RefEdit {
                    name: name.into(),
                    expected: expected.clone(),
                    change: RefChange::Delete,
                }])?
                .commit();
        }
        let lock = self.lock(name, None)?;
        lock.check(expected)?;
        lock.delete()
    }

    /// Consolidate direct shared refs under packed-refs.lock. Unless `all` is
    /// set, include tags and refs that have already been packed. Loose copies
    /// are only removed after publication and a second check under the ref lock.
    pub fn pack_refs(
        &self,
        odb: &impl crate::odb::ObjectDatabase,
        all: bool,
        prune: bool,
    ) -> Result<usize> {
        if self.tables {
            let mut count = reftable::Update::compact(self.common(), self.algo)?;
            if self.common.is_some() && self.vfs.exists("reftable/tables.list") {
                count += reftable::Update::compact(&self.vfs, self.algo)?;
            }
            return Ok(count);
        }
        let fs = self.common();
        take_lock(fs, "packed-refs.lock", b"", PACKED_REFS_TIMEOUT)
            .map_err(|_| locked_by_others("packed-refs"))?;
        let publish = || -> Result<Vec<(String, ObjectId)>> {
            let mut refs = BTreeMap::new();
            if fs.exists("packed-refs") {
                let data = fs.read("packed-refs")?;
                let entries = parse_packed_refs(self.algo, &data)?;
                // Parsing for lookup tolerates names we don't understand.
                // Rewriting such a file could silently discard them.
                let lines = data
                    .split(|b| *b == b'\n')
                    .filter(|l| !l.is_empty() && !matches!(l[0], b'#' | b'^'))
                    .count();
                for entry in entries {
                    refs.insert(entry.name, (entry.id, entry.peeled));
                }
                if refs.len() != lines {
                    return Err(Error::Reference(
                        "cannot rewrite malformed packed-refs".into(),
                    ));
                }
            }
            let mut loose = BTreeMap::new();
            self.collect_loose("refs", &mut loose)?;
            let mut included = Vec::new();
            for (name, id) in loose {
                if is_per_worktree_ref(&name)
                    || !(all || name.starts_with("refs/tags/") || refs.contains_key(&name))
                {
                    continue;
                }
                if self.lookup(&name)? != Reference::Direct(id) {
                    continue;
                }
                refs.insert(name.clone(), (id, peel_ref(odb, id)?));
                included.push((name, id));
            }
            if !included.is_empty() {
                let mut packed = String::from("# pack-refs with: sorted \n");
                for (name, (id, peeled)) in refs {
                    packed.push_str(&format!("{id} {name}\n"));
                    if let Some(target) = peeled {
                        packed.push_str(&format!("^{target}\n"));
                    }
                }
                fs.write("packed-refs", packed.as_bytes())?;
            }
            if prune {
                for (name, id) in &included {
                    if let Ok(lock) = self.lock(name, None)
                        && lock.check(&Expected::from(*id)).is_ok()
                    {
                        lock.delete_loose()?;
                    }
                }
            }
            Ok(included)
        };
        let result = publish();
        let _ = fs.remove_file("packed-refs.lock");
        let included = result?;
        Ok(included.len())
    }

    /// Reads and parses `packed-refs` (empty if the file is absent).
    pub fn packed(&self) -> Result<Vec<PackedRef>> {
        let common = self.common();
        if !common.exists("packed-refs") {
            return Ok(Vec::new());
        }
        let contents = common.read("packed-refs")?;
        parse_packed_refs(self.algo, &contents)
    }

    /// Read just the replacement namespace without traversing branches and tags.
    #[cfg(feature = "std")]
    pub(crate) fn replace_refs(&self) -> Result<BTreeMap<String, ObjectId>> {
        if self.tables {
            return Ok(self
                .list()?
                .into_iter()
                .filter(|(k, _)| k.starts_with("refs/replace/"))
                .collect());
        }
        let mut refs = BTreeMap::new();
        let common = self.common();
        if common.exists("packed-refs") {
            let data = common.read("packed-refs")?;
            for line in data.split(|&c| c == b'\n') {
                if let Some(name) = line.get(self.algo.hex_len() + 1..)
                    && name.starts_with(b"refs/replace/")
                {
                    for entry in parse_packed_refs(self.algo, line)? {
                        refs.insert(entry.name, entry.id);
                    }
                }
            }
        }
        self.collect_loose("refs/replace", &mut refs)?;
        Ok(refs)
    }

    /// Lists all refs (loose and packed) under `refs/`, resolved to ids,
    /// as a name→id map. Loose refs win over packed on conflict. Of the refs
    /// that are not shared, these are the ones of this worktree.
    pub fn list(&self) -> Result<BTreeMap<String, ObjectId>> {
        if self.tables {
            return Ok(self.stack(false)?.resolved());
        }
        let mut map = BTreeMap::new();
        for entry in self.packed()? {
            map.insert(entry.name, entry.id);
        }
        self.collect_loose("refs", &mut map)?;
        if self.common.is_some() {
            for dir in PER_WORKTREE_DIRS {
                self.collect_loose(dir, &mut map)?;
            }
        }
        Ok(map)
    }

    fn collect_loose(&self, dir: &str, map: &mut BTreeMap<String, ObjectId>) -> Result<()> {
        let (vfs, _) = self.place(dir);
        if !vfs.exists(dir) {
            return Ok(());
        }
        for entry in vfs.read_dir(dir)? {
            let child = format!("{dir}/{}", entry.name);
            // In the common directory these are the main worktree's.
            if dir == "refs" && self.common.is_some() && is_per_worktree_ref(&child) {
                continue;
            }
            match entry.file_type {
                // It may have been removed since, along with its last ref.
                crate::vfs::FileType::Dir if !vfs.exists(&child) => {}
                crate::vfs::FileType::Dir => self.collect_loose(&child, map)?,
                // A lock, or a file about to be renamed, is not a ref.
                _ if !is_valid_ref_name(&child) => {}
                _ => {
                    if let Ok(id) = self.resolve(&child) {
                        map.insert(child, id);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_of_a_worktree_and_shared_ones() {
        for own in [
            "HEAD",
            "ORIG_HEAD",
            "refs/bisect/bad",
            "refs/worktree/x",
            "refs/rewritten",
        ] {
            assert!(is_per_worktree_ref(own), "{own}");
        }
        for shared in ["refs", "refs/heads/x", "refs/bisected", "refs/stash"] {
            assert!(!is_per_worktree_ref(shared), "{shared}");
        }
    }

    #[test]
    fn valid_names() {
        assert!(is_valid_ref_name("refs/heads/main"));
        assert!(is_valid_ref_name("refs/tags/v1.0.0"));
        assert!(!is_valid_ref_name("refs/heads/"));
        assert!(!is_valid_ref_name("refs//heads"));
        assert!(!is_valid_ref_name("refs/heads/..hidden"));
        assert!(!is_valid_ref_name("refs/heads/foo.lock"));
        assert!(!is_valid_ref_name("refs/heads/a b"));
        assert!(!is_valid_ref_name("@"));
    }

    #[test]
    fn parse_symbolic_head() {
        let r = Reference::parse(HashAlgo::Sha1, b"ref: refs/heads/main\n").unwrap();
        assert_eq!(r, Reference::Symbolic("refs/heads/main".to_string()));
        assert_eq!(r.to_file_contents(), b"ref: refs/heads/main\n");
    }

    #[test]
    fn parse_direct() {
        let hex = "ce013625030ba8dba906f756967f9e9ca394464a";
        let r = Reference::parse(HashAlgo::Sha1, format!("{hex}\n").as_bytes()).unwrap();
        match r {
            Reference::Direct(id) => assert_eq!(id.to_hex(), hex),
            _ => panic!("expected direct"),
        }
    }

    #[test]
    fn packed_refs_lines_are_removed_with_their_peeled_tag() {
        let packed = b"# pack-refs with: x \n1 refs/heads/a\n2 refs/tags/t\n^3\n4 refs/tags/tt\n";
        assert_eq!(
            without_packed_ref(packed, "refs/tags/t").unwrap(),
            b"# pack-refs with: x \n1 refs/heads/a\n4 refs/tags/tt\n"
        );
        assert_eq!(without_packed_ref(packed, "refs/tags"), None);
        assert_eq!(without_packed_ref(packed, "pack-refs with: x"), None);
    }

    #[cfg(feature = "std")]
    mod on_disk {
        use super::*;
        use crate::vfs::StdFs;
        use std::path::PathBuf;

        fn scratch(name: &str) -> PathBuf {
            let name = format!("puregit-refs-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("refs/heads")).unwrap();
            dir
        }

        fn id(n: u32) -> ObjectId {
            ObjectId::from_hex(HashAlgo::Sha1, &format!("{n:040x}")).unwrap()
        }

        fn store(dir: &std::path::Path) -> RefStore<StdFs> {
            RefStore::new(StdFs::new(dir), HashAlgo::Sha1)
        }

        #[test]
        fn compare_and_swap() {
            let dir = scratch("cas");
            let refs = store(&dir);
            let name = "refs/heads/a/b";
            let set =
                |n, expected: Expected| refs.update_if(name, &Reference::Direct(id(n)), &expected);
            assert!(set(1, id(9).into()).is_err());
            assert!(!dir.join("refs/heads/a").exists(), "left a directory");
            set(1, Expected::Missing).unwrap();
            assert!(set(2, Expected::Missing).is_err());
            assert!(set(2, id(3).into()).is_err());
            set(2, id(1).into()).unwrap();

            // It counts the same if it is a packed one.
            std::fs::remove_file(dir.join(name)).unwrap();
            let packed = format!("# x\n{} {name}\n{} refs/heads/z\n", id(2), id(5));
            std::fs::write(dir.join("packed-refs"), packed).unwrap();
            assert!(set(3, Expected::Missing).is_err());
            set(3, id(2).into()).unwrap();
            assert!(refs.delete_if(name, &id(2).into()).is_err());
            refs.delete_if(name, &id(3).into()).unwrap();
            assert!(matches!(refs.lookup(name), Err(Error::NotFound(_))));
            assert_eq!(refs.resolve("refs/heads/z").unwrap(), id(5));
            assert!(refs.delete_if(name, &id(3).into()).is_err());
            refs.delete(name).unwrap();

            // `a` can now take the place of `a/b`, even if the directory stays.
            std::fs::create_dir_all(dir.join("refs/heads/a/b/c")).unwrap();
            assert!(matches!(
                refs.lookup("refs/heads/a"),
                Err(Error::NotFound(_))
            ));
            let value = Reference::Direct(id(4));
            refs.update_if("refs/heads/a", &value, &Expected::Missing)
                .unwrap();

            // A symbolic ref is a value of its own.
            let head = Reference::Symbolic("refs/heads/a".into());
            refs.update("HEAD", &head).unwrap();
            assert!(refs.update_if("HEAD", &value, &id(4).into()).is_err());
            assert_eq!(refs.follow("HEAD").unwrap(), "refs/heads/a");
            refs.update_if("HEAD", &value, &Expected::Value(head))
                .unwrap();

            // Nobody writes what somebody else has locked, and a lock is not
            // taken for a ref.
            std::fs::write(dir.join("refs/heads/a.lock"), format!("{}\n", id(7))).unwrap();
            assert!(refs.update("refs/heads/a", &value).is_err());
            assert!(refs.delete("refs/heads/a").is_err());
            assert_eq!(refs.list().unwrap().len(), 2);
            std::fs::remove_file(dir.join("refs/heads/a.lock")).unwrap();
            std::fs::write(dir.join("packed-refs.lock"), "").unwrap();
            assert!(refs.delete("refs/heads/a").is_err());
            assert_eq!(refs.resolve("refs/heads/a").unwrap(), id(4));
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_linked_worktree_locks_in_the_right_place() {
            let dir = scratch("linked");
            let own = dir.join("worktrees/w");
            std::fs::create_dir_all(&own).unwrap();
            let (own_fs, common) = (StdFs::new(&own), StdFs::new(&dir));
            let refs = RefStore::with_common(own_fs, common, HashAlgo::Sha1);
            let value = Reference::Direct(id(1));
            // The lock of the main worktree's `HEAD` is not in the way, that of
            // a branch is.
            std::fs::write(dir.join("HEAD.lock"), "").unwrap();
            refs.update("HEAD", &value).unwrap();
            assert!(own.join("HEAD").exists() && !dir.join("HEAD").exists());
            std::fs::write(dir.join("refs/heads/a.lock"), "").unwrap();
            assert!(refs.update("refs/heads/a", &value).is_err());
            // Its own refs are deleted without regard to `packed-refs`.
            std::fs::write(dir.join("packed-refs.lock"), "").unwrap();
            refs.update("refs/bisect/bad", &value).unwrap();
            refs.delete("refs/bisect/bad").unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        }

        /// Threads that each count a ref up. If one overwrote the step of
        /// another, the result would fall short.
        #[test]
        fn no_update_is_lost() {
            let dir = scratch("count");
            let name = "refs/heads/dir/count";
            store(&dir).update(name, &Reference::Direct(id(1))).unwrap();
            let steps: u32 = std::thread::scope(|scope| {
                let count = |n: u32| {
                    let refs = store(&dir);
                    move || {
                        let mut steps = 0;
                        for _ in 0..50 {
                            let old = refs.resolve(name).unwrap();
                            let next = u32::from_str_radix(&old.to_hex()[32..], 16).unwrap() + 1;
                            let new = Reference::Direct(id(next));
                            steps += refs.update_if(name, &new, &old.into()).is_ok() as u32;
                            // Others come and go next to it.
                            let other = format!("refs/heads/dir/{n}/x");
                            let _ = refs.update(&other, &new);
                            let _ = refs.delete(&other);
                        }
                        steps
                    }
                };
                let threads: Vec<_> = (0..4).map(|n| scope.spawn(count(n))).collect();
                threads.into_iter().map(|t| t.join().unwrap()).sum()
            });
            assert!(steps > 0);
            assert_eq!(store(&dir).resolve(name).unwrap(), id(1 + steps));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn packed_refs_skips_invalid_names() {
        let good = "1111111111111111111111111111111111111111";
        let bad = "2222222222222222222222222222222222222222";
        let evil_peel = "3333333333333333333333333333333333333333";
        // A valid ref, then an invalid one (`..` component) with a dangling
        // peel line that must be dropped with it — not attached to the good ref.
        let contents = format!(
            "# pack-refs with: peeled\n\
             {good} refs/heads/main\n\
             {bad} refs/heads/../../etc/evil\n\
             ^{evil_peel}\n"
        );
        let parsed = parse_packed_refs(HashAlgo::Sha1, contents.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "refs/heads/main");
        // The dropped peel was not mis-attached to the surviving ref.
        assert!(parsed[0].peeled.is_none());
    }

    #[test]
    fn packed_refs_with_peel() {
        let hex_tag = "1111111111111111111111111111111111111111";
        let hex_commit = "2222222222222222222222222222222222222222";
        let contents = format!(
            "# pack-refs with: peeled fully-peeled sorted\n{hex_tag} refs/tags/v1\n^{hex_commit}\n"
        );
        let parsed = parse_packed_refs(HashAlgo::Sha1, contents.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "refs/tags/v1");
        assert_eq!(parsed[0].peeled.as_ref().unwrap().to_hex(), hex_commit);
    }
}
