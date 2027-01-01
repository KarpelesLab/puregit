//! Restore a path selection without switching branches or touching HEAD.
use super::*;
use crate::pathspec::Pathspec;

/// The snapshot used by [`Repository::restore_paths`].
#[derive(Clone, Copy, Debug)]
pub enum RestoreSource {
    /// Use the index. Stage 0 is the ordinary version, 2 and 3 are ours and theirs.
    Index(u8),
    /// Use a tree object.
    Tree(ObjectId),
    /// Remove paths from the index on an unborn branch.
    Empty,
}

/// Which copies to update and whether paths absent in the source are removed.
#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreOptions {
    /// Replace matching index entries, resolving any stages.
    pub staged: bool,
    /// Write selected files to the work tree.
    pub worktree: bool,
    /// Preserve entries missing in the source, as checkout does.
    pub overlay: bool,
    /// A pathspec that matches nothing is allowed, as with reset.
    pub allow_missing: bool,
    /// Refuse to overwrite an existing path (checkout-index without -f).
    pub no_clobber: bool,
}

impl Repository {
    /// Restore selected paths. Verify the entire selection and prepare converted
    /// content before touching any file. Unselected index stages survive.
    pub fn restore_paths(
        &self,
        source: RestoreSource,
        spec: &Pathspec,
        opts: RestoreOptions,
    ) -> Result<()> {
        if !opts.staged && !opts.worktree {
            return Err(Error::Unsupported("restore: no destination".into()));
        }
        let mut index = self.index()?;
        let mut paths = BTreeSet::new();
        let mut desired = FlatTree::new();
        let mut skipped = BTreeSet::new();
        for e in &index.entries {
            if !spec.matches(&e.path) {
                continue;
            }
            if e.extended_flags & EXT_SKIP_WORKTREE != 0 {
                skipped.insert(e.path.clone());
                continue;
            }
            if let RestoreSource::Index(stage) = source
                && (e.stage == 0 || e.stage == stage)
            {
                desired.insert(e.path.clone(), (FileMode::from_mode_bits(e.mode)?, e.id));
            }
            paths.insert(e.path.clone());
        }
        if let RestoreSource::Tree(tree) = source {
            for (path, value) in crate::walk::flatten_tree(self.history(), &tree)? {
                if spec.matches(&path) && !skipped.contains(&path) {
                    paths.insert(path.clone());
                    desired.insert(path, value);
                }
            }
        }
        if let RestoreSource::Index(stage) = source {
            for path in &paths {
                if !desired.contains_key(path) {
                    let path = String::from_utf8_lossy(path);
                    return Err(Error::Reference(match stage {
                        2 => alloc::format!("path '{path}' does not have our version"),
                        3 => alloc::format!("path '{path}' does not have their version"),
                        _ => alloc::format!("path '{path}' is unmerged"),
                    }));
                }
            }
        }
        if opts.overlay {
            paths.retain(|p| desired.contains_key(p));
        }
        if !opts.allow_missing {
            for item in spec.included() {
                if !paths.iter().any(|path| item.matches(path).is_some()) {
                    return Err(Error::Reference(alloc::format!(
                        "pathspec '{}' did not match any file(s) known to git",
                        String::from_utf8_lossy(item.original())
                    )));
                }
            }
        }
        for path in &paths {
            if !is_safe_index_path(path) {
                return Err(Error::Unsupported("restore: unsafe index path".into()));
            }
        }
        if opts.staged {
            index.entries.retain(|e| !paths.contains(&e.path));
            index.entries.extend(
                desired
                    .iter()
                    .map(|(p, (mode, id))| fresh_entry(p, *mode, *id)),
            );
            index
                .entries
                .sort_by(|a, b| a.path.cmp(&b.path).then(a.stage.cmp(&b.stage)));
            // A partial selection must not leave both a file and a directory
            // of the same name staged.
            for entry in &index.entries {
                if ancestors(&entry.path).any(|dir| {
                    index
                        .entries
                        .binary_search_by(|e| e.path.as_slice().cmp(dir))
                        .is_ok()
                }) {
                    return Err(Error::Reference(
                        "restore would create a file/directory conflict".into(),
                    ));
                }
            }
        }
        if opts.worktree {
            self.prefetch_objects(
                desired
                    .values()
                    .filter_map(|(mode, id)| (*mode != FileMode::Gitlink).then_some(*id)),
            )?;
            let wd = open_work_dir(self)?;
            let converter = match source {
                RestoreSource::Tree(tree) => Converter::for_checkout(self, &tree, &wd)?,
                _ => Converter::for_paths(
                    self,
                    self.effective_config()?,
                    Some(&index),
                    paths.iter().map(Vec::as_slice),
                )?,
            };
            let wd = wd.with_symlinks(converter.symlinks());
            let filemode = opts.no_clobber && core_bool(self, "filemode", cfg!(unix))?;
            let mut queue = SmudgeQueue::new(&converter);
            let mut writes = Vec::new();
            let mut removes = Vec::new();
            for path in &paths {
                if blocking_parent(&wd, path)?.is_some() {
                    return Err(Error::Reference(alloc::format!(
                        "a file blocks '{}'",
                        String::from_utf8_lossy(path)
                    )));
                }
                let existing = wd.kind(path)?;
                let Some(&(mode, id)) = desired.get(path) else {
                    if existing.is_some_and(|k| k != FileType::Directory) {
                        removes.push(path);
                    }
                    continue;
                };
                if opts.no_clobber && existing.is_some() {
                    if is_checked_out(&converter, &wd, path, mode, &id, filemode, None)? {
                        continue;
                    }
                    return Err(Error::Reference(alloc::format!(
                        "{} already exists, no checkout",
                        String::from_utf8_lossy(path)
                    )));
                }
                if mode == FileMode::Gitlink {
                    continue;
                }
                if existing == Some(FileType::Directory) {
                    return Err(Error::Reference(alloc::format!(
                        "directory in the way of '{}'",
                        String::from_utf8_lossy(path)
                    )));
                }
                let blob = self
                    .history()
                    .read_typed(&id, crate::object::ObjectType::Blob)?;
                let bytes = if mode == FileMode::Symlink {
                    blob
                } else if let Some(bytes) = queue.submit(path, mode, &id, blob)? {
                    bytes
                } else {
                    continue;
                };
                writes.push((path, mode, bytes));
            }
            queue.finish(|path, mode, _, bytes| {
                let path = paths
                    .get(&path)
                    .ok_or_else(|| Error::Protocol("unknown restore path".into()))?;
                writes.push((path, mode, bytes));
                Ok(())
            })?;
            for path in removes {
                wd.remove_file(path)?;
                wd.remove_empty_parents(path);
            }
            for (path, mode, bytes) in writes {
                if mode == FileMode::Symlink {
                    wd.write_symlink(path, &bytes)?;
                } else {
                    wd.write_file(path, &bytes, mode == FileMode::Executable)?;
                }
            }
        }
        if opts.staged {
            self.write_index(&index)?;
        }
        Ok(())
    }
}
