//! Race-free access to the working tree.
//!
//! Every path puregit reads or writes in a work tree comes, one way or
//! another, from data it does not control: tree entries from a remote, index
//! entries, user pathspecs. Joining such a path onto the work-tree root and
//! handing it to `std::fs` checks one file and uses another if anything on
//! the way is swapped for a symbolic link in between — the
//! CVE-2021-21300 / "write through a symlinked directory" class of bug.
//!
//! [`WorkDir`] closes that gap with [`toctou`] (built on our `oscall` OS
//! layer): the work-tree root is held open as a directory handle, and every
//! path is looked up **beneath** it with symbolic links **refused** at every
//! component. A lookup that would cross a link, or leave the root, fails
//! instead of being followed. A symbolic link stored *in* the work tree (a
//! tracked symlink) is still read and written as a link — the last component
//! is acted on itself, never through.
//!
//! Paths are repository-relative byte strings with `/` separators, exactly as
//! the index and trees store them. Reads that find nothing return `Ok(None)`
//! (or `false`) rather than an error, since "the file is gone" is ordinary
//! work-tree state.

use alloc::vec::Vec;
use std::path::Path;

use toctou::oscall::ErrorKind;
use toctou::oscall::fs::FileType;
use toctou::{Dir, OpenOptions, Resolve, Symlinks};

use crate::error::{Error, Result};
use crate::object::tree::FileMode;

/// A working tree, held open for race-free access: see the [module
/// docs](self).
pub struct WorkDir {
    root: Dir,
    symlinks: bool,
    /// The root's path for describing links and, on Windows, reopening
    /// a relocated directory after checking its identity.
    root_path: std::path::PathBuf,
}

/// What [`WorkDir::read`] found at a path: a regular file or a symbolic link.
#[derive(Debug)]
pub struct WorkEntry {
    /// [`FileMode::Regular`], [`FileMode::Executable`] or
    /// [`FileMode::Symlink`].
    pub mode: FileMode,
    /// The file's content, or the link's target bytes (with `/` separators).
    pub content: Vec<u8>,
    /// The entry's metadata, for the index stat cache: taken from the open
    /// file itself, so it describes exactly what was read (for a link, the
    /// link, not its target).
    pub metadata: std::fs::Metadata,
}

/// Result of a conditional worktree read.
#[allow(
    clippy::large_enum_variant,
    reason = "temporary return value, avoid a heap allocation per file"
)]
pub(crate) enum WorkRead {
    /// The inspection callback handled this path. Skip the buffered read.
    Handled,
    /// Contents were checked directly on the open handle.
    Compared {
        matches: bool,
        metadata: std::fs::Metadata,
    },
    Entry(WorkEntry),
    Missing,
}

impl core::fmt::Debug for WorkDir {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WorkDir").finish_non_exhaustive()
    }
}

/// The lookup policy for every work-tree path: beneath the root, no links.
const POLICY: Resolve = Resolve::new().symlinks(Symlinks::Deny);

impl WorkDir {
    /// Opens the work tree rooted at `root` (the root path itself is trusted,
    /// as any ordinary open is; only what lies beneath it is confined).
    pub fn open(root: &Path) -> Result<Self> {
        Ok(WorkDir {
            root: Dir::open(root).map_err(fs_err)?.with_resolve(POLICY),
            root_path: root.to_path_buf(),
            symlinks: cfg!(unix),
        })
    }

    /// Configure how links are written, as with Git's `core.symlinks`.
    /// Real links require suitable privileges or Developer Mode on Windows.
    /// Reading an existing link always returns its target bytes.
    pub fn with_symlinks(mut self, enabled: bool) -> Self {
        self.symlinks = enabled && cfg!(any(unix, windows));
        self
    }

    /// Hold a directory beneath this worktree open with the same restrictions.
    /// The lookup rejects symlinks in every component.
    pub fn subdir(&self, rel: &[u8]) -> Result<Self> {
        let rel = check_rel(rel)?;
        Ok(Self {
            root: self
                .root
                .open_dir(rel)
                .map_err(fs_err)?
                .with_resolve(POLICY),
            symlinks: self.symlinks,
            root_path: self.root_path.join(crate::discovery::path_from_bytes(rel)),
        })
    }

    #[cfg(not(windows))]
    pub(crate) fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            root: self.root.try_clone().map_err(fs_err)?,
            symlinks: self.symlinks,
            root_path: self.root_path.clone(),
        })
    }

    #[cfg(windows)]
    pub(crate) fn relocation_path(&self) -> &Path {
        &self.root_path
    }

    /// The root directory handle (lookups under the work-tree policy), for
    /// callers that walk the tree themselves.
    pub fn root(&self) -> &Dir {
        &self.root
    }

    /// The kind of what `rel` names, without following a link; `None` if
    /// nothing is there (or a parent is missing, not a directory, or a link).
    pub fn kind(&self, rel: &[u8]) -> Result<Option<FileType>> {
        let rel = check_rel(rel)?;
        match self.root.symlink_metadata(rel) {
            Ok(m) => Ok(Some(m.file_type())),
            Err(e) if absent(&e) => Ok(None),
            Err(e) => Err(fs_err(e)),
        }
    }

    /// Reads the regular file or symbolic link at `rel` the way git stages
    /// it: a link yields its target, a file its content and executable bit.
    /// `None` if nothing is there or it is something else (a directory, a
    /// FIFO, ...), or if a parent directory is a link.
    pub fn read(&self, rel: &[u8]) -> Result<Option<WorkEntry>> {
        Ok(match self.read_unless(rel, |_| false)? {
            WorkRead::Entry(entry) => Some(entry),
            _ => None,
        })
    }

    /// Check the open handle before reading a regular file. If the metadata
    /// is insufficient, read from that same handle without another lookup.
    pub(crate) fn read_unless(
        &self,
        rel: &[u8],
        unchanged: impl FnOnce(&std::fs::Metadata) -> bool,
    ) -> Result<WorkRead> {
        self.read_inspecting(rel, |_, meta| {
            Ok(unchanged(meta).then_some(WorkRead::Handled))
        })
    }

    /// Decide on an open regular file before allocating a full buffer.
    /// On None the callback leaves the handle at its original position.
    pub(crate) fn read_inspecting(
        &self,
        rel: &[u8],
        inspect: impl FnOnce(&mut std::fs::File, &std::fs::Metadata) -> Result<Option<WorkRead>>,
    ) -> Result<WorkRead> {
        let rel = check_rel(rel)?;
        let meta = match self.root.symlink_metadata(rel) {
            Ok(m) => m,
            Err(e) if absent(&e) => return Ok(WorkRead::Missing),
            Err(e) => return Err(fs_err(e)),
        };
        match meta.file_type() {
            FileType::Symlink => {
                let target = match self.root.read_link(rel) {
                    Ok(t) => t,
                    Err(e) if absent(&e) => return Ok(WorkRead::Missing),
                    Err(e) => return Err(fs_err(e)),
                };
                // A link's metadata cannot come from an open handle on every
                // system; describe it by path, not following it. It only
                // feeds the stat cache, so a race here costs a re-hash.
                let metadata = std::fs::symlink_metadata(self.path_for_stat(rel)?)?;
                Ok(WorkRead::Entry(WorkEntry {
                    mode: FileMode::Symlink,
                    content: link_target_from_raw(target),
                    metadata,
                }))
            }
            FileType::File => {
                let Some((mut file, metadata)) = self.open_regular(rel)? else {
                    return Ok(WorkRead::Missing);
                };
                if let Some(result) = inspect(&mut file, &metadata)? {
                    return Ok(result);
                }
                let mut content = Vec::with_capacity(metadata.len() as usize);
                std::io::Read::read_to_end(&mut file, &mut content)?;
                Ok(WorkRead::Entry(WorkEntry {
                    mode: crate::worktree::file_mode_of(&metadata),
                    content,
                    metadata,
                }))
            }
            _ => Ok(WorkRead::Missing),
        }
    }

    /// Reads the regular file at `rel` (a `.gitattributes`, an LFS pointer
    /// file, ...). `None` if it is missing or not a regular file — a link is
    /// not followed.
    pub fn read_file(&self, rel: &[u8]) -> Result<Option<Vec<u8>>> {
        let rel = check_rel(rel)?;
        let Some((mut file, _)) = self.open_regular(rel)? else {
            return Ok(None);
        };
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut content)?;
        Ok(Some(content))
    }

    /// Open a regular file for sequential reading. Refuse links and
    /// anything other than a regular file.
    pub fn open_file(&self, rel: &[u8]) -> Result<std::fs::File> {
        self.open_regular(check_rel(rel)?)?
            .map(|(file, _)| file)
            .ok_or_else(|| Error::Io("not a regular file".into()))
    }

    /// Change write access to a single regular file on its open handle.
    /// Never change a shared inode or follow links out of the checkout.
    #[cfg(unix)]
    pub(crate) fn set_owner_writable(&self, rel: &[u8], writable: bool) -> Result<()> {
        use toctou::oscall::fs::{Permissions, handle_metadata, set_handle_permissions};
        let handle = match self.root.open_file(check_rel(rel)?) {
            Ok(handle) => handle,
            Err(e) if absent(&e) => return Ok(()),
            Err(e) => return Err(fs_err(e)),
        };
        let io = |e| Error::Io(alloc::format!("{e}"));
        let meta = handle_metadata(&handle).map_err(io)?;
        if !meta.is_file() || meta.links() != 1 {
            return Err(Error::Io("expected a regular file with one link".into()));
        }
        let old = meta.permissions().mode();
        let mode = if writable { old | 0o200 } else { old & !0o222 };
        if mode != old {
            set_handle_permissions(&handle, Permissions::from_mode(mode)).map_err(io)?;
        }
        Ok(())
    }

    /// Stat a regular file through an open handle without following links.
    pub fn file_metadata(&self, rel: &[u8]) -> Result<Option<std::fs::Metadata>> {
        Ok(self.open_regular(check_rel(rel)?)?.map(|(_, meta)| meta))
    }

    /// Stream a regular file into a new file under another open root.
    /// Refuse symbolic links, special files and existing destinations. Parent
    /// directories at the destination must already exist.
    pub fn copy_new(&self, rel: &[u8], dest: &WorkDir) -> Result<u64> {
        let rel = check_rel(rel)?;
        let (mut source, _) = self
            .open_regular(rel)?
            .ok_or_else(|| Error::Io("not a regular file".into()))?;
        let opts = OpenOptions::new().write(true).create_new(true).mode(0o666);
        let handle = dest.root.open_with(rel, &opts).map_err(fs_err)?;
        Ok(std::io::copy(&mut source, &mut to_std_file(handle))?)
    }

    /// Opens the regular file `rel` for reading, refusing a link at any
    /// component and anything that is not a regular file once opened.
    fn open_regular(&self, rel: &[u8]) -> Result<Option<(std::fs::File, std::fs::Metadata)>> {
        let handle = match self.root.open_file(rel) {
            Ok(h) => h,
            Err(e) if absent(&e) => return Ok(None),
            Err(e) => return Err(fs_err(e)),
        };
        let file = to_std_file(handle);
        // Check what was opened, not what the path named a moment ago.
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Ok(None);
        }
        Ok(Some((file, metadata)))
    }

    /// Create a new directory, failing if any entry already occupies its name.
    pub fn create_dir(&self, rel: &[u8]) -> Result<()> {
        self.root.create_dir(check_rel(rel)?, 0o777).map_err(fs_err)
    }

    /// Create an exclusive directory with owner-only permissions on Unix.
    pub fn create_private_dir(&self, rel: &[u8]) -> Result<()> {
        self.root.create_dir(check_rel(rel)?, 0o700).map_err(fs_err)
    }

    /// Creates the directory `rel` and any missing parents. An existing
    /// directory is fine; a link, or a file, in the way is an error.
    pub fn create_dir_all(&self, rel: &[u8]) -> Result<()> {
        let rel = check_rel_allow_empty(rel)?;
        let mut prefix: Vec<u8> = Vec::new();
        for comp in rel.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            prefix.extend_from_slice(comp);
            match self.root.create_dir(&prefix[..], 0o777) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    match self.root.symlink_metadata(&prefix[..]) {
                        Ok(m) if m.is_dir() => {}
                        Ok(_) => {
                            return Err(Error::Unsupported(alloc::format!(
                                "work tree: {:?} is in the way of a directory",
                                alloc::string::String::from_utf8_lossy(&prefix)
                            )));
                        }
                        Err(e) => return Err(fs_err(e)),
                    }
                }
                Err(e) => return Err(fs_err(e)),
            }
        }
        Ok(())
    }

    /// Writes a regular file at `rel` with `content`, creating missing
    /// parent directories. Whatever non-directory was there (a file, or a
    /// link — which is removed, never written through) is replaced; the new
    /// file is created exclusively, so a link planted meanwhile makes the
    /// write fail rather than land elsewhere. `exec` sets the executable bits
    /// (`0777` less the umask, else `0666` less the umask), as git does.
    pub fn write_file(&self, rel: &[u8], content: &[u8], exec: bool) -> Result<()> {
        self.write_open(rel, content, exec).map(drop)
    }

    /// Write a sibling lock file exclusively, then rename it into place.
    /// An existing lock is left alone. The old file remains intact if the
    /// write fails. Parent directories must already exist.
    pub fn write_atomic(&self, rel: &[u8], content: &[u8], mode: u32) -> Result<()> {
        self.write_atomic_with(rel, mode, |file| {
            Ok(std::io::Write::write_all(file, content)?)
        })
    }

    /// Stream into a new sibling lockfile. Install it only when the callback
    /// and final rename both succeed.
    pub fn write_atomic_with(
        &self,
        rel: &[u8],
        mode: u32,
        write: impl FnOnce(&mut std::fs::File) -> Result<()>,
    ) -> Result<()> {
        self.write_atomic_checked(rel, mode, |file| write(file).map(Some))
            .map(drop)
    }

    /// The callback may abandon a staged write after checking its preimage.
    /// Return metadata or another value only if the rename succeeds.
    pub(crate) fn write_atomic_checked<T>(
        &self,
        rel: &[u8],
        mode: u32,
        write: impl FnOnce(&mut std::fs::File) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let rel = check_rel(rel)?;
        let lock = [rel, b".lock"].concat();
        let options = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode & 0o777);
        let mut file = to_std_file(self.root.open_with(&lock[..], &options).map_err(fs_err)?);
        let result = write(&mut file);
        drop(file);
        let result = result.and_then(|value| {
            if value.is_some() {
                self.root
                    .rename(&lock[..], &self.root, rel)
                    .map_err(fs_err)?;
            }
            Ok(value)
        });
        if !matches!(result, Ok(Some(_))) {
            let _ = self.root.remove_file(&lock[..]);
        }
        result
    }

    /// Keep the new file open so checkout can collect its stat data without
    /// resolving the path again.
    pub(crate) fn write_open(
        &self,
        rel: &[u8],
        content: &[u8],
        exec: bool,
    ) -> Result<std::fs::File> {
        let rel = check_rel(rel)?;
        self.prepare_leaf(rel)?;
        self.create_new(rel, content, exec)
    }

    /// Exclusively create a temporary file with owner-only Unix permissions.
    /// As with [`Self::create_new`], no component may be a symlink.
    pub fn create_private(&self, rel: &[u8]) -> Result<std::fs::File> {
        let handle = self
            .root
            .open_with(
                check_rel(rel)?,
                &OpenOptions::new().write(true).create_new(true).mode(0o600),
            )
            .map_err(fs_err)?;
        Ok(to_std_file(handle))
    }

    /// Create a regular file without replacing an existing entry. Parent
    /// directories must already exist. No component may be a symlink.
    pub fn create_new(&self, rel: &[u8], content: &[u8], exec: bool) -> Result<std::fs::File> {
        self.create_mode(check_rel(rel)?, content, if exec { 0o777 } else { 0o666 })
    }

    pub(crate) fn write_readonly(
        &self,
        rel: &[u8],
        content: &[u8],
        exec: bool,
    ) -> Result<std::fs::File> {
        let rel = check_rel(rel)?;
        self.prepare_leaf(rel)?;
        self.create_mode(rel, content, if exec { 0o555 } else { 0o444 })
    }

    fn create_mode(&self, rel: &[u8], content: &[u8], mode: u32) -> Result<std::fs::File> {
        let handle = self
            .root
            .open_with(
                rel,
                &OpenOptions::new().write(true).create_new(true).mode(mode),
            )
            .map_err(fs_err)?;
        let mut file = to_std_file(handle);
        std::io::Write::write_all(&mut file, content)?;
        Ok(file)
    }

    /// Create or replace a link, or a regular file holding its target
    /// when link creation is disabled. Prepare the new link first so a
    /// permission failure cannot remove the old file.
    pub fn write_symlink(&self, rel: &[u8], target: &[u8]) -> Result<()> {
        if !self.symlinks {
            return self.write_file(rel, target, false);
        }
        let rel = check_rel(rel)?;
        if let Some(at) = rel.iter().rposition(|&b| b == b'/') {
            self.create_dir_all(&rel[..at])?;
        }
        if self.kind(rel)?.is_none() {
            self.create_symlink(rel, target)
        } else {
            self.write_symlink_atomic(rel, target)
        }
    }

    /// Create a symlink without replacing an existing entry.
    pub fn create_symlink(&self, rel: &[u8], target: &[u8]) -> Result<()> {
        if !self.symlinks {
            return self.create_new(rel, target, false).map(drop);
        }
        #[cfg(windows)]
        let target = &target
            .iter()
            .map(|&b| if b == b'/' { b'\\' } else { b })
            .collect::<Vec<_>>()[..];
        self.root.symlink(target, check_rel(rel)?).map_err(fs_err)
    }

    /// Install a symlink via an exclusive sibling lock so failure to create
    /// the new link preserves the original file. The parent must exist.
    pub fn write_symlink_atomic(&self, rel: &[u8], target: &[u8]) -> Result<()> {
        if !self.symlinks {
            return self.write_atomic(rel, target, 0o666);
        }
        let rel = check_rel(rel)?;
        let lock = [rel, b".lock"].concat();
        self.create_symlink(&lock, target)?;
        if let Err(e) = self.root.rename(&lock[..], &self.root, rel) {
            let _ = self.root.remove_file(&lock[..]);
            return Err(fs_err(e));
        }
        Ok(())
    }

    /// Makes `rel` ready to be created: its parents exist (as real
    /// directories), and any non-directory at `rel` itself is removed.
    fn prepare_leaf(&self, rel: &[u8]) -> Result<()> {
        if let Some(at) = rel.iter().rposition(|&b| b == b'/') {
            self.create_dir_all(&rel[..at])?;
        }
        match self.kind(rel)? {
            None => Ok(()),
            Some(FileType::Directory) => Err(Error::Unsupported(alloc::format!(
                "work tree: a directory is in the way of {:?}",
                alloc::string::String::from_utf8_lossy(rel)
            ))),
            Some(_) => {
                self.remove_file(rel)?;
                Ok(())
            }
        }
    }

    /// Removes the file (or link — the link itself) at `rel`. Returns
    /// whether something was removed; a missing path is not an error.
    pub fn remove_file(&self, rel: &[u8]) -> Result<bool> {
        let rel = check_rel(rel)?;
        match self.root.remove_file(rel) {
            Ok(()) => Ok(true),
            Err(e) if absent(&e) => Ok(false),
            Err(e) => Err(fs_err(e)),
        }
    }

    /// Removes the now-empty parent directories of `rel`, innermost first,
    /// stopping at the first that is not empty (or at the root), as git does
    /// after deleting a file.
    pub fn remove_empty_parents(&self, rel: &[u8]) {
        let mut cur = rel;
        while let Some(at) = cur.iter().rposition(|&b| b == b'/') {
            cur = &cur[..at];
            if cur.is_empty() || self.root.remove_dir(cur).is_err() {
                break;
            }
        }
    }

    /// Removes the directory `rel` if it is empty. Returns whether it is gone:
    /// `false` if it has content, or is not a directory.
    pub fn remove_empty_dir(&self, rel: &[u8]) -> Result<bool> {
        let rel = check_rel(rel)?;
        match self.kind(rel)? {
            None => Ok(true),
            Some(FileType::Directory) => Ok(self.root.remove_dir(rel).is_ok()),
            Some(_) => Ok(false),
        }
    }

    /// Lists the directory `rel` (name and kind of each entry, unordered). A
    /// missing directory, or one behind a link, lists as empty.
    pub fn list_dir(&self, rel: &[u8]) -> Result<Vec<(Vec<u8>, FileType)>> {
        let rel = check_rel(rel)?;
        match self.root.open_dir(rel) {
            Ok(dir) => list_open_dir(&dir),
            Err(e) if absent(&e) => Ok(Vec::new()),
            Err(e) => Err(fs_err(e)),
        }
    }

    /// Lists the work-tree root, which has no path of its own, as
    /// [`WorkDir::list_dir`] does the directories beneath it.
    pub fn list_root(&self) -> Result<Vec<(Vec<u8>, FileType)>> {
        list_open_dir(&self.root)
    }

    /// Removes the directory `rel` with everything in it. Each directory is
    /// held open while it is emptied, and links are removed, never followed, so
    /// a directory swapped for a link meanwhile cannot redirect the removal
    /// outside the work tree. A missing directory is not an error.
    pub fn remove_dir_all(&self, rel: &[u8]) -> Result<()> {
        let rel = check_rel(rel)?;
        match self.root.open_dir(rel) {
            Ok(dir) => empty_open_dir(&dir)?,
            Err(e) if absent(&e) => return Ok(()),
            Err(e) => return Err(fs_err(e)),
        }
        self.root.remove_dir(rel).map_err(fs_err)
    }

    /// Like [`WorkDir::remove_empty_parents`], but never removes the directory
    /// `keep` or one containing it (`keep` may end in `/`): git leaves the
    /// directory a command was run from in place, even when it empties it.
    pub fn remove_empty_parents_except(&self, rel: &[u8], keep: &[u8]) {
        let mut cur = rel;
        while let Some(at) = cur.iter().rposition(|&b| b == b'/') {
            cur = &cur[..at];
            let kept = keep
                .strip_prefix(cur)
                .is_some_and(|rest| rest.is_empty() || rest[0] == b'/');
            if cur.is_empty() || kept || self.root.remove_dir(cur).is_err() {
                break;
            }
        }
    }

    /// Renames `from` to `to` within the work tree, creating `to`'s missing
    /// parent directories. Neither path may cross a link.
    pub fn rename(&self, from: &[u8], to: &[u8]) -> Result<()> {
        let from = check_rel(from)?;
        let to = check_rel(to)?;
        if let Some(at) = to.iter().rposition(|&b| b == b'/') {
            self.create_dir_all(&to[..at])?;
        }
        self.root.rename(from, &self.root, to).map_err(fs_err)
    }

    /// A path for a by-name `lstat` that only feeds the stat cache (link
    /// metadata). `rel` was validated (no `..`, not absolute) and was just
    /// resolved beneath the root without crossing a link.
    fn path_for_stat(&self, rel: &[u8]) -> Result<std::path::PathBuf> {
        #[cfg(unix)]
        let rel = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::OsStr::from_bytes(rel)
        };
        #[cfg(not(unix))]
        let rel = core::str::from_utf8(rel)
            .map_err(|_| Error::Unsupported("work tree: non-utf8 path".into()))?;
        Ok(self.root_path.join(rel))
    }
}

/// The entries of an open directory. They are collected first because the
/// listing borrows its handle.
fn list_open_dir(dir: &Dir) -> Result<Vec<(Vec<u8>, FileType)>> {
    let mut entries = Vec::new();
    let mut list = dir.list().map_err(fs_err)?;
    while let Some(entry) = list.next().map_err(|e| fs_err(e.into()))? {
        entries.push((entry.name().to_vec(), entry.file_type()));
    }
    drop(list);
    let mut out = Vec::with_capacity(entries.len());
    for (name, kind) in entries {
        let kind = match kind {
            Some(k) if k != FileType::Unknown => k,
            // The system did not say while listing: ask, without following.
            _ => match dir.symlink_metadata(&name[..]) {
                Ok(m) => m.file_type(),
                Err(e) if absent(&e) => continue, // gone since the listing
                Err(e) => return Err(fs_err(e)),
            },
        };
        out.push((name, kind));
    }
    Ok(out)
}

/// Removes everything in an open directory.
fn empty_open_dir(dir: &Dir) -> Result<()> {
    for (name, kind) in list_open_dir(dir)? {
        if kind == FileType::Directory {
            let sub = dir.open_dir(&name[..]).map_err(fs_err)?;
            empty_open_dir(&sub)?;
            drop(sub);
            dir.remove_dir(&name[..]).map_err(fs_err)?;
        } else {
            dir.remove_file(&name[..]).map_err(fs_err)?;
        }
    }
    Ok(())
}

/// Validates a repository-relative path: non-empty, `/`-separated, with no
/// `.`/`..`/empty components and no NUL. (The lookup policy already confines
/// it beneath the root; this keeps it a plain path, too.)
fn check_rel(rel: &[u8]) -> Result<&[u8]> {
    if rel.is_empty() {
        return Err(Error::Unsupported("work tree: empty path".into()));
    }
    check_rel_allow_empty(rel)
}

fn check_rel_allow_empty(rel: &[u8]) -> Result<&[u8]> {
    let bad = rel.contains(&0)
        || rel.first() == Some(&b'/')
        || rel.split(|&b| b == b'/').any(|c| c == b"." || c == b"..")
        || (!rel.is_empty() && rel.split(|&b| b == b'/').any(|c| c.is_empty()));
    if bad {
        return Err(Error::Unsupported(alloc::format!(
            "work tree: unsafe path {:?}",
            alloc::string::String::from_utf8_lossy(rel)
        )));
    }
    Ok(rel)
}

/// Whether an error just means "nothing usable there": missing, a parent that
/// is not a directory, or a link the policy refuses to cross.
fn absent(e: &toctou::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::FilesystemLoop
    )
}

/// A link target as git stores it: verbatim, with `/` separators.
fn link_target_from_raw(target: Vec<u8>) -> Vec<u8> {
    if cfg!(windows) {
        target
            .into_iter()
            .map(|b| if b == b'\\' { b'/' } else { b })
            .collect()
    } else {
        target
    }
}

/// Adopts an `oscall` handle as a `std::fs::File` (same descriptor/handle).
pub(crate) fn to_std_file(handle: toctou::oscall::OwnedHandle) -> std::fs::File {
    #[cfg(unix)]
    {
        std::fs::File::from(std::os::fd::OwnedFd::from(handle))
    }
    #[cfg(windows)]
    {
        std::fs::File::from(std::os::windows::io::OwnedHandle::from(handle))
    }
}

/// Maps a [`toctou`] error into the crate's I/O error.
pub(crate) fn fs_err(e: toctou::Error) -> Error {
    Error::Io(alloc::format!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-wtfs-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_read_remove_round_trip() {
        let dir = scratch("rt");
        let wd = WorkDir::open(&dir).unwrap();
        wd.write_file(b"a/b/c.txt", b"hello\n", false).unwrap();
        wd.write_file(b"a/b/c.txt", b"again\n", true).unwrap(); // replaces
        let e = wd.read(b"a/b/c.txt").unwrap().unwrap();
        assert_eq!(e.content, b"again\n");
        if cfg!(unix) {
            assert_eq!(e.mode, FileMode::Executable);
        }
        assert_eq!(wd.read_file(b"a/b/c.txt").unwrap().unwrap(), b"again\n");
        assert!(wd.read(b"a/missing").unwrap().is_none());
        let root = wd.list_root().unwrap();
        assert_eq!(root, [(b"a".to_vec(), FileType::Directory)]);
        wd.rename(b"a/b/c.txt", b"x/y.txt").unwrap();
        assert!(wd.remove_file(b"x/y.txt").unwrap());
        assert!(!wd.remove_file(b"x/y.txt").unwrap());
        wd.remove_empty_parents(b"x/y.txt");
        assert!(!dir.join("x").exists());
        assert!(wd.write_file(b"../escape", b"no", false).is_err());
        assert!(wd.write_file(b"/abs", b"no", false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn never_writes_or_reads_through_a_symlinked_directory() {
        let dir = scratch("link");
        let outside = scratch("link-outside");
        std::fs::write(outside.join("secret"), b"s").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("evil")).unwrap();
        let wd = WorkDir::open(&dir).unwrap();

        // Writing below a symlinked directory fails; nothing lands outside.
        assert!(wd.write_file(b"evil/planted", b"x", false).is_err());
        assert!(!outside.join("planted").exists());
        // Reading through it finds nothing.
        assert!(wd.read(b"evil/secret").unwrap().is_none());
        assert!(wd.read_file(b"evil/secret").unwrap().is_none());

        // The link itself reads as a link, and is replaced (not followed) by a
        // file write.
        let e = wd.read(b"evil").unwrap().unwrap();
        assert_eq!(e.mode, FileMode::Symlink);
        wd.write_file(b"evil", b"file now", false).unwrap();
        assert_eq!(std::fs::read(dir.join("evil")).unwrap(), b"file now");
        assert!(outside.join("secret").exists());

        // A symlink write creates a link (replacing a file).
        wd.write_symlink(b"evil", b"target").unwrap();
        assert_eq!(wd.read(b"evil").unwrap().unwrap().content, b"target");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
