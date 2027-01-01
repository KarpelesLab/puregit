//! The standard-library [`crate::vfs::Vfs`] backend.

use alloc::string::ToString;
use alloc::vec::Vec;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};

use super::{DirEntry, FileType, Vfs};

/// A [`crate::vfs::Vfs`] backed by `std::fs`, rooted at a base directory.
///
/// All paths handed to the trait methods are interpreted relative to `root`
/// and are confined under it (a real "chroot-lite" invariant, D6). A path that
/// is absolute or contains a `..` component is rejected with [`Error::Io`]
/// rather than being joined — `Path::join` would otherwise let an absolute
/// component replace the root, or a `..` climb above it. Every internal caller
/// passes repository-relative slash paths (`config`, `HEAD`, `index`,
/// `refs/heads/main`, `objects/…`, `packed-refs`), which are unaffected.
#[derive(Debug, Clone)]
pub struct StdFs {
    root: PathBuf,
}

impl StdFs {
    /// Creates a backend rooted at `root` (e.g. a repository's `.git`
    /// directory, or a working-tree root).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        StdFs { root: root.into() }
    }

    /// The filesystem root of this backend.
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Replace derived object-store metadata, which Git may have published
    /// read-only. Keep ordinary config, ref and worktree writes unchanged.
    pub(crate) fn write_object_metadata(&self, path: &str, data: &[u8]) -> Result<()> {
        write_file_inner(&self.resolve(path)?, data, true)
    }

    /// Joins `path` onto the root after confirming it stays within the root.
    ///
    /// Rejects absolute paths, Windows drive prefixes / root-dir components,
    /// and any `..` (`ParentDir`) component. `.` (`CurDir`) components are
    /// harmless and allowed. Normal and root-relative-normal paths pass
    /// through, so legitimate repo-internal paths keep working.
    fn resolve(&self, path: &str) -> Result<PathBuf> {
        let p = Path::new(path);
        for comp in p.components() {
            match comp {
                Component::Normal(_) | Component::CurDir => {}
                Component::ParentDir => {
                    return Err(Error::Io(alloc::format!(
                        "vfs: path escapes the root via `..`: {path:?}"
                    )));
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(Error::Io(alloc::format!(
                        "vfs: absolute path rejected: {path:?}"
                    )));
                }
            }
        }
        Ok(self.root.join(p))
    }
}

impl Vfs for StdFs {
    fn read(&self, path: &str) -> Result<Vec<u8>> {
        Ok(fs::read(self.resolve(path)?)?)
    }

    fn open_pack_file(&self, path: &str) -> Result<Option<fs::File>> {
        use crate::worktree_fs::{fs_err, to_std_file};
        self.resolve(path)?;
        let dir = toctou::Dir::open(&self.root)
            .map_err(fs_err)?
            .with_resolve(toctou::Resolve::new().symlinks(toctou::Symlinks::Deny));
        let file = to_std_file(dir.open_file(path).map_err(fs_err)?);
        if !file.metadata()?.is_file() {
            return Err(Error::Io("pack is not a regular file".into()));
        }
        Ok(Some(file))
    }

    fn open_loose_file(&self, path: &str) -> Result<Option<fs::File>> {
        self.open_pack_file(path)
    }

    fn open_reftable_file(&self, path: &str) -> Result<Option<fs::File>> {
        self.open_pack_file(path)
    }

    fn write(&self, path: &str, data: &[u8]) -> Result<()> {
        write_file(&self.resolve(path)?, data)
    }

    fn exists(&self, path: &str) -> bool {
        // A path that fails containment does not "exist" for this backend.
        match self.resolve(path) {
            Ok(full) => full.exists(),
            Err(_) => false,
        }
    }

    fn metadata(&self, path: &str) -> Result<FileType> {
        let md = fs::symlink_metadata(self.resolve(path)?)?;
        let ft = md.file_type();
        Ok(if ft.is_dir() {
            FileType::Dir
        } else if ft.is_symlink() {
            FileType::Symlink
        } else {
            FileType::File
        })
    }

    fn create_dir_all(&self, path: &str) -> Result<()> {
        Ok(fs::create_dir_all(self.resolve(path)?)?)
    }

    fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.resolve(path)?)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            let ft = entry.file_type()?;
            let file_type = if ft.is_dir() {
                FileType::Dir
            } else if ft.is_symlink() {
                FileType::Symlink
            } else {
                FileType::File
            };
            out.push(DirEntry { name, file_type });
        }
        Ok(out)
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        Ok(fs::remove_file(self.resolve(path)?)?)
    }

    fn remove_empty_dir(&self, path: &str) -> Result<()> {
        Ok(fs::remove_dir(self.resolve(path)?)?)
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        Ok(fs::rename(self.resolve(from)?, self.resolve(to)?)?)
    }

    fn create_new(&self, path: &str, data: &[u8]) -> Result<()> {
        use std::io::Write;
        let full = self.resolve(path)?;
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        // `create_new(true)` maps to `O_EXCL`: the open fails if the path exists.
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&full)?;
        f.write_all(data)?;
        Ok(())
    }

    fn root_identity(&self) -> Option<Vec<u8>> {
        Some(
            crate::discovery::real_path(&self.root)
                .ok()?
                .into_os_string()
                .into_encoded_bytes(),
        )
    }

    fn open_relative(&self, path: &str) -> Result<Self> {
        // Trusted config (an alternates entry): an absolute path stands alone,
        // a relative one is resolved against this root. Deliberately *not* run
        // through `resolve`, which would reject the escape a legitimate
        // alternate needs.
        let p = Path::new(path);
        let root = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.root.join(p)
        };
        Ok(StdFs::new(root))
    }
}

/// Writes the file `full` as [`Vfs::write`] does, for a path that is trusted
/// configuration (as [`Vfs::open_relative`] takes) rather than one in a root.
pub(crate) fn write_file(full: &Path, data: &[u8]) -> Result<()> {
    write_file_inner(full, data, false)
}

fn write_file_inner(full: &Path, data: &[u8], _object_metadata: bool) -> Result<()> {
    use std::io::{ErrorKind, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};

    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    // Create exclusively so concurrent writers never truncate one another's
    // temporary files, even when they are publishing the same object.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for _ in 0..128 {
        let tmp = full.with_file_name(alloc::format!(
            ".puregit-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        if tmp == full {
            continue;
        }
        let mut file = match fs::File::create_new(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        let result = file.write_all(data);
        drop(file);
        let result = result.and_then(|()| {
            let rename = fs::rename(&tmp, full);
            #[cfg(windows)]
            if _object_metadata
                && matches!(&rename, Err(e) if e.kind() == ErrorKind::PermissionDenied)
            {
                return replace_readonly_metadata(&tmp, full);
            }
            rename
        });
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        return Ok(result?);
    }
    Err(Error::Io("could not allocate temporary file".into()))
}

#[cfg(windows)]
fn replace_readonly_metadata(tmp: &Path, full: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x20_0000;

    // Windows refuses to rename over a read-only destination. Clear the
    // attribute on the very handle we inspected, leaving shared copies alone.
    let open = || {
        let mut opts = fs::OpenOptions::new();
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        match opts
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .open(full)
        {
            // Some filesystems refuse the write access at open but allow the
            // owner to change attributes via a read handle.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                opts.access_mode(FILE_READ_ATTRIBUTES).open(full)
            }
            other => other,
        }
    };
    let handle = open()?;
    let meta = oscall::fs::handle_metadata(&handle)?;
    if !meta.is_file() || !meta.permissions().readonly() || meta.links() != 1 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let mut writable = meta.permissions();
    writable.set_readonly(false);
    oscall::fs::set_handle_permissions(&handle, writable)?;
    drop(handle);
    if let Err(e) = fs::rename(tmp, full) {
        if let Ok(handle) = open() {
            let now = oscall::fs::handle_metadata(&handle)?;
            if (now.device(), now.inode()) == (meta.device(), meta.inode()) {
                oscall::fs::set_handle_permissions(&handle, meta.permissions())?;
            }
        }
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(alloc::format!("puregit-vfs-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    #[cfg(windows)]
    fn replaces_only_private_readonly_object_metadata() {
        let root = temp_root("readonly");
        let store = StdFs::new(&root);
        let path = root.join("chain");
        store.write("chain", b"old").unwrap();
        let original = fs::metadata(&path).unwrap().permissions();
        let mut perms = original.clone();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms.clone()).unwrap();
        assert!(store.write("chain", b"new").is_err());
        let link = root.join("shared");
        fs::hard_link(&path, &link).unwrap();
        assert!(store.write_object_metadata("chain", b"new").is_err());
        assert!(fs::metadata(&link).unwrap().permissions().readonly());
        assert_eq!(store.read("chain").unwrap(), b"old");
        fs::set_permissions(&path, original).unwrap();
        fs::remove_file(link).unwrap();
        fs::set_permissions(&path, perms).unwrap();
        assert!(replace_readonly_metadata(&root.join("absent"), &path).is_err());
        assert!(fs::metadata(&path).unwrap().permissions().readonly());
        store.write_object_metadata("chain", b"new").unwrap();
        assert_eq!(store.read("chain").unwrap(), b"new");
        assert_eq!(store.read_dir("").unwrap().len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_parent_dir_and_absolute() {
        let root = temp_root("reject");
        let fs = StdFs::new(&root);

        // `..` traversal is refused on every entry point.
        assert!(fs.read("../secret").is_err());
        assert!(fs.write("../secret", b"x").is_err());
        assert!(fs.create_dir_all("a/../..").is_err());
        assert!(!fs.exists("../secret")); // exists() returns false, never escapes

        // An absolute path is refused rather than replacing the root.
        assert!(fs.read("/etc/passwd").is_err());
        assert!(fs.write("/tmp/escape", b"x").is_err());
        assert!(!fs.exists("/etc/passwd"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn create_new_is_exclusive() {
        let root = temp_root("createnew");
        let fs = StdFs::new(&root);
        // First create succeeds, even creating the parent dir.
        fs.create_new("refs/heads/x.lock", b"first\n").unwrap();
        // A second create of the same path fails (O_EXCL), leaving it unchanged.
        assert!(fs.create_new("refs/heads/x.lock", b"second\n").is_err());
        assert_eq!(fs.read("refs/heads/x.lock").unwrap(), b"first\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn allows_legit_relative_paths() {
        let root = temp_root("legit");
        let fs = StdFs::new(&root);

        // The paths the repository layers actually use must still work.
        fs.write("config", b"[core]\n").unwrap();
        assert_eq!(fs.read("config").unwrap(), b"[core]\n");
        fs.write("refs/heads/main", b"deadbeef\n").unwrap();
        assert!(fs.exists("refs/heads/main"));
        fs.create_dir_all("objects/pack").unwrap();
        assert!(fs.exists("objects/pack"));
        // A `.` component is harmless and allowed.
        fs.write("./HEAD", b"ref: refs/heads/main\n").unwrap();
        assert!(fs.exists("HEAD"));

        let _ = fs::remove_dir_all(&root);
    }
}
