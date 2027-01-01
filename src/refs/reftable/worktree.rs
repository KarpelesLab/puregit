//! The main worktree stack holds shared refs as well as its own private
//! refs. Every linked worktree has a separate stack for its private refs.
use super::*;

pub(in crate::refs) enum Root<'a, V> {
    Here(&'a V),
    Linked(V),
}

impl<V> core::ops::Deref for Root<'_, V> {
    type Target = V;
    fn deref(&self) -> &V {
        match self {
            Self::Here(fs) => fs,
            Self::Linked(fs) => fs,
        }
    }
}

impl<V: Vfs> RefStore<V> {
    #[cfg(feature = "std")]
    pub(crate) fn init_tables(fs: V, algo: HashAlgo, head: &Reference) -> Result<()> {
        fs.create_dir_all("refs")?;
        fs.create_new("refs/heads", b"this repository uses the reftable format\n")?;
        fs.create_dir_all("reftable")?;
        fs.create_new(LIST, b"")?;
        fs.create_new("HEAD", b"ref: refs/heads/.invalid\n")?;
        Self::new(fs, algo).update("HEAD", head)
    }

    pub(in crate::refs) fn table_root<'a>(&self, name: &'a str) -> Result<(Root<'_, V>, &'a str)> {
        let (fs, path) = self.place(name);
        let Some((id, key)) = path
            .strip_prefix("worktrees/")
            .and_then(|s| s.split_once('/'))
        else {
            return Ok((Root::Here(fs), path));
        };
        // open_relative normally accepts arbitrary alternate paths. Only
        // pass it a validated leaf below the common worktrees directory.
        let dir = format!("worktrees/{id}");
        if !is_valid_ref_name(id)
            || !is_valid_ref_name(key)
            || !matches!(fs.metadata("worktrees"), Ok(crate::vfs::FileType::Dir))
            || !matches!(fs.metadata(&dir), Ok(crate::vfs::FileType::Dir))
        {
            return Err(Error::NotFound(ObjectKindHint::Reference(name.into())));
        }
        Ok((Root::Linked(fs.open_relative(&dir)?), key))
    }

    /// Acquire the common stack first, then private stacks in a stable order.
    /// Check every expectation before publishing any replacement list.
    pub(in crate::refs) fn prepare_tables(&self, edits: &[RefEdit]) -> Result<Vec<Update<'_, V>>> {
        let mut groups = BTreeMap::new();
        let qualified = edits.iter().any(|e| e.name.starts_with("worktrees/"));
        let own = if qualified {
            self.vfs.root_identity()
        } else {
            None
        };
        for edit in edits {
            let (fs, key) = self.table_root(&edit.name)?;
            if !is_valid_ref_name(&edit.name)
                || !is_valid_ref_name(key)
                || !(key.starts_with("refs/")
                    || key.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
            {
                return Err(Error::Reference(format!(
                    "invalid ref name {:?}",
                    edit.name
                )));
            }
            let group = match &fs {
                Root::Here(root) if core::ptr::eq(*root, self.common()) => None,
                Root::Here(_) => Some(own.as_deref().unwrap_or_default().to_vec()),
                Root::Linked(linked) => Some(linked.root_identity().unwrap_or_else(|| {
                    edit.name
                        .strip_prefix("worktrees/")
                        .unwrap_or_default()
                        .split('/')
                        .next()
                        .unwrap_or_default()
                        .as_bytes()
                        .to_vec()
                })),
            };
            let (_, changes) = groups.entry(group).or_insert_with(|| (fs, BTreeMap::new()));
            if changes.insert(key, edit).is_some() {
                return Err(Error::Reference(format!(
                    "multiple updates for ref {:?}",
                    edit.name
                )));
            }
        }
        groups
            .into_values()
            .map(|(fs, changes)| {
                if !fs.exists(LIST) {
                    return Err(Error::Reference("missing reftable stack".into()));
                }
                Update::prepare(fs, self.algo, changes)
            })
            .collect()
    }
}
