//! The path-keyed REUC extension stores the stages replaced by a resolution.
use super::*;
use alloc::collections::BTreeMap;
#[cfg(feature = "std")]
use alloc::collections::BTreeSet;

/// The base, ours and theirs index entries of a resolved conflict, by path.
/// Missing stages have no mode or object ID.
pub type ResolveUndo = BTreeMap<Vec<u8>, [Option<(u32, ObjectId)>; 3]>;

fn invalid() -> Error {
    Error::Parse("index: invalid resolve-undo data".into())
}

fn field<'a>(data: &mut &'a [u8]) -> Result<&'a [u8]> {
    let end = data.iter().position(|&b| b == 0).ok_or_else(invalid)?;
    let value = &data[..end];
    *data = &data[end + 1..];
    Ok(value)
}

impl Index {
    /// Read saved conflicts without modifying the current stages.
    pub fn resolve_undo(&self) -> Result<ResolveUndo> {
        let mut result = ResolveUndo::new();
        for (_, block) in extension_blocks(&self.extensions)
            .into_iter()
            .filter(|(sig, _)| sig == b"REUC")
        {
            let mut data = &block[8..];
            while !data.is_empty() {
                let path = field(&mut data)?;
                if !is_safe_index_path(path) {
                    return Err(invalid());
                }
                let mut modes = [0; 3];
                for mode in &mut modes {
                    let s = core::str::from_utf8(field(&mut data)?).map_err(|_| invalid())?;
                    *mode = u32::from_str_radix(s, 8).map_err(|_| invalid())?;
                }
                let mut slots = [None; 3];
                for (slot, mode) in slots.iter_mut().zip(modes) {
                    if mode != 0 {
                        let (id, rest) = data
                            .split_at_checked(self.algo.raw_len())
                            .ok_or_else(invalid)?;
                        *slot = Some((mode, ObjectId::from_bytes(self.algo, id)?));
                        data = rest;
                    }
                }
                if slots == [None; 3] || result.insert(path.to_vec(), slots).is_some() {
                    return Err(invalid());
                }
            }
        }
        Ok(result)
    }

    /// Replace the resolve-undo extension. Passing an empty map clears it.
    pub fn set_resolve_undo(&mut self, records: &ResolveUndo) -> Result<()> {
        let mut bytes = Vec::new();
        for (path, stages) in records {
            if !is_safe_index_path(path) || *stages == [None; 3] {
                return Err(invalid());
            }
            bytes.extend(path);
            bytes.push(0);
            for stage in stages {
                bytes.extend(format!("{:o}\0", stage.map_or(0, |s| s.0)).bytes());
            }
            for (mode, id) in stages.iter().flatten() {
                if *mode == 0 || id.algo() != self.algo {
                    return Err(invalid());
                }
                bytes.extend(id.as_bytes());
            }
        }
        let len = u32::try_from(bytes.len()).map_err(|_| invalid())?;
        // Invalidate extensions with offsets into the old file (EOIE).
        self.parsed = None;
        self.extensions.clear();
        if len != 0 {
            self.extensions.extend(b"REUC");
            self.extensions.extend(len.to_be_bytes());
            self.extensions.extend(bytes);
        }
        Ok(())
    }

    /// Collect the unresolved stages of all selected paths.
    pub fn conflict_stages(&self, mut include: impl FnMut(&[u8]) -> bool) -> ResolveUndo {
        let mut records = ResolveUndo::new();
        for entry in &self.entries {
            if (1..=3).contains(&entry.stage) && include(&entry.path) {
                let slots = records.entry(entry.path.clone()).or_default();
                slots[usize::from(entry.stage - 1)] = Some((entry.mode, entry.id));
            }
        }
        records
    }

    /// Restore saved stages for the selected paths in memory. Worktree
    /// content is untouched. Return the number of restored paths.
    #[cfg(feature = "std")]
    pub fn unresolve(&mut self, mut include: impl FnMut(&[u8]) -> bool) -> Result<usize> {
        let mut records = self.resolve_undo()?;
        let mut restored = BTreeSet::new();
        let mut entries = Vec::new();
        for (path, slots) in &records {
            if !include(path) {
                continue;
            }
            for (i, slot) in slots.iter().enumerate() {
                if let Some((mode, id)) = slot {
                    let mode = crate::object::FileMode::from_mode_bits(*mode)?;
                    if mode.is_tree() {
                        return Err(invalid());
                    }
                    let mut entry = crate::checkout::fresh_entry(path, mode, *id);
                    entry.stage = (i + 1) as u8;
                    entries.push(entry);
                }
            }
            restored.insert(path.clone());
        }
        if !entries.is_empty() {
            records.retain(|p, _| !restored.contains(p));
            self.set_resolve_undo(&records)?;
            self.entries.retain(|e| !restored.contains(&e.path));
            self.entries.extend(entries);
            self.entries
                .sort_by(|a, b| a.path.cmp(&b.path).then(a.stage.cmp(&b.stage)));
        }
        Ok(restored.len())
    }
}
