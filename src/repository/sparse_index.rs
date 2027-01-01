//! Expand sparse directories for file-based callers and collapse wholly
//! skipped directories at the index publication boundary.
use super::*;
use crate::checkout::fresh_entry;
use crate::index::{EXT_SKIP_WORKTREE, IndexEntry};
use crate::object::FileMode;
use alloc::vec::Vec;

impl Repository {
    /// Expand a compact index into a regular list of tracked paths without
    /// reading any blob contents or writing the index file.
    pub fn expand_index(&self, index: Index) -> Result<Index> {
        if !index.is_sparse() {
            return Ok(index);
        }
        let mut full = index.without_entries();
        full.entries.reserve(index.entries.len());
        for e in index.entries {
            if !e.is_sparse_directory() {
                full.entries.push(e);
                continue;
            }
            let start = full.entries.len();
            crate::walk::visit_tree(self.objects(), &e.id, |path, item| {
                if !crate::object::tree::is_safe_path_component(&item.name) {
                    return Err(Error::Parse("unsafe path in sparse directory".into()));
                }
                if item.mode != FileMode::Tree {
                    let mut child = fresh_entry(&e.path, item.mode, item.id);
                    child.path.extend_from_slice(path);
                    child.extended_flags = EXT_SKIP_WORKTREE;
                    full.entries.push(child);
                }
                Ok(true)
            })?;
            if !full.entries[start..].is_sorted_by(|a, b| a.path < b.path) {
                return Err(Error::Parse("invalid sparse directory order".into()));
            }
        }
        Ok(full)
    }

    pub(super) fn compact_index(&self, index: &Index) -> Result<Option<Index>> {
        if !index.entries.iter().any(eligible) || index.is_sparse() {
            return Ok(None);
        }
        let cfg = self.effective_config()?;
        if cfg.get_bool("index", None, "sparse") != Some(true)
            || cfg.get_bool("core", None, "sparseCheckoutCone") != Some(true)
        {
            return Ok(None);
        }
        let Some(rules) = self.sparse_checkout()? else {
            return Ok(None);
        };
        if rules.directories().is_none() || !index.entries.is_sorted_by(|a, b| a.path <= b.path) {
            return Ok(None);
        }

        let mut compact = index.without_entries();
        let entries = &index.entries;
        let mut i = 0;
        while i < entries.len() {
            if !eligible(&entries[i]) {
                compact.entries.push(entries[i].clone());
                i += 1;
                continue;
            }
            // A directory may contain a gitlink, conflict stages or a
            // modified path kept visible during reapply. Restrict the
            // search to the run between the two nearest such entries.
            let start = i;
            let end = i + entries[i..].iter().take_while(|e| eligible(e)).count();
            let before = start.checked_sub(1).map(|n| &entries[n]);
            let after = entries.get(end);
            while i < end {
                let path = &entries[i].path;
                let dir = path
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| **b == b'/')
                    .map(|(slash, _)| &path[..=slash])
                    .find(|dir| {
                        !before.is_some_and(|e| e.path.starts_with(dir))
                            && !after.is_some_and(|e| e.path.starts_with(dir))
                            && !rules.includes(dir)
                    });
                let Some(dir) = dir else {
                    compact.entries.push(entries[i].clone());
                    i += 1;
                    continue;
                };
                let n = entries[i..end].partition_point(|e| e.path.starts_with(dir));
                let files = entries[i..i + n]
                    .iter()
                    .map(|e| {
                        Ok((
                            e.path[dir.len()..].to_vec(),
                            FileMode::from_mode_bits(e.mode)?,
                            e.id,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let tree = crate::tree_builder::write_tree_from_entries(self.objects(), files)?;
                let mut entry = fresh_entry(dir, FileMode::Tree, tree);
                entry.extended_flags = EXT_SKIP_WORKTREE;
                compact.entries.push(entry);
                i += n;
            }
        }
        Ok(compact.is_sparse().then_some(compact))
    }
}

fn eligible(e: &IndexEntry) -> bool {
    e.extended_flags == EXT_SKIP_WORKTREE && !e.assume_valid && e.stage == 0 && e.mode != 0o160000
}
