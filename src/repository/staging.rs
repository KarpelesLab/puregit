//! Preparing a batch of index edits and publishing them under Git's index lock.
use super::*;
use crate::object::FileMode;
use crate::worktree_fs::{fs_err, to_std_file};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use conversion::{Clean, Converter};
use std::io::Write;

/// What to record for one repository-relative path in a batch of edits.
#[derive(Clone, Copy, Debug)]
pub enum Stage {
    /// Read the current file, or remove the entry if it is absent.
    File,
    /// Clean the file again, disregarding its previous conversion.
    Renormalize,
    /// Record only the intent to add a new file.
    Intent,
    /// Remove all stages for this path.
    Remove,
    /// Record the commit of a submodule.
    Gitlink(ObjectId),
}

/// Exclusive right to replace an index. Dropping it rolls back unpublished edits.
pub struct IndexLock<'r> {
    repo: &'r Repository,
    dir: toctou::Dir,
    name: std::ffi::OsString,
    lock: std::ffi::OsString,
    file: Option<std::fs::File>,
    published: bool,
}

impl Drop for IndexLock<'_> {
    fn drop(&mut self) {
        if !self.published {
            self.file.take();
            let _ = self.dir.remove_file(self.lock.as_os_str());
        }
    }
}

impl IndexLock<'_> {
    /// Apply a checkout planned while holding this lock. Keep the index
    /// locked through planning, work tree writes and publication.
    pub fn apply_switch(self, plan: crate::checkout::SwitchPlan) -> Result<()> {
        plan.apply_locked(self.repo, self)
    }

    /// Write the proposed contents, leaving the installed index alone.
    pub fn prepare(&mut self, index: &Index) -> Result<()> {
        self.prepare_split(index, None)
    }

    /// Prepare an index, optionally overriding `core.splitIndex`. True
    /// installs a fresh shared base. False writes a standalone index.
    pub fn prepare_split(&mut self, index: &Index, split: Option<bool>) -> Result<()> {
        let checked = self.repo.smudge_racy_entries(index)?;
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| Error::Io("index already prepared".into()))?;
        let index = checked.as_ref().unwrap_or(index);
        let compact = self.repo.compact_index(index)?;
        file.write_all(
            &self
                .repo
                .index_bytes(compact.as_ref().unwrap_or(index), split)?,
        )?;
        self.file.take();
        Ok(())
    }

    /// Atomically install the previously prepared index.
    pub fn publish(mut self) -> Result<()> {
        if self.file.is_some() {
            return Err(Error::Io("index not prepared".into()));
        }
        self.dir
            .rename(self.lock.as_os_str(), &self.dir, self.name.as_os_str())
            .map_err(fs_err)?;
        self.published = true;
        Ok(())
    }
}

impl Repository {
    /// Acquire Git's exclusive sibling lock before reading an index for editing.
    pub fn lock_index(&self) -> Result<IndexLock<'_>> {
        let path = self.git_path("index");
        let name = path
            .file_name()
            .ok_or_else(|| Error::Io("invalid index path".into()))?
            .to_owned();
        let mut lock = name.clone();
        lock.push(".lock");
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let dir = toctou::Dir::open(parent).map_err(fs_err)?;
        let opts = toctou::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o666);
        let handle = dir.open_with(lock.as_os_str(), &opts).map_err(|e| {
            Error::Io(alloc::format!(
                "unable to create '{}.lock': {e}",
                path.display()
            ))
        })?;
        Ok(IndexLock {
            repo: self,
            dir,
            name,
            lock,
            file: Some(to_std_file(handle)),
            published: false,
        })
    }

    /// Stage a set of changes in memory. All paths are checked and converted
    /// against the original index before replacing any entries. Blobs are
    /// written to the object store but the on-disk index stays untouched.
    pub fn stage_paths(&self, index: &mut Index, changes: &BTreeMap<Vec<u8>, Stage>) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let wd = self.work_dir("cannot add: bare repository has no work tree")?;
        for path in changes.keys() {
            if !crate::index::is_safe_index_path(path) {
                let shown = String::from_utf8_lossy(path);
                return Err(Error::Io(alloc::format!("add: unsafe path '{shown}'")));
            }
        }
        let paths = changes
            .iter()
            .filter(|(_, how)| matches!(how, Stage::File | Stage::Renormalize))
            .map(|(p, _)| p.as_slice());
        let config = self.effective_config()?;
        let filemode = config
            .get_bool("core", None, "filemode")
            .unwrap_or(cfg!(unix));
        let converter = Converter::for_paths(self, config, Some(index), paths)?;
        let mut previous: BTreeMap<_, _> = index
            .entries
            .iter()
            .filter(|e| matches!(e.stage, 0 | 2))
            .map(|e| (e.path.as_slice(), e))
            .collect();
        // For unmerged paths, inherit the mode from our side (stage 2)
        // or the first available stage (1 before 3).
        if !filemode || !converter.symlinks() {
            for e in index.entries.iter().filter(|e| matches!(e.stage, 1 | 3)) {
                previous.entry(e.path.as_slice()).or_insert(e);
            }
        }
        let mut entries = Vec::with_capacity(changes.len());
        for (path, action) in changes {
            match action {
                Stage::Remove => continue,
                Stage::Gitlink(id) => {
                    entries.push(crate::checkout::fresh_entry(path, FileMode::Gitlink, *id));
                    continue;
                }
                _ => {}
            }
            use crate::worktree_fs::WorkRead;
            let link_in_index = !converter.symlinks()
                && previous
                    .get(path.as_slice())
                    .is_some_and(|e| e.mode == 0o120000);
            let read = wd.read_inspecting(path, |file, meta| {
                let entry = |content| {
                    WorkRead::Entry(crate::worktree_fs::WorkEntry {
                        mode: crate::worktree::file_mode_of(meta),
                        metadata: meta.clone(),
                        content,
                    })
                };
                if matches!(action, Stage::Intent) {
                    return Ok(Some(entry(Vec::new())));
                }
                if meta.len() < 128 * 1024 || link_in_index {
                    return Ok(None);
                }
                let at = converter.at(path)?;
                if at.is_noop() {
                    let id = self.write_blob_stream(meta.len(), file)?;
                    entries.push(build_index_entry(meta, false, path, id));
                    return Ok(Some(WorkRead::Handled));
                }
                if at.is_lfs() && !converter.has_lfs_extensions() {
                    // This is too large to be a pointer already. Feed the
                    // resulting pointer through the usual conversion rules.
                    let pointer = self.write_lfs_stream(meta.len(), file)?;
                    return Ok(Some(entry(pointer.serialize())));
                }
                Ok(None)
            })?;
            let WorkRead::Entry(entry) = read else {
                continue;
            };
            if matches!(action, Stage::Intent) {
                let empty = crate::hash::hash_object(self.algo(), ObjectType::Blob, b"");
                let mut intent = crate::checkout::fresh_entry(path, entry.mode, empty);
                intent.extended_flags = crate::index::EXT_INTENT_TO_ADD;
                entries.push(intent);
                continue;
            }
            let is_link = entry.mode == FileMode::Symlink || link_in_index;
            let id = if is_link {
                self.odb.write(ObjectType::Blob, &entry.content)?
            } else {
                let at = converter.at(path)?;
                let renormalize = matches!(action, Stage::Renormalize);
                let old = previous
                    .get(path.as_slice())
                    .copied()
                    .filter(|_| !renormalize);
                if let Some(old) = old
                    && old.stage == 0
                    && !at.is_noop()
                    && old.mode & 0o170000 == 0o100000
                    && converter.vouched(&at, index.read_from, old, &entry)
                {
                    entries.push(old.clone());
                    continue;
                }
                let how = Clean {
                    write: true,
                    renormalize,
                    safe_crlf: if renormalize {
                        crate::convert::SafeCrlf::Off
                    } else {
                        converter.settings.safe_crlf
                    },
                    ..Clean::compare(old.map(|e| &e.id))
                };
                let blob = converter.clean(&at, path, (&entry.content[..]).into(), how)?;
                self.odb.write(ObjectType::Blob, &blob)?
            };
            entries.push(build_index_entry(&entry.metadata, is_link, path, id));
        }
        if !filemode {
            // Apply this equally to buffered, streamed and converted blobs.
            for entry in &mut entries {
                if entry.mode & 0o170000 == 0o100000 {
                    entry.mode = match previous.get(entry.path.as_slice()) {
                        Some(old) if old.mode == 0o100755 => 0o100755,
                        _ => 0o100644,
                    };
                }
            }
        }
        let conflicts = index.conflict_stages(|path| changes.contains_key(path));
        if !conflicts.is_empty() {
            let mut saved = index.resolve_undo()?;
            saved.extend(conflicts);
            index.set_resolve_undo(&saved)?;
        }
        index.entries.retain(|e| !changes.contains_key(&e.path));
        index.entries.extend(entries);
        index
            .entries
            .sort_by(|a, b| a.path.cmp(&b.path).then(a.stage.cmp(&b.stage)));
        Ok(())
    }
}

impl Repository {
    /// Refresh cached metadata for files matching the supplied index.
    /// Return the paths requiring attention, without staging content or
    /// writing the index. With `really`, recheck assume-unchanged entries.
    pub fn refresh_index(
        &self,
        index: &mut Index,
        really: bool,
        ignore_missing: bool,
        allow_unmerged: bool,
    ) -> Result<Vec<Vec<u8>>> {
        use crate::checkout::WorkCompare;
        use crate::index::{EXT_INTENT_TO_ADD, EXT_SKIP_WORKTREE};
        let wd = self.work_dir("cannot refresh a bare repository")?;
        let check = WorkCompare::new(self)?;
        let mut dirty = Vec::new();
        for e in &mut index.entries {
            if e.stage != 0 {
                if !allow_unmerged && dirty.last() != Some(&e.path) {
                    dirty.push(e.path.clone());
                }
                continue;
            }
            if e.extended_flags & EXT_SKIP_WORKTREE != 0 || e.assume_valid && !really {
                continue;
            }
            if e.mode == 0o160000 {
                if wd.kind(&e.path)? == Some(oscall::fs::FileType::Directory) {
                    if self
                        .submodule(&e.path)
                        .and_then(|r| r.head_id().ok())
                        .is_some_and(|id| id != e.id)
                    {
                        dirty.push(e.path.clone());
                    }
                } else if !ignore_missing {
                    dirty.push(e.path.clone());
                }
                continue;
            }
            use crate::worktree_fs::WorkRead;
            let written = index
                .read_from
                .map(|t| std::time::Duration::from_secs(u64::from(t)));
            let (matches, metadata, symlink) =
                match check.read_compared(&wd, e, index.read_from, false, |meta| {
                    crate::status::trusted_stat(e, written, meta)
                })? {
                    WorkRead::Handled => continue,
                    WorkRead::Compared { matches, metadata } => (matches, metadata, false),
                    WorkRead::Entry(file) => (
                        e.extended_flags & EXT_INTENT_TO_ADD == 0
                            && check.entry_matches(index.read_from, e, &file)?,
                        file.metadata,
                        file.mode == FileMode::Symlink,
                    ),
                    WorkRead::Missing => {
                        if !ignore_missing {
                            dirty.push(e.path.clone());
                        }
                        continue;
                    }
                };
            if matches {
                let mut fresh = build_index_entry(&metadata, symlink, &e.path, e.id);
                fresh.mode = e.mode;
                fresh.assume_valid = e.assume_valid;
                fresh.extended_flags = e.extended_flags;
                *e = fresh;
            } else {
                // Git for Windows uses creation time as ctime. When an edit
                // preserves both mtime and length, Git could trust the old
                // stat data even after we verified that the contents differ.
                if metadata.len() == u64::from(e.size)
                    && modified_seconds(&metadata) == Some(e.mtime.0)
                {
                    e.size = 0;
                }
                if really {
                    e.assume_valid = false;
                }
                dirty.push(e.path.clone());
            }
        }
        Ok(dirty)
    }
}
