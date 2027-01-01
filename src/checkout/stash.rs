//! Stash snapshots and their shared reflog.
use super::*;
use crate::merge::{MergeOptions, TreeMerge};
use crate::object::{Commit, Signature};
use crate::refs::{Expected, Reference};
use crate::repository::Stage;
use crate::status::{StatusOptions, UntrackedFiles, status_with};
use crate::tree_builder::write_tree_from_index;
use alloc::{format, vec};

const REF: &str = "refs/stash";
const LOG: &[u8] = b"logs/refs/stash";

/// Settings for [`Repository::save_stash`].
#[derive(Clone, Debug)]
pub struct StashOptions<'a> {
    /// Branch and tip description, e.g. `main: 1234567 subject`.
    pub description: &'a str,
    /// Message for the working tree commit and the reflog.
    pub message: &'a str,
    /// Include non-ignored untracked files in a third parent.
    pub include_untracked: bool,
    /// Leave the index and its contents in place.
    pub keep_index: bool,
    /// Write objects only, without storing or cleaning anything.
    pub create_only: bool,
}

/// A saved working tree, newest first in [`Repository::stashes`].
#[derive(Debug, Clone)]
pub struct StashEntry {
    /// The working tree commit.
    pub id: ObjectId,
    /// The reflog message.
    pub message: Vec<u8>,
}

fn invalid() -> Error {
    Error::Reference("invalid stash entry".into())
}

fn parse_log(repo: &Repository, data: &[u8]) -> Result<Vec<StashEntry>> {
    let mut entries = Vec::new();
    for line in data.split(|&b| b == b'\n').rev().filter(|l| !l.is_empty()) {
        let mut parts = line.splitn(2, |&b| b == b'\t');
        let second = parts
            .next()
            .and_then(|p| p.split(|&b| b == b' ').nth(1))
            .ok_or_else(invalid)?;
        let id = ObjectId::from_hex(repo.algo(), &String::from_utf8_lossy(second))?;
        entries.push(StashEntry {
            id,
            message: parts.next().unwrap_or_default().to_vec(),
        });
    }
    Ok(entries)
}

impl Repository {
    /// Read the stash reflog of the common repository.
    pub fn stashes(&self) -> Result<Vec<StashEntry>> {
        parse_log(self, &self.stash_bytes()?)
    }

    fn stash_bytes(&self) -> Result<Vec<u8>> {
        if self.refs().is_reftable() {
            return Ok(self.refs().table_logs()?.remove(REF).unwrap_or_default());
        }
        Ok(WorkDir::open(self.common_dir())?
            .read_file(LOG)?
            .unwrap_or_default())
    }

    /// Record a stash commit under `refs/stash`. Take the ref lock before
    /// reading the reflog so concurrent changes cannot be silently discarded.
    pub fn store_stash(&self, id: &ObjectId, message: &str) -> Result<()> {
        let Object::Commit(c) = self.read_object(id)? else {
            return Err(invalid());
        };
        if !(2..=3).contains(&c.parents.len()) {
            return Err(invalid());
        }
        let who = self.reflog_identity()?;
        let lock = if self.refs().is_reftable() {
            None
        } else {
            Some(self.refs().lock(REF, Some(&Reference::Direct(*id)))?)
        };
        let mut bytes = self.stash_bytes()?;
        let old = match self.refs().lookup(REF) {
            Ok(Reference::Direct(old)) => old,
            Err(Error::NotFound(_)) if bytes.is_empty() => ObjectId::zero(self.algo()),
            _ => return Err(invalid()),
        };
        let previous = bytes.len();
        if previous > 0 && !bytes.ends_with(b"\n") {
            return Err(invalid());
        }
        bytes.extend(format!("{old} {id} ").as_bytes());
        who.write_to(&mut bytes);
        bytes.push(b'\t');
        bytes.extend_from_slice(
            message
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .as_bytes(),
        );
        bytes.push(b'\n');
        let Some(lock) = lock else {
            let entries: Vec<_> = bytes.split_inclusive(|&b| b == b'\n').map(Some).collect();
            return self.refs().edit_table_log(
                REF,
                &bytes[..previous],
                &entries,
                Some((old, Some(*id))),
            );
        };
        let dir = WorkDir::open(self.common_dir())?;
        dir.create_dir_all(b"logs/refs")?;
        dir.write_atomic(LOG, &bytes, 0o666)?;
        if let Err(e) = lock.commit() {
            dir.write_atomic(LOG, &bytes[..previous], 0o666)?;
            return Err(e);
        }
        Ok(())
    }

    /// Drop the numbered entry if it still names `expected`. With `None`,
    /// remove the whole stash stack. Reconnect the remaining reflog entries.
    pub fn drop_stash(&self, selection: Option<(usize, ObjectId)>) -> Result<()> {
        let data = self.stash_bytes()?;
        let entries = parse_log(self, &data)?;
        let Some(first) = entries.first() else {
            return if selection.is_none() {
                Ok(())
            } else {
                Err(invalid())
            };
        };
        let mut remaining = Vec::new();
        let mut previous = ObjectId::zero(self.algo());
        if let Some((n, expected)) = selection {
            if entries.get(n).map(|s| s.id) != Some(expected) {
                return Err(Error::Reference("stash entry has changed".into()));
            }
            for (i, (entry, line)) in entries
                .iter()
                .rev()
                .zip(data.split_inclusive(|&b| b == b'\n'))
                .enumerate()
            {
                if i == entries.len() - 1 - n {
                    continue;
                }
                remaining.extend_from_slice(previous.to_hex().as_bytes());
                remaining.extend_from_slice(line.get(self.algo().hex_len()..).ok_or_else(invalid)?);
                previous = entry.id;
            }
        }
        if self.refs().is_reftable() {
            let mut kept = remaining.split_inclusive(|&b| b == b'\n');
            let updated: Vec<_> = (0..entries.len())
                .map(|i| {
                    if selection.is_none_or(|(n, _)| i == entries.len() - 1 - n) {
                        None
                    } else {
                        kept.next()
                    }
                })
                .collect();
            return self.refs().edit_table_log(
                REF,
                &data,
                &updated,
                Some((first.id, (!remaining.is_empty()).then_some(previous))),
            );
        }
        let dir = WorkDir::open(self.common_dir())?;
        let next = (!remaining.is_empty()).then_some(Reference::Direct(previous));
        let lock = self.refs().lock(REF, next.as_ref())?;
        lock.check(&Expected::from(first.id))?;
        if dir.read_file(LOG)?.as_deref() != Some(&data) {
            return Err(invalid());
        }
        if remaining.is_empty() {
            dir.remove_file(LOG)?;
        } else {
            dir.write_atomic(LOG, &remaining, 0o666)?;
        }
        let result = if next.is_some() {
            lock.commit()
        } else {
            lock.delete()
        };
        if let Err(e) = result {
            dir.write_atomic(LOG, &data, 0o666)?;
            return Err(e);
        }
        Ok(())
    }

    /// Capture staged, unstaged and optionally untracked files, then return
    /// the checkout to HEAD (or the staged tree). Ref and reflog publication
    /// precede cleanup. Refuse to clean any unrecorded path, even if ignored.
    pub fn save_stash(
        &self,
        head: &ObjectId,
        who: &Signature,
        opts: &StashOptions<'_>,
    ) -> Result<Option<ObjectId>> {
        self.save_stash_inner(head, who, opts, None)
    }

    /// Save work for an in-progress operation. Record the id in the
    /// worktree's private git directory instead of pushing a stash entry.
    pub fn save_autostash(
        &self,
        head: &ObjectId,
        who: &Signature,
        description: &str,
        message: &str,
        rebase: bool,
    ) -> Result<Option<ObjectId>> {
        let file = if rebase {
            "rebase-merge/autostash"
        } else {
            "MERGE_AUTOSTASH"
        };
        let opts = StashOptions {
            description,
            message,
            include_untracked: false,
            keep_index: false,
            create_only: false,
        };
        self.save_stash_inner(head, who, &opts, Some(file))
    }

    fn save_stash_inner(
        &self,
        head: &ObjectId,
        who: &Signature,
        opts: &StashOptions<'_>,
        autostash: Option<&str>,
    ) -> Result<Option<ObjectId>> {
        let lock = self.lock_index()?;
        let index = self.index()?;
        refuse_unmerged(&index)?;
        if index.entries.iter().any(is_intent_to_add) {
            return Err(Error::Reference(
                "cannot stash intent-to-add entries".into(),
            ));
        }
        let base = self.commit_tree(head)?;
        let staged = write_tree_from_index(self.history(), &index)?;
        let untracked = if opts.include_untracked {
            UntrackedFiles::All
        } else {
            UntrackedFiles::No
        };
        let report = status_with(
            self,
            &StatusOptions::new()
                .with_renames(None)
                .with_untracked(untracked),
        )?;
        let mut work = index;
        let edits = report
            .unstaged
            .into_iter()
            .filter(|c| {
                c.submodule.is_none() && !c.old.is_some_and(|(m, _)| m == FileMode::Gitlink)
            })
            .map(|c| (c.path, Stage::File))
            .collect();
        self.stage_paths(&mut work, &edits)?;
        let tree = write_tree_from_index(self.history(), &work)?;
        let mut loose = Index::new(self.algo());
        let paths = report
            .untracked
            .into_iter()
            .filter(|path| !path.ends_with(b"/"))
            .map(|p| (p, Stage::File))
            .collect();
        self.stage_paths(&mut loose, &paths)?;
        if base == staged && base == tree && loose.entries.is_empty() {
            return Ok(None);
        }
        let extra = if opts.include_untracked {
            let extra = write_tree_from_index(self.history(), &loose)?;
            work.entries.extend(loose.entries);
            work.entries.sort_by(|a, b| a.path.cmp(&b.path));
            Some(extra)
        } else {
            None
        };
        let id = self.write_stash_snapshot(head, who, opts, staged, tree, extra)?;
        if opts.create_only {
            return Ok(Some(id));
        }
        let to = if opts.keep_index { staged } else { base };
        let captured = if opts.include_untracked {
            write_tree_from_index(self.history(), &work)?
        } else {
            tree
        };
        let plan = self.stash_plan(captured, to, work)?;
        if self.head_id()? != *head {
            return Err(Error::Reference("HEAD changed while stashing".into()));
        }
        if let Some(file) = autostash {
            let dir = WorkDir::open(self.git_dir())?;
            if dir.kind(file.as_bytes())?.is_some() {
                return Err(Error::Reference("an autostash already exists".into()));
            }
            dir.write_atomic(file.as_bytes(), format!("{id}\n").as_bytes(), 0o666)?;
        } else {
            self.store_stash(&id, opts.message)?;
        }
        plan.apply_locked(self, lock)?;
        if autostash.is_none() {
            self.stash_reset_log(head)?;
        }
        Ok(Some(id))
    }

    /// Write the commits for a prepared stash without publishing a ref
    /// or changing the checkout. The second parent captures the index even
    /// when the worktree snapshot includes only selected hunks. Supplying
    /// an untracked tree adds a third parent. Only the message and branch
    /// description from `opts` are used here.
    pub fn write_stash_snapshot(
        &self,
        head: &ObjectId,
        who: &Signature,
        opts: &StashOptions<'_>,
        staged: ObjectId,
        tree: ObjectId,
        untracked: Option<ObjectId>,
    ) -> Result<ObjectId> {
        let save = |tree, parents, message: Vec<u8>| {
            let commit = Commit {
                tree,
                parents,
                author: who.clone(),
                committer: who.clone(),
                extra_headers: Vec::new(),
                message,
            };
            self.history()
                .write(ObjectType::Commit, &commit.serialize())
        };
        let saved_index = save(
            staged,
            vec![*head],
            format!("index on {}\n", opts.description).into_bytes(),
        )?;
        let mut parents = vec![*head, saved_index];
        if let Some(extra) = untracked {
            parents.push(save(
                extra,
                Vec::new(),
                format!("untracked files on {}\n", opts.description).into_bytes(),
            )?);
        }
        save(tree, parents, opts.message.as_bytes().to_vec())
    }

    fn stash_reset_log(&self, head: &ObjectId) -> Result<()> {
        self.write_state_file("ORIG_HEAD", format!("{head}\n").as_bytes())?;
        self.write_reflog("HEAD", head, head, "reset: moving to HEAD");
        Ok(())
    }

    fn stash_plan(&self, from: ObjectId, to: ObjectId, index: Index) -> Result<SwitchPlan> {
        let old = crate::walk::flatten_tree(self.history(), &from)?;
        let target = crate::walk::flatten_tree(self.history(), &to)?;
        if old
            .keys()
            .chain(target.keys())
            .any(|p| !is_safe_index_path(p))
        {
            return Err(invalid());
        }
        let mut planner = Planner::new(self, old, target, &index)?;
        planner.ignore = Some(Ignore::new());
        planner.two_way(&index, false)?;
        planner.finish(index, &to)
    }
}

impl Repository {
    /// Merge a stash into the current index and work tree. Restore the saved
    /// staging separately with `reinstate_index`. The stash ref is untouched.
    /// A conflicting merge leaves index stages and markers for resolution.
    pub fn apply_stash(&self, id: &ObjectId, reinstate_index: bool) -> Result<TreeMerge> {
        let lock = self.lock_index()?;
        let index = self.index()?;
        refuse_unmerged(&index)?;
        let Object::Commit(c) = self.read_object(id)? else {
            return Err(invalid());
        };
        if !(2..=3).contains(&c.parents.len()) {
            return Err(invalid());
        }
        let base = c.parents[0];
        let staged = self.commit_tree(&c.parents[1])?;
        let before = write_tree_from_index(self.history(), &index)?;
        let mut options =
            MergeOptions::new(b"Stashed changes").with_ancestor_name(Some(b"Stash base"));
        options.our_name = b"Updated upstream";
        let saved = if reinstate_index && staged != self.commit_tree(&base)? && staged != before {
            let merged = self.merge_histories(&[base], &before, &staged, &options)?;
            if !merged.conflicts.is_empty() {
                return Err(Error::Reference(
                    "conflicts in index. Try without --index.".into(),
                ));
            }
            Some(self.index_from_tree(&merged.tree)?)
        } else {
            None
        };
        let restore_staging = saved.is_some();
        let merged = self.merge_histories(&[base], &before, &c.tree, &options)?;
        let mut loose = BTreeSet::new();
        let target = if let Some(extra) = c.parents.get(2) {
            let mut tree = crate::walk::flatten_tree(self.history(), &merged.tree)?;
            let wd = open_work_dir(self)?;
            for (path, entry) in
                crate::walk::flatten_tree(self.history(), &self.commit_tree(extra)?)?
            {
                if !is_safe_index_path(&path)
                    || entry.0 == FileMode::Gitlink
                    || tree.contains_key(&path)
                    || index
                        .entries
                        .binary_search_by(|e| e.path.cmp(&path))
                        .is_ok()
                    || wd.kind(&path)?.is_some()
                    || blocking_parent(&wd, &path)?.is_some()
                {
                    return Err(Error::Reference(format!(
                        "{} already exists, no checkout",
                        String::from_utf8_lossy(&path)
                    )));
                }
                loose.insert(path.clone());
                tree.insert(path, entry);
            }
            if tree
                .keys()
                .any(|p| ancestors(p).any(|dir| tree.contains_key(dir)))
            {
                return Err(invalid());
            }
            crate::tree_builder::write_tree_from_entries(
                self.history(),
                tree.into_iter().map(|(p, (m, id))| (p, m, id)).collect(),
            )?
        } else {
            merged.tree
        };
        let mut plan = self.stash_plan(before, target, index.clone())?;
        plan.index.entries.retain(|e| !loose.contains(&e.path));
        if !merged.conflicts.is_empty() {
            let unmerged: Vec<_> = merged
                .conflicts
                .iter()
                .filter(|c| c.stages.iter().any(Option::is_some))
                .cloned()
                .collect();
            plan.add_conflicts(self, &unmerged)?;
        } else if let Some(staged) = saved {
            plan.index = staged;
        } else {
            // Revert the staging of modifications and deletions. A file
            // introduced by the stash must stay tracked.
            let mut result = index;
            let existing: BTreeSet<_> = result.entries.iter().map(|e| e.path.as_slice()).collect();
            let additions: Vec<_> = plan
                .index
                .entries
                .into_iter()
                .filter(|e| !existing.contains(e.path.as_slice()))
                .collect();
            result.entries.extend(additions);
            result.entries.sort_by(|a, b| a.path.cmp(&b.path));
            if result.entries.iter().any(|e| {
                ancestors(&e.path).any(|dir| {
                    result
                        .entries
                        .binary_search_by(|e| e.path.as_slice().cmp(dir))
                        .is_ok()
                })
            }) {
                return Err(Error::Reference(
                    "stash would create an index file/directory conflict".into(),
                ));
            }
            plan.index = result;
        }
        plan.apply_locked(self, lock)?;
        if restore_staging && let Ok(head) = self.head_id() {
            self.stash_reset_log(&head)?;
        }
        Ok(merged)
    }
}
