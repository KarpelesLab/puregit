//! Applying an individual commit's change to the index and checkout.

use super::*;
use crate::object::Commit;
use crate::worktree_fs::WorkDir;

/// Direction in which to apply a commit's changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayKind {
    /// Apply the change from the selected parent to the commit.
    Pick,
    /// Apply the change from the commit back to the selected parent.
    Revert,
}

impl ReplayKind {
    /// Name of the corresponding Git command.
    pub fn command(self) -> &'static str {
        match self {
            Self::Pick => "cherry-pick",
            Self::Revert => "revert",
        }
    }

    /// State file recording the commit being applied.
    pub fn marker(self) -> &'static str {
        match self {
            Self::Pick => "CHERRY_PICK_HEAD",
            Self::Revert => "REVERT_HEAD",
        }
    }
}

/// Options for [`Repository::stage_replay`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ReplayOptions<'a> {
    /// Pick or revert.
    pub kind: ReplayKind,
    /// One-based parent number, required for a merge.
    pub mainline: Option<usize>,
    /// Use the index as the starting tree, including already staged changes.
    pub no_commit: bool,
    /// Leave the sequencer responsible for the in-progress marker.
    /// Still require a clean starting index unless `no_commit` is set.
    pub sequenced: bool,
    /// Reuse the original commit when starting from its parent.
    pub fast_forward: bool,
    /// Preferred side of conflicting regions.
    pub favor: Option<crate::diff::Favor>,
    /// A short name such as `abcd123 (subject)` for conflict markers.
    pub label: &'a [u8],
}

impl<'a> ReplayOptions<'a> {
    /// Start from a clean index with no automatic conflict resolution.
    pub fn new(kind: ReplayKind, label: &'a [u8]) -> Self {
        Self {
            kind,
            label,
            mainline: None,
            no_commit: false,
            fast_forward: false,
            sequenced: false,
            favor: None,
        }
    }
}

/// Result of applying one change, before creating a new commit.
#[derive(Debug)]
#[non_exhaustive]
pub struct ReplayStep {
    /// Original HEAD, to check again when committing the result.
    pub head: Option<ObjectId>,
    /// Original index tree.
    pub before: ObjectId,
    /// The original change was empty even before applying it.
    pub originally_empty: bool,
    /// The branch advanced directly to the requested commit.
    pub fast_forwarded: bool,
    /// Merged tree and conflicts. Conflicts are staged for resolution.
    pub merged: TreeMerge,
}

impl Repository {
    /// Apply the patch represented by a commit or its inverse. A normal
    /// application prepares a message and leaves the changes staged for
    /// [`commit_replay`](Self::commit_replay) or manual resolution. A fast
    /// forward updates HEAD directly. Local work is checked before writing.
    pub fn stage_replay(
        &self,
        id: &ObjectId,
        message: &[u8],
        opts: &ReplayOptions<'_>,
    ) -> Result<ReplayStep> {
        let lock = self.lock_index()?;
        let dir = WorkDir::open(self.git_dir())?;
        let index = self.index()?;
        checkout::refuse_unmerged(&index)?;
        if self.merge_state()?.is_some()
            || dir.kind(b"CHERRY_PICK_HEAD")?.is_some()
            || (!opts.no_commit && dir.kind(b"REVERT_HEAD")?.is_some())
        {
            return Err(Error::Reference(
                "another merge or replay is in progress".into(),
            ));
        }
        let crate::object::Object::Commit(c) = self.read_object(id)? else {
            return Err(Error::Reference("expected a commit".into()));
        };
        let parent = match (opts.mainline, &c.parents[..]) {
            (None, []) => None,
            (None, [p]) => Some(*p),
            (None, _) => {
                return Err(Error::Reference(alloc::format!(
                    "commit {id} is a merge but no -m option was given."
                )));
            }
            (Some(n), parents) => Some(*n.checked_sub(1).and_then(|i| parents.get(i)).ok_or_else(
                || Error::Reference(alloc::format!("commit {id} does not have parent {n}")),
            )?),
        };
        let head = match self.head_id() {
            Ok(id) => Some(id),
            Err(Error::NotFound(_)) => None,
            Err(e) => return Err(e),
        };
        let empty = || self.history().write(ObjectType::Tree, b"");
        let before = if opts.no_commit {
            crate::tree_builder::write_tree_from_index(self.history(), &index)?
        } else {
            let tree = match head {
                Some(id) => self.commit_tree(&id)?,
                None => empty()?,
            };
            checkout::refuse_staged(self, &index, &tree)?;
            tree
        };
        let parent_tree = match parent {
            Some(id) => self.commit_tree(&id)?,
            None => empty()?,
        };
        let originally_empty = parent_tree == c.tree;
        if opts.fast_forward && !opts.no_commit && opts.kind == ReplayKind::Pick && parent == head {
            self.plan_trees(Some(&before), &c.tree, CheckoutMode::Safe, false)?
                .apply_locked(self, lock)?;
            self.move_head(head.as_ref(), id, "cherry-pick: fast-forward")?;
            return Ok(ReplayStep {
                head,
                before,
                originally_empty,
                fast_forwarded: true,
                merged: TreeMerge {
                    tree: c.tree,
                    conflicts: Vec::new(),
                    messages: Vec::new(),
                    message_paths: Vec::new(),
                    message_details: Vec::new(),
                    rename_limit_needed: None,
                },
            });
        }
        let parent_name = [b"parent of ".as_slice(), opts.label].concat();
        let (base, theirs, ancestor, label) = match opts.kind {
            ReplayKind::Pick => (parent, c.tree, &parent_name[..], opts.label),
            ReplayKind::Revert => (Some(*id), parent_tree, opts.label, &parent_name[..]),
        };
        let mut options = MergeOptions::new(label).with_ancestor_name(Some(ancestor));
        options.favor = opts.favor;
        let merged = self.merge_histories(base.as_slice(), &before, &theirs, &options)?;
        let mut plan = self.plan_trees(Some(&before), &merged.tree, CheckoutMode::Safe, false)?;
        let mut prepared = message.to_vec();
        if !merged.conflicts.is_empty() {
            let unmerged: Vec<_> = merged
                .conflicts
                .iter()
                .filter(|c| c.stages.iter().any(Option::is_some))
                .cloned()
                .collect();
            plan.add_conflicts(self, &unmerged)?;
            if !prepared.ends_with(b"\n") {
                prepared.push(b'\n');
            }
            prepared.extend_from_slice(b"\n# Conflicts:\n");
            for c in unmerged {
                prepared.extend_from_slice(b"#\t");
                prepared.extend_from_slice(&c.path);
                prepared.push(b'\n');
            }
        }
        dir.write_atomic(b"MERGE_MSG", &prepared, 0o666)?;
        dir.write_atomic(
            b"AUTO_MERGE",
            alloc::format!("{}\n", merged.tree).as_bytes(),
            0o666,
        )?;
        if !opts.sequenced && (!opts.no_commit || opts.kind == ReplayKind::Revert) {
            dir.write_atomic(
                opts.kind.marker().as_bytes(),
                alloc::format!("{id}\n").as_bytes(),
                0o666,
            )?;
        }
        plan.apply_locked(self, lock)?;
        Ok(ReplayStep {
            head,
            before,
            originally_empty,
            fast_forwarded: false,
            merged,
        })
    }

    /// Publish a clean replay result, using the original parent as the
    /// expected value of HEAD. Use the original author for a cherry-pick.
    pub fn commit_replay(
        &self,
        kind: ReplayKind,
        step: &ReplayStep,
        message: &[u8],
        author: Signature,
        committer: Signature,
    ) -> Result<ObjectId> {
        if step.fast_forwarded || !step.merged.conflicts.is_empty() {
            return Err(Error::Reference(
                "replay has no clean commit to publish".into(),
            ));
        }
        let commit = Commit {
            tree: step.merged.tree,
            parents: step.head.into_iter().collect(),
            author,
            committer,
            extra_headers: Vec::new(),
            message: message.to_vec(),
        };
        let new = self
            .history()
            .write(ObjectType::Commit, &commit.serialize())?;
        let summary =
            String::from_utf8_lossy(message.split(|&c| c == b'\n').next().unwrap_or_default());
        self.move_head(
            step.head.as_ref(),
            &new,
            &alloc::format!("{}: {summary}", kind.command()),
        )?;
        self.clear_merge_state()?;
        Ok(new)
    }
}

impl Repository {
    /// Restore a saved index tree after a no-commit replay. Preserve local
    /// edits outside its changes, as for `reset --merge`, without moving HEAD.
    pub fn restore_replay_index(&self, tree: &ObjectId) -> Result<()> {
        let lock = self.lock_index()?;
        self.plan_reset_merge(tree)?.apply_locked(self, lock)?;
        self.clear_merge_state()
    }
}
