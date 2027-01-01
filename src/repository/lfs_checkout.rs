//! Batched LFS retrieval and verified publication of worktree files.
use super::*;
use crate::index::IndexEntry;
use crate::lfs::{Extension, MAX_POINTER_LEN, Pointer};
use crate::object::FileMode;
use crate::pathspec::Pathspec;
use crate::worktree_fs::{WorkDir, WorkEntry, WorkRead};
use alloc::vec::Vec;
use std::io::{Read, Write};

impl Repository {
    /// Materializes the LFS-pointer files in the working tree to their real
    /// content (the `git lfs pull` / smudge-after-clone step).
    ///
    /// This is done for each index entry that a `filter=lfs` attribute covers
    /// (see [`lfs_attributes`](Self::lfs_attributes)) and whose working-tree
    /// file still is the pointer recorded in the index: if the object is
    /// missing from the local store it is obtained via `fetch` and stored
    /// (hash-verified), then the file is rewritten with the content, keeping
    /// its executable bit. Leave local changes and pointers whose
    /// extensions are unavailable alone. Check intermediate hashes before
    /// publishing any bytes returned by extension commands.
    ///
    /// The index's stat data is brought up to date for the files rewritten, so
    /// that git does not take them for modified. `fetch` is the transfer
    /// callback — the HTTP `LfsClient`, or any closure. If it fails, that ends
    /// the operation, with the files done so far in place. Returns the number
    /// of files smudged.
    pub fn lfs_smudge_worktree<F>(&self, mut fetch: F) -> Result<usize>
    where
        F: FnMut(&Pointer) -> Result<Vec<u8>>,
    {
        let store = self.lfs_store();
        self.materialize_lfs(&Pathspec::default(), 1, |pointers| {
            for p in pointers {
                store.write_verified(p, &fetch(p)?)?;
            }
            Ok(())
        })
    }

    /// Expand selected unchanged pointer files using only locally stored
    /// LFS objects. Missing objects leave their pointers in place.
    pub fn lfs_checkout(&self, paths: &Pathspec) -> Result<usize> {
        self.lfs_checkout_with_fetch(paths, |_| Ok(()))
    }

    /// Materialize unchanged pointers with a batched transfer callback.
    /// The callback populates the shared LFS object store for up to 100
    /// missing objects per call. Any objects still unavailable afterwards
    /// leave their pointers in place. Returns the number of files expanded.
    pub fn lfs_checkout_with_fetch(
        &self,
        paths: &Pathspec,
        fetch: impl FnMut(&[Pointer]) -> Result<()>,
    ) -> Result<usize> {
        self.materialize_lfs(paths, 100, fetch)
    }

    fn materialize_lfs<F>(&self, paths: &Pathspec, batch_size: usize, fetch: F) -> Result<usize>
    where
        F: FnMut(&[Pointer]) -> Result<()>,
    {
        let mut smudged = Vec::new();
        let result = self.lfs_smudge_files(paths, batch_size, fetch, &mut smudged);
        if !smudged.is_empty() {
            // Downloading takes its time: start from the index as it is now,
            // and touch only what still is the entry that was looked at.
            let mut lock = self.lock_index()?;
            let mut index = self.index()?;
            smudged.sort_by(|a, b| a.path.cmp(&b.path));
            for e in index.entries.iter_mut().filter(|e| e.stage == 0) {
                let at = smudged.binary_search_by(|s| s.path.cmp(&e.path));
                if let Ok(at) = at
                    && smudged[at].id == e.id
                {
                    let s = &smudged[at];
                    (e.ctime, e.mtime) = (s.ctime, s.mtime);
                    (e.dev, e.ino, e.uid, e.gid) = (s.dev, s.ino, s.uid, s.gid);
                    e.size = s.size;
                }
            }
            lock.prepare(&index)?;
            lock.publish()?;
        }
        result
    }

    /// The files of [`lfs_smudge_worktree`](Self::lfs_smudge_worktree). Puts a
    /// fresh index entry in `smudged` for each one rewritten
    /// that is unmodified now.
    fn lfs_smudge_files<F>(
        &self,
        selection: &Pathspec,
        batch_size: usize,
        mut fetch: F,
        smudged: &mut Vec<IndexEntry>,
    ) -> Result<usize>
    where
        F: FnMut(&[Pointer]) -> Result<()>,
    {
        let wd = self.work_dir("lfs pull: bare repository has no work tree")?;
        let store = self.lfs_store();
        let index = self.index()?;
        let paths = index.entries.iter().map(|e| &e.path[..]);
        let converter =
            conversion::Converter::for_paths(self, self.effective_config()?, Some(&index), paths)?;
        let common = WorkDir::open(self.common_dir())?;
        let mut count = 0;
        let mut entries = index.entries.iter();
        loop {
            let mut candidates = Vec::new();
            let mut missing = alloc::collections::BTreeMap::new();
            for entry in entries.by_ref() {
                if entry.stage != 0
                    || !selection.matches(&entry.path)
                    || !converter.attributes.is_lfs(&entry.path)
                {
                    continue;
                }
                // Defense in depth (D4): `Index::parse` already rejects unsafe
                // paths, but re-validate here before handing the path to the work
                // tree so this write sink is safe even if reached with an
                // unvalidated path. Skip anything that is not a safe relative path.
                if !crate::index::is_safe_index_path(&entry.path) {
                    continue;
                }
                // Read through `WorkDir`: beneath the root, no link crossed. A
                // missing or unreadable file is skipped, as is a symbolic link —
                // its target is never read, nor written through below.
                // Already materialized files may be many gigabytes. Inspect
                // the open handle before allocating space to read a pointer.
                let Ok(WorkRead::Entry(file)) =
                    wd.read_unless(&entry.path, |m| m.len() >= MAX_POINTER_LEN as u64)
                else {
                    continue;
                };
                if file.mode == FileMode::Symlink {
                    continue;
                }
                let Ok((pointer, steps)) = Pointer::parse_with_extensions(&file.content) else {
                    continue;
                };
                let recorded = match self.read_object(&entry.id) {
                    Ok(Object::Blob(blob)) => Pointer::parse_with_extensions(&blob),
                    _ => continue,
                };
                if !recorded.is_ok_and(|(r, ext)| r == pointer && ext == steps)
                    || !converter.can_expand(&steps)
                {
                    continue;
                }

                let needs_object = pointer.size != 0 || !steps.is_empty();
                if needs_object
                    && !store.contains(&pointer.oid)
                    && let Some(old) = missing.insert(pointer.oid.clone(), pointer.clone())
                    && old != pointer
                {
                    return Err(Error::InvalidOid("inconsistent LFS object sizes".into()));
                }
                candidates.push(Candidate {
                    entry,
                    file,
                    pointer,
                    steps,
                    needs_object,
                });
                if candidates.len() == batch_size {
                    break;
                }
            }
            if candidates.is_empty() {
                break;
            }
            if !missing.is_empty() {
                fetch(&missing.into_values().collect::<Vec<_>>())?;
            }
            for candidate in candidates {
                if candidate.needs_object && !store.contains(&candidate.pointer.oid) {
                    continue;
                }
                count += usize::from(candidate.install(&wd, &common, &converter, smudged)?);
            }
        }
        Ok(count)
    }
}

struct Candidate<'a> {
    entry: &'a IndexEntry,
    file: WorkEntry,
    pointer: Pointer,
    steps: Vec<Extension>,
    needs_object: bool,
}

impl Candidate<'_> {
    fn install(
        self,
        wd: &WorkDir,
        common: &WorkDir,
        converter: &conversion::Converter<'_>,
        smudged: &mut Vec<IndexEntry>,
    ) -> Result<bool> {
        let entry = self.entry;
        let path = &entry.path;
        let mode = if self.file.mode == FileMode::Executable {
            0o777
        } else {
            0o666
        };
        let installed = wd.write_atomic_checked(path, mode, |out| {
            let matches = self.copy(common, converter, out)?;
            // Recheck the small pointer after any download, extension
            // programs and object copy. Never read a concurrent large edit.
            let now = wd.read_unless(path, |m| m.len() != self.file.content.len() as u64)?;
            if let WorkRead::Entry(now) = now
                && now.content == self.file.content
                && now.mode == self.file.mode
            {
                Ok(Some((matches, out.metadata()?)))
            } else {
                Ok(None)
            }
        })?;
        if let Some((true, metadata)) = &installed {
            smudged.push(build_index_entry(metadata, false, path, entry.id));
        }
        Ok(installed.is_some())
    }

    /// Copy verified content. Return whether cleaning it again would
    /// reproduce the blob recorded in the index.
    fn copy(
        &self,
        common: &WorkDir,
        converter: &conversion::Converter<'_>,
        out: &mut std::fs::File,
    ) -> Result<bool> {
        let path = &self.entry.path;
        let id = &self.entry.id;
        let mut bytes = Vec::new();
        if self.needs_object {
            let source = alloc::format!("lfs/objects/{}", self.pointer.storage_path()?);
            let input = common.open_file(source.as_bytes())?;
            if input.metadata()?.len() != self.pointer.size {
                return Err(Error::InvalidOid(
                    "LFS object size differs from pointer".into(),
                ));
            }
            let input = input.take(self.pointer.size.saturating_add(1));
            let stream = self.steps.is_empty() && self.pointer.size >= MAX_POINTER_LEN as u64;
            let output: &mut dyn Write = if stream { out } else { &mut bytes };
            if Pointer::copy_and_hash(input, output)? != self.pointer {
                return Err(Error::InvalidOid(
                    "LFS object does not match its pointer".into(),
                ));
            }
            if stream {
                // A file this size cannot itself be a pointer. Reuse the
                // digest and size just calculated instead of reading it back.
                return Ok(!converter.has_lfs_extensions()
                    && converter.matches_lfs_pointer(path, &self.pointer, id)?);
            }
        }
        let bytes = converter.undo_extensions(path, &self.steps, bytes)?;
        out.write_all(&bytes)?;
        let how = conversion::Clean::compare(Some(id));
        let cleaned = converter.clean(&converter.at(path)?, path, bytes.into(), how)?;
        Ok(crate::hash::hash_object(converter.repo().algo(), ObjectType::Blob, &cleaned) == *id)
    }
}

impl Repository {
    fn lfs_lock_marker(&self, path: &[u8]) -> alloc::string::String {
        let id = crate::hash::hash_object(crate::HashAlgo::Sha256, ObjectType::Blob, path);
        alloc::format!("lfs/puregit-locks/{id}")
    }

    /// A local hint about locks taken through this repository. Only the
    /// remote can authorize changes, so push always checks the server.
    pub(super) fn lfs_lock_held(&self, path: &[u8]) -> bool {
        WorkDir::open(self.common_dir())
            .and_then(|wd| wd.read_file(self.lfs_lock_marker(path).as_bytes()))
            .is_ok_and(|file| file.as_deref() == Some(path))
    }

    /// Update the local lock hint after a successful LFS lock or unlock.
    /// On Unix, update write access on a tracked lockable regular file
    /// unless disabled by `lfs.setlockablereadonly`.
    pub fn set_lfs_lock_held(&self, path: &[u8], held: bool) -> Result<()> {
        if !crate::index::is_safe_index_path(path) {
            return Err(Error::Unsupported("invalid lock path".into()));
        }
        let common = WorkDir::open(self.common_dir())?;
        let marker = self.lfs_lock_marker(path);
        if held {
            common.create_dir_all(b"lfs/puregit-locks")?;
            common.write_atomic(marker.as_bytes(), path, 0o600)?;
        } else {
            common.remove_file(marker.as_bytes())?;
        }
        #[cfg(unix)]
        if self.work_tree().is_some()
            && self
                .effective_config()?
                .get_bool("lfs", None, "setlockablereadonly")
                != Some(false)
            && self
                .index()?
                .get(path)
                .is_some_and(|e| matches!(e.mode, 0o100644 | 0o100755))
            && self.attributes_for([path])?.get(path, "lockable")
                == crate::lfs::attributes::AttributeValue::Set
        {
            self.work_dir("no worktree")?
                .set_owner_writable(path, held)?;
        }
        Ok(())
    }
}
