//! The filesystem abstraction.
//!
//! Git is, at heart, a content-addressed store laid out on a filesystem. To
//! keep the core `no_std` and to allow alternative backends (in-memory for
//! tests, a remote object store, a bare repository inside an archive), all
//! filesystem access in the higher layers goes through the [`crate::vfs::Vfs`] trait rather
//! than `std::fs` directly.
//!
//! Paths are passed as `&str` using forward slashes. Git's own metadata paths
//! (`objects/…`, `refs/…`, `HEAD`, `config`, …) are ASCII, so this is lossless
//! for the repository internals. The working tree does not go through this
//! trait: it is accessed with raw byte paths (as the index stores them) via
//! `crate::worktree_fs::WorkDir`, so non-UTF-8 file names are handled there.
//!
//! The standard-library backend `StdFs` is available with the `std` feature.

use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, Result};

/// What a directory entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link.
    Symlink,
}

/// A directory entry: its leaf name and type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// The entry's name within its parent directory (no path separators).
    pub name: String,
    /// The entry's type.
    pub file_type: FileType,
}

/// An abstract filesystem the repository layers read and write through.
///
/// Implementations must be safe to share behind `&self`; mutation is expressed
/// through `&self` methods because a `Repository` holds the backend immutably
/// and concurrent readers are expected. The std backend uses ordinary syscalls
/// (which are themselves `&self`-safe), and an in-memory backend would use
/// interior mutability.
pub trait Vfs {
    /// Reads an entire file into a byte vector.
    fn read(&self, path: &str) -> Result<Vec<u8>>;

    /// Open a large immutable pack for random reads. Backends without
    /// seekable files return `None` and the caller uses [`Vfs::read`].
    #[cfg(feature = "std")]
    fn open_pack_file(&self, _path: &str) -> Result<Option<std::fs::File>> {
        Ok(None)
    }

    /// Open a compressed loose object for streaming. Backends that only
    /// support whole-file reads can use the default.
    #[cfg(feature = "std")]
    fn open_loose_file(&self, _path: &str) -> Result<Option<std::fs::File>> {
        Ok(None)
    }

    /// Open an immutable reftable for indexed access. Backends without
    /// seekable files return `None` and the caller uses [`Vfs::read`].
    #[cfg(feature = "std")]
    fn open_reftable_file(&self, _path: &str) -> Result<Option<std::fs::File>> {
        Ok(None)
    }

    /// Writes `data` to `path`, creating or truncating it. Implementations
    /// should make this as atomic as the backend allows (the std backend writes
    /// to a temporary sibling and renames — see `StdFs::write`).
    fn write(&self, path: &str, data: &[u8]) -> Result<()>;

    /// Whether a path exists (following symlinks).
    fn exists(&self, path: &str) -> bool;

    /// The type of the entry at `path`, or an error if it does not exist.
    fn metadata(&self, path: &str) -> Result<FileType>;

    /// Creates `path` and any missing parent directories.
    fn create_dir_all(&self, path: &str) -> Result<()>;

    /// Lists the entries of a directory (names are leaf names, unordered).
    fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>>;

    /// Removes a file (not a directory).
    fn remove_file(&self, path: &str) -> Result<()>;

    /// Removes a directory, provided that it is empty.
    ///
    /// Refs use this to tidy up. The default errors, which leaves an empty
    /// directory where a ref `a/b` was, in the way of a new ref `a`; backends
    /// without directories have nothing to do.
    fn remove_empty_dir(&self, path: &str) -> Result<()> {
        let _ = path;
        Err(Error::Unsupported(
            "vfs: this backend cannot remove directories".into(),
        ))
    }

    /// Renames/moves a path, replacing the destination if it exists. Used for
    /// the write-temp-then-rename pattern that makes ref and object updates
    /// crash-safe.
    fn rename(&self, from: &str, to: &str) -> Result<()>;

    /// Creates `path` **exclusively**, writing `data`, failing with
    /// [`Error::Io`] if it already exists (`O_EXCL` semantics).
    ///
    /// This is the primitive behind lockfile-based ref updates: creating
    /// `<ref>.lock` fails when another writer already holds the lock, giving
    /// mutual exclusion. The default implementation is a non-atomic
    /// check-then-[`write`](Vfs::write); backends that can create exclusively
    /// (the std backend) override it for a real atomic guarantee.
    fn create_new(&self, path: &str, data: &[u8]) -> Result<()> {
        if self.exists(path) {
            return Err(Error::Io(alloc::format!("{path}: already exists")));
        }
        self.write(path, data)
    }

    /// Stable identity of the root, when available. Used to deduplicate
    /// alternate stores reached by different paths, including symbolic links.
    fn root_identity(&self) -> Option<Vec<u8>> {
        None
    }

    /// Opens a new backend of the same kind rooted at `path` — absolute, or
    /// relative to this backend's root.
    ///
    /// Unlike the other methods, `path` here is **trusted configuration** (an
    /// `objects/info/alternates` entry), not untrusted request data, so the
    /// path-containment invariant does not apply: an alternate legitimately
    /// points outside the current root. The default errors; the std backend
    /// reroots. Used to attach alternate object stores.
    fn open_relative(&self, path: &str) -> Result<Self>
    where
        Self: Sized,
    {
        let _ = path;
        Err(Error::Unsupported(
            "vfs: this backend cannot open an alternate location".into(),
        ))
    }
}

#[cfg(feature = "std")]
mod std_impl;
#[cfg(feature = "std")]
pub use std_impl::StdFs;
