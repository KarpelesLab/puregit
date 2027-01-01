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
        let checked = self.repo.smudge_racy_entries(index)?;
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| Error::Io("index already prepared".into()))?;
        file.write_all(&checked.as_ref().unwrap_or(index).serialize())?;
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
        let converter = Converter::for_paths(self, self.effective_config()?, Some(index), paths)?;
        let previous: BTreeMap<_, _> = index
            .entries
            .iter()
            .filter(|e| matches!(e.stage, 0 | 2))
            .map(|e| (e.path.as_slice(), e))
            .collect();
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
            let Some(entry) = wd.read(path)? else {
                continue;
            };
            if matches!(action, Stage::Intent) {
                let empty = crate::hash::hash_object(self.algo(), ObjectType::Blob, b"");
                let mut intent = crate::checkout::fresh_entry(path, entry.mode, empty);
                intent.extended_flags = crate::index::EXT_INTENT_TO_ADD;
                entries.push(intent);
                continue;
            }
            let is_link = entry.mode == FileMode::Symlink;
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
        index.entries.retain(|e| !changes.contains_key(&e.path));
        index.entries.extend(entries);
        index
            .entries
            .sort_by(|a, b| a.path.cmp(&b.path).then(a.stage.cmp(&b.stage)));
        Ok(())
    }
}
