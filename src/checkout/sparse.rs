//! Update skip-worktree bits and materialize just the paths changing visibility.
use super::*;
use crate::repository::IndexLock;
use crate::sparse::Sparse;

/// A sparse checkout transition prepared under an exclusive index lock.
/// It never overwrites a file on expansion or removes a modified path.
pub struct SparsePlan<'r> {
    repo: &'r Repository,
    wd: WorkDir,
    lock: IndexLock<'r>,
    index: Index,
    add: Vec<usize>,
    remove: Vec<usize>,
    blocked: Vec<Vec<u8>>,
}

impl Repository {
    /// Plan an update to the working set. Pass `None` to restore the full
    /// checkout. Staged changes remain in the index in both cases.
    pub fn plan_sparse(&self, patterns: Option<&Sparse>) -> Result<SparsePlan<'_>> {
        let lock = self.lock_index()?;
        let wd = open_work_dir(self)?;
        let mut index = self.index()?;
        let compare = WorkCompare::new(self)?;
        let (mut add, mut remove, mut blocked) = (Vec::new(), Vec::new(), Vec::new());
        for (i, e) in index.entries.iter_mut().enumerate() {
            if e.stage != 0 || is_intent_to_add(e) {
                continue;
            }
            let visible = patterns.is_none_or(|rules| rules.includes(&e.path));
            let skipped = e.extended_flags & EXT_SKIP_WORKTREE != 0;
            if visible && !skipped {
                continue;
            }
            if !is_safe_index_path(&e.path) {
                return Err(Error::Parse("unsafe sparse-checkout path".into()));
            }
            let kind = wd.kind(&e.path)?;
            if visible {
                e.extended_flags &= !EXT_SKIP_WORKTREE;
                if kind.is_none() {
                    if blocking_parent(&wd, &e.path)?.is_some() {
                        return Err(Error::Reference(alloc::format!(
                            "obstructed sparse-checkout path: {}",
                            String::from_utf8_lossy(&e.path)
                        )));
                    }
                    if !is_gitlink(e) && !self.history().contains(&e.id) {
                        return Err(Error::NotFound(ObjectKindHint::Object(e.id.to_hex())));
                    }
                    add.push(i);
                }
            } else {
                if kind.is_some() && !is_gitlink(e) {
                    if !clean(&compare, &wd, e)? {
                        blocked.push(e.path.clone());
                        e.extended_flags &= !EXT_SKIP_WORKTREE;
                        continue;
                    }
                    remove.push(i);
                }
                e.extended_flags |= EXT_SKIP_WORKTREE;
            }
        }
        Ok(SparsePlan {
            repo: self,
            wd,
            lock,
            index,
            add,
            remove,
            blocked,
        })
    }
}

fn clean(compare: &WorkCompare<'_>, wd: &WorkDir, e: &IndexEntry) -> Result<bool> {
    if !matches!(wd.kind(&e.path)?, Some(FileType::File | FileType::Symlink)) {
        return Ok(false);
    }
    let Some(file) = wd.read(&e.path)? else {
        return Ok(false);
    };
    compare.matches(&e.path, &file, FileMode::from_mode_bits(e.mode)?, &e.id)
}

fn materialize(wd: &WorkDir, converter: &Converter<'_>, e: &IndexEntry) -> Result<()> {
    if is_gitlink(e) {
        return wd.create_dir_all(&e.path);
    }
    let mode = FileMode::from_mode_bits(e.mode)?;
    let raw = converter
        .repo()
        .history()
        .read_typed(&e.id, ObjectType::Blob)?;
    if let Some(parent) = ancestors(&e.path).last() {
        wd.create_dir_all(parent)?;
    }
    if mode == FileMode::Symlink {
        return wd.create_symlink(&e.path, &raw);
    }
    let data = converter.smudge(&converter.at(&e.path)?, &e.path, raw, &e.id, true)?;
    wd.create_new(&e.path, &data, mode == FileMode::Executable)?;
    Ok(())
}

impl SparsePlan<'_> {
    /// Paths kept visible because their content differs from the index.
    pub fn modified(&self) -> &[Vec<u8>] {
        &self.blocked
    }

    /// Apply additions first, recheck removals and publish the index last.
    /// On failure, undo only files whose contents are still ours.
    pub fn apply(mut self) -> Result<()> {
        self.lock.prepare(&self.index)?;

        let entries = &self.index.entries;
        let compare = WorkCompare::new(self.repo)?;
        let converter = Converter::for_paths(
            self.repo,
            self.repo.effective_config()?,
            Some(&self.index),
            self.add
                .iter()
                .chain(&self.remove)
                .map(|&i| entries[i].path.as_slice()),
        )?;
        let wd = &self.wd.with_symlinks(converter.symlinks());
        let (mut added, mut removed) = (0, 0);
        let result = (|| {
            for &i in &self.add {
                materialize(wd, &converter, &entries[i])?;
                added += 1;
            }
            for &i in &self.remove {
                let e = &entries[i];
                if !clean(&compare, wd, e)? {
                    return Err(Error::Reference(
                        "file changed during sparse checkout".into(),
                    ));
                }
                wd.remove_file(&e.path)?;
                wd.remove_empty_parents(&e.path);
                removed += 1;
            }
            self.lock.publish()
        })();
        if result.is_err() {
            for &i in &self.remove[..removed] {
                let _ = materialize(wd, &converter, &entries[i]);
            }
            for &i in self.add[..added].iter().rev() {
                let e = &entries[i];
                if is_gitlink(e) {
                    let _ = wd.remove_empty_dir(&e.path);
                } else if clean(&compare, wd, e).unwrap_or(false) {
                    let _ = wd.remove_file(&e.path);
                    wd.remove_empty_parents(&e.path);
                }
            }
        }
        result
    }
}
