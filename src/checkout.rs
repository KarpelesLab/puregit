//! Moving the work tree and index from one commit's tree to another without
//! losing local work.
//!
//! This is the one place that implements git's *two-way switch* (the "Two Tree
//! Merge" of `git-read-tree(1)`), and everything that replaces the work tree
//! goes through it: `checkout`, `switch`, fast-forward and clean merges, and
//! `reset --hard`.
//!
//! # The rules
//!
//! Every path is looked at in four places: the tree being left (`HEAD`), the
//! target tree, the index, and the work tree.
//!
//! - A path that is **the same in both trees** is left alone entirely: neither
//!   its index entry nor its file is touched, so staged and unstaged changes —
//!   deletions included — are carried over to the new branch.
//! - A path that **differs** is updated only if nothing of the user's is lost:
//!   its index entry must match the old tree and its file must match the index
//!   entry (a file that is simply missing loses nothing). An index entry that
//!   already matches the *target* is kept as it is, file and all.
//! - An **untracked** file or directory where something must be written blocks
//!   the switch, unless the ignore rules exclude it: like git, ignored files are
//!   considered expendable.
//!
//! In three corners git itself silently discards work, and this module refuses
//! instead: a *staged new* file inside a directory the target replaces by a
//! file, an untracked *symbolic link* standing where a tracked directory was,
//! and a submodule with content whose path the target turns into a file.
//!
//! # Verify first, then touch
//!
//! [`Repository::plan_switch`] does all the checking and collects **every**
//! offending path; it changes nothing. Only the [`SwitchPlan`] it returns can
//! modify the work tree and index, with [`SwitchPlan::apply`]. Callers move refs
//! and write reflogs around `apply`, so that a refusal always leaves the
//! repository exactly as it was.
//!
//! All work-tree access is through [`WorkDir`], beneath the root and with
//! symbolic links refused.

mod restore;
mod sparse;
mod stash;
pub use restore::{RestoreOptions, RestoreSource};
pub use sparse::SparsePlan;
pub use stash::{StashEntry, StashOptions};

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use toctou::oscall::fs::FileType;

use crate::config::Config;
use crate::convert::SafeCrlf;
use crate::error::{Error, ObjectKindHint, Overwrites, Result};
use crate::ignore::Ignore;
use crate::index::{EXT_INTENT_TO_ADD, EXT_SKIP_WORKTREE, Index, IndexEntry, is_safe_index_path};
use crate::lfs::Pointer;
use crate::object::tree::FileMode;
use crate::object::{Object, ObjectType};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::repository::conversion::{AtPath, Clean, Converter, SmudgeQueue};
use crate::repository::submodule::{IgnoreSubmodules, SubmoduleRules};
use crate::repository::{Repository, mode_bits};
use crate::worktree_fs::{WorkDir, WorkEntry};

/// What to do about local work that is in the way of a switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum CheckoutMode {
    /// Carry local changes over where possible and refuse, with
    /// [`Error::WouldOverwrite`], where not (`git checkout <branch>`).
    #[default]
    Safe,
    /// Throw away changes to *tracked* files, staged or not, but still refuse to
    /// overwrite untracked files (`git switch --discard-changes`).
    DiscardChanges,
    /// Overwrite whatever is in the way, untracked files included
    /// (`git checkout --force`, `git reset --hard`).
    Force,
}

/// How a tracked path differs from `HEAD`: see [`Repository::local_changes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LocalChange {
    /// Tracked now, but not in `HEAD`.
    Added,
    /// Content or executable bit differ.
    Modified,
    /// In `HEAD`, but gone from the index or the work tree.
    Deleted,
    /// A file became a symbolic link, or the reverse.
    TypeChanged,
}

/// A tree flattened to path → (mode, id).
type FlatTree = BTreeMap<Vec<u8>, (FileMode, ObjectId)>;

/// A verified switch, ready to be carried out: see
/// [`Repository::plan_switch`].
///
/// It describes the repository as it was when verified; apply it right away.
#[derive(Debug)]
#[must_use = "a plan does nothing until it is applied"]
pub struct SwitchPlan {
    /// Tracked paths to remove; the flag marks a gitlink (a directory, removed
    /// only when empty).
    remove: Vec<(Vec<u8>, bool)>,
    /// Paths to (re)write from the target tree.
    write: Vec<(Vec<u8>, FileMode, ObjectId)>,
    /// The index afterwards.
    index: Index,
    /// The target tree, whose attributes decide how files are written.
    tree: ObjectId,
}

impl SwitchPlan {
    /// Makes the index record `conflicts` at the paths concerned, instead of
    /// the target tree's version (which has conflict markers in it, or is one
    /// side's). Fails if our version of such a path has uncommitted changes:
    /// the plan may not overwrite them, but aborting the merge would.
    pub(crate) fn add_conflicts(
        &mut self,
        repo: &Repository,
        conflicts: &[crate::merge::Conflict],
    ) -> Result<()> {
        let paths: BTreeSet<&[u8]> = conflicts.iter().map(|c| &c.path[..]).collect();
        let wd = open_work_dir(repo)?;
        let compare = WorkCompare::new(repo)?;
        let mut changed = Vec::new();
        let index = repo.index()?;
        for e in &index.entries {
            if !paths.contains(&e.path[..]) || is_gitlink(e) {
                continue;
            }
            if let Some(file) = wd.read(&e.path)?
                && !compare.entry_matches(index.read_from, e, &file)?
            {
                changed.push(e.path.clone());
            }
        }
        if !changed.is_empty() {
            return Err(Error::WouldOverwrite(alloc::boxed::Box::new(Overwrites {
                local_changes: changed,
                ..Overwrites::default()
            })));
        }
        self.index.entries.retain(|e| !paths.contains(&e.path[..]));
        for c in conflicts {
            for (stage, version) in (1..).zip(c.stages) {
                if let Some((mode, id)) = version {
                    self.index.entries.push(IndexEntry {
                        stage,
                        ..fresh_entry(&c.path, mode, id)
                    });
                }
            }
        }
        Ok(())
    }

    /// Updates the work tree, then the index. No ref is touched.
    pub fn apply(self, repo: &Repository) -> Result<()> {
        self.apply_locked(repo, repo.lock_index()?)
    }

    /// Prepare the entire index before the first work tree change. Leave the
    /// previous index in place until all work tree writes have succeeded.
    pub(crate) fn apply_locked(
        self,
        repo: &Repository,
        mut lock: crate::repository::IndexLock<'_>,
    ) -> Result<()> {
        let wd = open_work_dir(repo)?;
        lock.prepare(&self.index)?;
        // Removals come first: they make room for files that take a removed
        // directory's place (and the reverse), and on a case-insensitive file
        // system a rename `F` → `f` must not delete the file just written.
        for (path, gitlink) in &self.remove {
            let gone = if *gitlink {
                wd.remove_empty_dir(path)?
            } else {
                match wd.kind(path)? {
                    None => true,
                    // Not the file git tracked: leave it be.
                    Some(FileType::Directory) => false,
                    Some(_) => wd.remove_file(path)?,
                }
            };
            if gone {
                wd.remove_empty_parents(path);
            }
        }
        // Loaded now that the old tree's `.gitattributes` are out of the way.
        if self.write.is_empty() {
            return lock.publish();
        }
        let converter = Converter::for_checkout(repo, &self.tree, &wd)?;
        let wd = wd.with_symlinks(converter.symlinks());
        let filemode = core_bool(repo, "filemode", cfg!(unix))?;
        // The entries kept from before with something to say about their file.
        let kept: BTreeMap<&[u8], &IndexEntry> = (self.index.entries.iter())
            .filter(|e| e.stage == 0 && e.mtime.0 != 0)
            .map(|e| (&e.path[..], e))
            .collect();
        let mut queue = SmudgeQueue::new(&converter);
        for (path, mode, id) in &self.write {
            let entry = kept.get(&path[..]).map(|e| (self.index.read_from, *e));
            if is_checked_out(&converter, &wd, path, *mode, id, filemode, entry)? {
                continue;
            }
            // Whatever still occupies the path was cleared for removal when
            // the plan was made: a stale file where a directory must go, ...
            if let Some((parent, _)) = blocking_parent(&wd, path)? {
                wd.remove_file(parent)?;
            }
            match (wd.kind(path)?, mode) {
                (Some(FileType::Directory), FileMode::Gitlink) => continue,
                (Some(FileType::Directory), _) => wd.remove_dir_all(path)?,
                (Some(_), FileMode::Gitlink) => {
                    wd.remove_file(path)?;
                }
                _ => {}
            }
            crate::worktree::write_path(repo, &wd, &mut queue, *mode, id, path)?;
        }
        queue.finish(|path, mode, _, bytes| {
            converter.write_regular(&wd, &path, &bytes, mode).map(drop)
        })?;
        lock.publish()
    }
}

impl Repository {
    /// Verifies that the work tree and index can be moved from commit `from`
    /// (`None`: an unborn branch, the empty tree) to commit `to`, and returns
    /// the plan that does it. Nothing is modified, whatever the outcome.
    ///
    /// Fails with [`Error::WouldOverwrite`], listing every path in the way, if
    /// `mode` does not permit losing what the switch would destroy. See the
    /// [module docs](self) for the rules.
    pub fn plan_switch(
        &self,
        from: Option<&ObjectId>,
        to: &ObjectId,
        mode: CheckoutMode,
    ) -> Result<SwitchPlan> {
        let from = match from {
            Some(id) => Some(self.commit_tree(id)?),
            None => None,
        };
        let to = self.commit_tree(to)?;
        // With no index file at all (`clone --no-checkout`) nothing was ever
        // checked out, as opposed to everything having been removed.
        let initial = !self.git_path("index").exists();
        self.plan_trees(from.as_ref(), &to, mode, initial)
    }

    /// [`plan_switch`](Self::plan_switch) between two *trees*. When `initial`,
    /// paths missing from the index are to be written rather than taken for
    /// staged deletions.
    pub(crate) fn plan_trees(
        &self,
        from: Option<&ObjectId>,
        to: &ObjectId,
        mode: CheckoutMode,
        initial: bool,
    ) -> Result<SwitchPlan> {
        let target = crate::walk::flatten_tree(self.history(), to)?;
        // These names become paths on disk and in the index; a tree from a
        // hostile remote is turned away before anything is touched.
        if let Some(bad) = target.keys().find(|p| !is_safe_index_path(p)) {
            return Err(Error::Unsupported(alloc::format!(
                "checkout: unsafe tree entry name {:?}",
                String::from_utf8_lossy(bad)
            )));
        }
        let old = match from {
            Some(id) => crate::walk::flatten_tree(self.history(), id)?,
            None => FlatTree::new(),
        };
        let index = self.index()?;
        let mut planner = Planner::new(self, old, target, &index)?;
        if mode == CheckoutMode::Safe {
            planner.two_way(&index, initial)?;
        } else {
            planner.one_way(&index, mode)?;
        }
        planner.finish(index, to)
    }

    /// The plan that undoes a merge in progress (`git reset --merge`): what
    /// differs between the index and `to`, the tree merged into, goes back to
    /// the latter, and everything else stays as it is.
    pub fn plan_reset_merge(&self, to: &ObjectId) -> Result<SwitchPlan> {
        let target = crate::walk::flatten_tree(self.history(), to)?;
        if target.keys().any(|path| !is_safe_index_path(path)) {
            return Err(Error::Unsupported("reset: unsafe tree entry".into()));
        }
        let index = self.index()?;
        let mut planner = Planner::new(self, FlatTree::new(), target, &index)?;
        planner.undo_merge(&index)?;
        planner.finish(index, to)
    }

    /// The tracked paths whose index entry or work-tree file differs from
    /// `HEAD`, sorted by path: what `git checkout` lists (`M\tfile`) as carried
    /// over. An intent-to-add entry counts as added.
    pub fn local_changes(&self) -> Result<Vec<(Vec<u8>, LocalChange)>> {
        let head = match self.head_id() {
            Ok(id) => crate::walk::flatten_tree(self.history(), &self.commit_tree(&id)?)?,
            Err(Error::NotFound(_)) => FlatTree::new(),
            Err(e) => return Err(e),
        };
        let index = self.index()?;
        let wd = open_work_dir(self)?;
        let compare = WorkCompare::new(self)?;
        let default = IgnoreSubmodules::configured(&self.effective_config()?)?;
        let rules = SubmoduleRules::new(self, &wd, None, default)?;
        let mut out = Vec::new();
        let tracked: BTreeSet<&[u8]> = index.entries.iter().map(|e| &e.path[..]).collect();
        for path in head.keys().filter(|p| !tracked.contains(&p[..])) {
            out.push((path.clone(), LocalChange::Deleted));
        }
        for e in index.entries.iter().filter(|e| e.stage == 0) {
            let staged = (FileMode::from_mode_bits(e.mode)?, e.id);
            let base = head.get(&e.path);
            if is_gitlink(e)
                && rules.at(&e.path) == IgnoreSubmodules::All
                && base.is_none_or(|(mode, _)| *mode == FileMode::Gitlink)
            {
                continue;
            }
            if is_gitlink(e) && !e.assume_valid && base == Some(&staged) {
                let change = match wd.kind(&e.path)? {
                    None => Some(LocalChange::Deleted),
                    Some(FileType::Directory) => {
                        // One that cannot be looked into does not stop this.
                        let change = self.submodule_change(&e.path, &e.id, rules.at(&e.path));
                        change.ok().flatten().map(|_| LocalChange::Modified)
                    }
                    Some(_) => Some(LocalChange::TypeChanged),
                };
                out.extend(change.map(|c| (e.path.clone(), c)));
                continue;
            }
            // The user asked for the work tree not to be consulted for these
            // two; a staged gitlink is a change whatever its directory holds.
            let unchecked = e.assume_valid
                || e.extended_flags & EXT_SKIP_WORKTREE != 0
                || staged.0 == FileMode::Gitlink;
            let (mode, clean) = if unchecked {
                (staged.0, true)
            } else {
                match wd.read(&e.path)? {
                    Some(file) => {
                        let clean = !is_intent_to_add(e)
                            && compare.entry_matches(index.read_from, e, &file)?;
                        // Where the file system cannot express the mode, the
                        // recorded one stands.
                        let mode = if compare.modes_agree(staged.0, file.mode) {
                            staged.0
                        } else {
                            file.mode
                        };
                        (mode, clean)
                    }
                    None if base.is_some() => {
                        out.push((e.path.clone(), LocalChange::Deleted));
                        continue;
                    }
                    None => continue,
                }
            };
            let change = match base {
                None => LocalChange::Added,
                Some(b) if clean && *b == staged => continue,
                Some((m, _)) if kind_of(*m) != kind_of(mode) => LocalChange::TypeChanged,
                Some(_) => LocalChange::Modified,
            };
            out.push((e.path.clone(), change));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// The tracked files whose work-tree state differs from the index, by path:
    /// what `git diff` compares the index (or a commit) with. `None` means the
    /// file is gone; otherwise the value is what staging the file now would
    /// record. Only paths accepted by `select` are looked at.
    ///
    /// Files are read the way git stages them, and race-free: a symbolic link
    /// is its target text, content goes through the Git LFS clean filter (a
    /// correctly expanded LFS file is therefore unchanged, and a modified one
    /// yields its new pointer) and has its line endings and encoding converted
    /// (see [`crate::convert`]), and a path that is not a file, or lies behind
    /// a symlinked directory, is gone. Nothing is written, not even to the LFS
    /// store. Line endings that would not survive are reported to the [notice
    /// handler](Self::set_notice_handler), even with `core.safecrlf=true`.
    /// Modes count as far as `core.filemode` and the platform allow.
    ///
    /// - An intent-to-add entry (`git add -N`) is always reported, since the
    ///   index holds no content for it.
    /// - A path with conflicts is compared with our side (stage 2) or, without
    ///   one, with its first stage.
    /// - An entry marked assume-unchanged, or left out by a sparse checkout, is
    ///   taken as unchanged; a submodule only counts when its directory is
    ///   missing.
    pub fn work_tree_changes(
        &self,
        select: impl Fn(&[u8]) -> bool,
    ) -> Result<BTreeMap<Vec<u8>, Option<WorkFile>>> {
        self.compare_work_files(&self.index()?, None, select)
    }

    /// Read one snapshot of the index and compare the selected working files
    /// to it for reporting. Reuse exact, non-racy metadata as in status.
    /// Before overwriting files use [`Self::work_tree_changes`] instead,
    /// which checks content even if the cached metadata looks valid.
    pub fn work_tree_diff(&self, select: impl Fn(&[u8]) -> bool) -> Result<(Index, WorkChanges)> {
        let (index, written) = self.timed_index()?;
        let changes = self.compare_work_files(&index, written, select)?;
        Ok((index, changes))
    }

    fn compare_work_files(
        &self,
        index: &Index,
        written: Option<std::time::Duration>,
        select: impl Fn(&[u8]) -> bool,
    ) -> Result<WorkChanges> {
        use crate::worktree_fs::WorkRead;
        let wd = open_work_dir(self)?;
        let compare = WorkCompare::new(self)?;
        let mut out = BTreeMap::new();
        for stages in index.entries.chunk_by(|a, b| a.path == b.path) {
            let e = stages.iter().find(|e| e.stage == 2).unwrap_or(&stages[0]);
            let path = e.path.as_slice();
            if !select(path) {
                continue;
            }
            if e.assume_valid {
                continue;
            }
            if is_gitlink(e) {
                if wd.kind(path)? != Some(FileType::Directory) {
                    out.insert(path.to_vec(), None);
                }
                continue;
            }
            // An unreadable file counts as missing, as in `status`.
            let file = match compare.read_compared(&wd, e, index.read_from, true, |meta| {
                e.stage == 0 && crate::status::trusted_stat(e, written, meta)
            }) {
                Ok(WorkRead::Unchanged | WorkRead::Compared { matches: true, .. }) => continue,
                Ok(WorkRead::Entry(file)) => file,
                _ => {
                    if e.extended_flags & EXT_SKIP_WORKTREE == 0 {
                        out.insert(path.to_vec(), None);
                    }
                    continue;
                }
            };
            let recorded = FileMode::from_mode_bits(e.mode)?;
            if !is_intent_to_add(e) && compare.entry_matches(index.read_from, e, &file)? {
                continue;
            }
            let mode = if compare.modes_agree(recorded, file.mode) {
                recorded
            } else {
                file.mode
            };
            let content = compare.cleaned(path, file, Some(e))?;
            let id = crate::hash::hash_object(self.algo(), ObjectType::Blob, &content);
            out.insert(path.to_vec(), Some(WorkFile { mode, id, content }));
        }
        Ok(out)
    }

    /// The tree id of a commit.
    pub(crate) fn commit_tree(&self, commit_id: &ObjectId) -> Result<ObjectId> {
        match self.read_object(commit_id)? {
            Object::Commit(c) => Ok(c.tree),
            other => Err(Error::UnexpectedType {
                expected: ObjectType::Commit,
                actual: other.object_type(),
            }),
        }
    }
}

/// Fails if the index has unmerged entries: nothing can be switched or merged
/// until those are resolved.
pub(crate) fn refuse_unmerged(index: &Index) -> Result<()> {
    let unmerged: BTreeSet<&Vec<u8>> = index
        .entries
        .iter()
        .filter(|e| e.stage != 0)
        .map(|e| &e.path)
        .collect();
    if unmerged.is_empty() {
        return Ok(());
    }
    Err(Error::WouldOverwrite(alloc::boxed::Box::new(Overwrites {
        unmerged: unmerged.into_iter().cloned().collect(),
        ..Overwrites::default()
    })))
}

/// Fails unless the index is exactly `tree`: a true (non-fast-forward) merge
/// records the index as the merge result, so anything staged beforehand would
/// be swallowed by the merge commit.
pub(crate) fn refuse_staged(repo: &Repository, index: &Index, tree: &ObjectId) -> Result<()> {
    let mut head = crate::walk::flatten_tree(repo.history(), tree)?;
    let mut staged = BTreeSet::new();
    for e in &index.entries {
        if head.remove(&e.path) != entry_value(e)? {
            staged.insert(e.path.clone());
        }
    }
    staged.extend(head.into_keys());
    if staged.is_empty() {
        return Ok(());
    }
    Err(Error::WouldOverwrite(alloc::boxed::Box::new(Overwrites {
        staged: staged.into_iter().collect(),
        ..Overwrites::default()
    })))
}

/// The state of one verification: what was found in the way, and what is to be
/// done if nothing was.
struct Planner<'a> {
    repo: &'a Repository,
    wd: WorkDir,
    old: FlatTree,
    target: FlatTree,
    /// Every path in the index, at any stage.
    tracked: BTreeSet<Vec<u8>>,
    /// On a case-insensitive file system (`core.ignorecase`), the case-folded
    /// paths about to be removed: looking up a new `f` finds the old, tracked
    /// `F`, which is not an untracked file in the way.
    aliases: Option<BTreeSet<Vec<u8>>>,
    compare: WorkCompare<'a>,
    sparse: Option<crate::sparse::Sparse>,
    /// When the index was written ([`Index::read_from`]).
    written: Option<u32>,
    /// The ignore rules, loaded only once something untracked turns up.
    ignore: Option<Ignore>,

    local: BTreeSet<Vec<u8>>,
    directories: BTreeSet<Vec<u8>>,
    overwritten: BTreeSet<Vec<u8>>,
    removed: BTreeSet<Vec<u8>>,

    remove: Vec<(Vec<u8>, bool)>,
    write: Vec<(Vec<u8>, FileMode, ObjectId)>,
    entries: Vec<IndexEntry>,
}

impl<'a> Planner<'a> {
    fn new(repo: &'a Repository, old: FlatTree, target: FlatTree, index: &Index) -> Result<Self> {
        let tracked: BTreeSet<Vec<u8>> = index.entries.iter().map(|e| e.path.clone()).collect();
        let aliases = core_bool(repo, "ignorecase", false)?.then(|| {
            tracked
                .iter()
                .filter(|p| !target.contains_key(&p[..]))
                .map(|p| p.to_ascii_lowercase())
                .collect()
        });
        Ok(Planner {
            repo,
            wd: open_work_dir(repo)?,
            old,
            target,
            tracked,
            aliases,
            compare: WorkCompare::new(repo)?,
            sparse: repo.sparse_checkout()?,
            written: index.read_from,
            ignore: None,
            local: BTreeSet::new(),
            directories: BTreeSet::new(),
            overwritten: BTreeSet::new(),
            removed: BTreeSet::new(),
            remove: Vec::new(),
            write: Vec::new(),
            entries: Vec::new(),
        })
    }

    /// [`CheckoutMode::Safe`]: git's two-way switch.
    fn two_way(&mut self, index: &Index, initial: bool) -> Result<()> {
        refuse_unmerged(index)?;
        let entries: BTreeMap<&[u8], &IndexEntry> =
            index.entries.iter().map(|e| (&e.path[..], e)).collect();
        let mut paths: BTreeSet<Vec<u8>> = self.tracked.clone();
        paths.extend(self.old.keys().cloned());
        paths.extend(self.target.keys().cloned());

        for path in &paths {
            let old = self.old.get(path).copied();
            let new = self.target.get(path).copied();
            if self.outside(path) && self.wd.kind(path)?.is_none() {
                let entry = entries.get(&path[..]).copied();
                let staged = entry.map(entry_value).transpose()?.flatten();
                if old == new && !initial {
                    if let Some(e) = entry {
                        self.entries.push(e.clone());
                    }
                } else if staged != old && staged != new && !initial {
                    self.local.insert(path.clone());
                } else if let Some((mode, id)) = new {
                    self.skip(path, mode, id);
                }
                continue;
            }
            let Some(&entry) = entries.get(&path[..]) else {
                match (old, new) {
                    // Deleted from the index: the same in both trees, so the
                    // deletion is carried over.
                    (o, n) if o == n && !initial => {}
                    (Some(_), Some(_)) if !initial => {
                        self.local.insert(path.clone());
                    }
                    (_, Some((mode, id))) => {
                        self.check_untracked(path, mode)?;
                        self.write(path, mode, id);
                    }
                    (_, None) => self.check_left_behind(path)?,
                }
                continue;
            };
            let staged = entry_value(entry)?;
            if old == new || (new.is_some() && staged == new) {
                self.check_kept(path);
                self.entries.push(entry.clone());
            } else if old.is_none() || staged != old {
                self.local.insert(path.clone());
            } else if self.check_unmodified(entry, new.is_none())? {
                match new {
                    Some((mode, id)) => {
                        // A submodule about to become a file: its directory
                        // is only expendable if there is nothing in it.
                        if is_gitlink(entry) && mode != FileMode::Gitlink {
                            self.check_untracked(path, mode)?;
                        }
                        self.write(path, mode, id);
                    }
                    None => self.remove.push((path.clone(), is_gitlink(entry))),
                }
            }
        }
        Ok(())
    }

    /// [`CheckoutMode::Force`] and [`CheckoutMode::DiscardChanges`]: make the
    /// index and the tracked files equal to the target whatever they are now.
    /// ([`SwitchPlan::apply`] does not rewrite files that are already right.)
    fn one_way(&mut self, index: &Index, mode: CheckoutMode) -> Result<()> {
        let protect = mode == CheckoutMode::DiscardChanges;
        let mut entries: BTreeMap<&[u8], &IndexEntry> = BTreeMap::new();
        for e in &index.entries {
            let first = entries.insert(&e.path, e).is_none();
            // The user declared the file unchanged, so git does not notice
            // that it was, until it has to replace it; then it stops even
            // when forced.
            if e.assume_valid
                && e.stage == 0
                && entry_value(e)? != self.target.get(&e.path).copied()
            {
                self.check_unmodified(e, !self.target.contains_key(&e.path))?;
            }
            if first && !self.target.contains_key(&e.path) {
                if protect && !is_gitlink(e) && self.has_untracked(&e.path)? {
                    self.directories.insert(e.path.clone());
                }
                self.remove.push((e.path.clone(), is_gitlink(e)));
            }
        }
        for (path, (mode, id)) in self.target.clone() {
            if self.outside(&path) && self.wd.kind(&path)?.is_none() {
                self.skip(&path, mode, id);
                continue;
            }
            let same = match entries.get(&path[..]) {
                Some(e) if e.stage == 0 && entry_value(e)? == Some((mode, id)) => Some(*e),
                _ => None,
            };
            // Outside a sparse checkout: deliberately not in the work tree.
            if let Some(e) = same
                && e.extended_flags & EXT_SKIP_WORKTREE != 0
            {
                self.entries.push(e.clone());
                continue;
            }
            if protect {
                self.check_untracked(&path, mode)?;
            }
            self.entries.push(match same {
                Some(e) => e.clone(),
                None => fresh_entry(&path, mode, id),
            });
            self.write.push((path, mode, id));
        }
        Ok(())
    }

    /// Back to the target after an unfinished merge: an unmerged path is
    /// restored whatever its file contains, a merged or resolved one only if its
    /// file still is what was staged, and the rest is not looked at.
    fn undo_merge(&mut self, index: &Index) -> Result<()> {
        let mut settled = BTreeSet::new();
        for e in &index.entries {
            let target = self.target.get(&e.path).copied();
            if e.stage == 0 && entry_value(e)? == target {
                self.entries.push(e.clone());
                settled.insert(e.path.clone());
                continue;
            }
            let first = settled.insert(e.path.clone());
            if !first || (e.stage == 0 && !self.check_unmodified(e, target.is_none())?) {
                continue;
            }
            match target {
                Some((mode, id)) => self.write(&e.path, mode, id),
                None => self.remove.push((e.path.clone(), is_gitlink(e))),
            }
        }
        for (path, (mode, id)) in self.target.clone() {
            if !settled.contains(&path) {
                self.check_untracked(&path, mode)?;
                self.write(&path, mode, id);
            }
        }
        Ok(())
    }

    /// Turns the findings into a refusal, or the plan. The objects to be
    /// written are checked to exist, so that a damaged or partial repository
    /// does not leave the switch half done.
    fn finish(self, mut index: Index, tree: &ObjectId) -> Result<SwitchPlan> {
        let list = |set: BTreeSet<Vec<u8>>| set.into_iter().collect::<Vec<_>>();
        let refusal = Overwrites {
            unmerged: Vec::new(),
            staged: Vec::new(),
            local_changes: list(self.local),
            directories: list(self.directories),
            untracked_overwritten: list(self.overwritten),
            untracked_removed: list(self.removed),
        };
        if refusal.paths().next().is_some() {
            return Err(Error::WouldOverwrite(alloc::boxed::Box::new(refusal)));
        }
        self.repo.prefetch_objects(
            self.write
                .iter()
                .filter_map(|(_, mode, id)| (*mode != FileMode::Gitlink).then_some(*id)),
        )?;
        for (path, mode, id) in &self.write {
            if ancestors(path).any(|dir| self.target.contains_key(dir)) {
                return Err(Error::Unsupported(alloc::format!(
                    "checkout: {:?} is below a path that is not a directory in the same tree",
                    String::from_utf8_lossy(path)
                )));
            }
            if *mode == FileMode::Gitlink || self.repo.history().contains(id) {
                continue;
            }
            // When forcing, that includes files that may be fine as they are.
            let present = match self.wd.read(path)? {
                Some(file) => self.compare.matches(path, &file, *mode, id)?,
                None => false,
            };
            if !present {
                return Err(Error::NotFound(ObjectKindHint::Object(id.to_hex())));
            }
        }
        index.entries = self.entries;
        Ok(SwitchPlan {
            remove: self.remove,
            write: self.write,
            index,
            tree: *tree,
        })
    }

    fn outside(&self, path: &[u8]) -> bool {
        self.sparse.as_ref().is_some_and(|s| !s.includes(path))
    }

    fn skip(&mut self, path: &[u8], mode: FileMode, id: ObjectId) {
        let mut e = fresh_entry(path, mode, id);
        e.extended_flags |= EXT_SKIP_WORKTREE;
        self.entries.push(e);
    }

    fn write(&mut self, path: &[u8], mode: FileMode, id: ObjectId) {
        self.write.push((path.to_vec(), mode, id));
        self.entries.push(fresh_entry(path, mode, id));
    }

    /// A kept index entry must not collide with the target: a staged file where
    /// the target has a directory, or one inside what the target has as a file.
    fn check_kept(&mut self, path: &[u8]) {
        if ancestors(path).any(|dir| self.target.contains_key(dir)) {
            self.local.insert(path.to_vec());
        }
        let mut below = path.to_vec();
        below.push(b'/');
        if let Some((next, _)) = self.target.range(below.clone()..).next()
            && next.starts_with(&below)
        {
            // Git words this one as an untracked file in the way.
            self.overwritten.insert(path.to_vec());
        }
    }

    /// Checks that the file of `entry`, which matches the old tree, can be
    /// replaced (or, if `deleting`, removed): it must be what the index says, or
    /// missing. Records the problem and returns `false` if not.
    fn check_unmodified(&mut self, entry: &IndexEntry, deleting: bool) -> Result<bool> {
        let path = &entry.path;
        if !is_safe_index_path(path) {
            return Err(Error::Unsupported(alloc::format!(
                "checkout: unsafe index path {:?}",
                String::from_utf8_lossy(path)
            )));
        }
        let ok = match blocking_parent(&self.wd, path)? {
            // The parent directory became a link: the file is gone, and for a
            // deletion that is all there is to it. Writing the file would
            // destroy the link, though.
            Some((_, FileType::Symlink)) => deleting,
            Some(_) => false,
            None => match self.wd.kind(path)? {
                None => true,
                // A submodule: only the recorded commit changes. A deleted one
                // is removed if empty, and otherwise stays behind.
                Some(k) if is_gitlink(entry) => deleting || k == FileType::Directory,
                Some(FileType::Directory) => {
                    if deleting && self.has_untracked(path)? {
                        self.directories.insert(path.clone());
                        return Ok(false);
                    }
                    false
                }
                Some(_) => match self.wd.read(path)? {
                    Some(file) => self.compare.entry_matches(self.written, entry, &file)?,
                    None => false,
                },
            },
        };
        if !ok {
            self.local.insert(path.clone());
        }
        Ok(ok)
    }

    /// Checks that nothing untracked is lost by writing `path` with `mode`:
    /// neither at the path itself, nor below it, nor in place of one of its
    /// parent directories.
    fn check_untracked(&mut self, path: &[u8], mode: FileMode) -> Result<()> {
        if let Some((parent, _)) = blocking_parent(&self.wd, path)? {
            // A tracked file in the parent's place is judged on its own, and
            // so is one whose deletion is staged.
            let judged = self.tracked.contains(parent)
                || (self.old.contains_key(parent) && !self.target.contains_key(parent));
            if !judged && !self.is_ignored(parent, false)? {
                self.overwritten.insert(parent.to_vec());
            }
            return Ok(());
        }
        match self.wd.kind(path)? {
            None => {}
            Some(FileType::Directory) => {
                if mode != FileMode::Gitlink && self.has_untracked(path)? {
                    self.directories.insert(path.to_vec());
                }
            }
            Some(_) => {
                let known = self.tracked.contains(path)
                    || self
                        .aliases
                        .as_ref()
                        .is_some_and(|a| a.contains(&path.to_ascii_lowercase()));
                if !known && !self.is_ignored(path, false)? {
                    self.overwritten.insert(path.to_vec());
                }
            }
        }
        Ok(())
    }

    /// `path` was dropped from the index, and the target does not have it
    /// either, yet a file may still be there (`git rm --cached`). Nothing
    /// would be written, but git refuses: on the target branch the file would
    /// no longer be recognizable as the user's leftover.
    fn check_left_behind(&mut self, path: &[u8]) -> Result<()> {
        // Inside a directory the target turns into a file, it is reported (if
        // at all) as part of that directory.
        if !is_safe_index_path(path) || ancestors(path).any(|dir| self.target.contains_key(dir)) {
            return Ok(());
        }
        match self.wd.kind(path)? {
            None => {}
            Some(FileType::Directory) => {
                if self.has_untracked(path)? {
                    self.directories.insert(path.to_vec());
                }
            }
            Some(_) => {
                if !self.is_ignored(path, false)? {
                    self.removed.insert(path.to_vec());
                }
            }
        }
        Ok(())
    }

    /// Whether `path` is a directory holding anything untracked and not
    /// ignored. A repository nested in it counts, even one without files.
    fn has_untracked(&mut self, path: &[u8]) -> Result<bool> {
        if self.wd.kind(path)? != Some(FileType::Directory) {
            return Ok(false);
        }
        for (name, kind) in self.wd.list_dir(path)? {
            let mut rel = path.to_vec();
            rel.push(b'/');
            rel.extend_from_slice(&name);
            let found = if name == b".git" {
                true
            } else if kind == FileType::Directory {
                !self.is_ignored(&rel, true)? && self.has_untracked(&rel)?
            } else {
                !self.tracked.contains(&rel) && !self.is_ignored(&rel, false)?
            };
            if found {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn is_ignored(&mut self, path: &[u8], is_dir: bool) -> Result<bool> {
        if self.ignore.is_none() {
            self.ignore = Some(self.repo.ignore()?);
        }
        Ok(self
            .ignore
            .as_ref()
            .is_some_and(|i| i.is_path_ignored(path, is_dir)))
    }
}

/// Opens the repository's work tree, creating its root if it is missing.
fn open_work_dir(repo: &Repository) -> Result<WorkDir> {
    let work = repo
        .work_tree()
        .ok_or_else(|| Error::Io("checkout: bare repository has no work tree".into()))?;
    if !work.is_dir() {
        std::fs::create_dir_all(work)?;
    }
    WorkDir::open(work)
}

/// The repository checked out at the submodule path `path`, if there is one.
pub(crate) fn open_submodule(repo: &Repository, path: &[u8]) -> Option<Repository> {
    repo.submodule(path)
}

/// A boolean `core.<key>` setting of the repository.
fn core_bool(repo: &Repository, key: &str, default: bool) -> Result<bool> {
    Ok(config_bool(&repo.effective_config()?, key, default))
}

fn config_bool(config: &Config, key: &str, default: bool) -> bool {
    match config.get("core", None, key) {
        Some(v) => !["false", "no", "off", "0", ""]
            .iter()
            .any(|f| v.eq_ignore_ascii_case(f)),
        None => default,
    }
}

/// The directories leading to `path`, outermost first.
fn ancestors(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .map(|(at, _)| &path[..at])
}

/// The first of `path`'s parents that exists but is not a directory.
fn blocking_parent<'p>(wd: &WorkDir, path: &'p [u8]) -> Result<Option<(&'p [u8], FileType)>> {
    for dir in ancestors(path) {
        match wd.kind(dir)? {
            Some(FileType::Directory) => {}
            Some(kind) => return Ok(Some((dir, kind))),
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// Whether the file at `path` needs no writing when `id` is checked out with
/// `mode`: because it is already what that would write or, given the index
/// `entry` for it (with the time the index was written), because it is known to
/// be unmodified. It may then differ in its line endings, which git leaves alone
/// as well.
fn is_checked_out(
    converter: &Converter<'_>,
    wd: &WorkDir,
    path: &[u8],
    mode: FileMode,
    id: &ObjectId,
    filemode: bool,
    entry: Option<(Option<u32>, &IndexEntry)>,
) -> Result<bool> {
    if mode == FileMode::Gitlink {
        return Ok(wd.kind(path)? == Some(FileType::Directory));
    }
    let Some(file) = wd.read(path)? else {
        return Ok(false);
    };
    if !modes_agree(mode, file.mode, filemode, converter.symlinks()) {
        return Ok(false);
    }
    let repo = converter.repo();
    let same = crate::hash::hash_object(repo.algo(), ObjectType::Blob, &file.content) == *id;
    if mode == FileMode::Symlink {
        return Ok(same);
    }
    let at = converter.at(path)?;
    if at.is_noop() {
        return Ok(same);
    }
    if let Some((written, e)) = entry
        && converter.vouched(&at, written, e, &file)
    {
        return Ok(true);
    }
    let blob = if same {
        file.content.clone()
    } else {
        match repo.read_object(id) {
            Ok(Object::Blob(blob)) => blob,
            _ => return Ok(false),
        }
    };
    Ok(converter.smudge(&at, path, blob, id, false)? == file.content)
}

/// A tracked file as staging it now would record it (see
/// [`Repository::work_tree_changes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorkFile {
    /// The mode it would be recorded with.
    pub mode: FileMode,
    /// The id of `content` as a blob.
    pub id: ObjectId,
    /// The content of that blob: the file's own, a link's target, or an LFS
    /// pointer.
    pub content: Vec<u8>,
}

/// Changes since staging, keyed by path. A missing value means a deletion.
pub type WorkChanges = BTreeMap<Vec<u8>, Option<WorkFile>>;

/// Compares work-tree files with what the index records for them, as git does:
/// by the content that staging the file would store, i.e. after the Git LFS
/// clean filter and the conversion of line endings and the like. The settings
/// are read once, and the attribute rules when the first file is compared.
pub(crate) struct WorkCompare<'r> {
    repo: &'r Repository,
    /// `core.filemode`: whether the executable bit means anything here.
    filemode: bool,
    config: Config,
    converter: core::cell::OnceCell<Converter<'r>>,
}

impl<'r> WorkCompare<'r> {
    pub(crate) fn new(repo: &'r Repository) -> Result<Self> {
        let config = repo.effective_config()?;
        Ok(WorkCompare {
            repo,
            filemode: config_bool(&config, "filemode", cfg!(unix)),
            config,
            converter: core::cell::OnceCell::new(),
        })
    }

    /// Stream large regular files that need only an object hash or the
    /// built-in LFS clean step. Other conversions still need their input.
    /// When a diff needs changed bytes, rewind the same handle on mismatch.
    pub(crate) fn read_compared(
        &self,
        wd: &WorkDir,
        entry: &IndexEntry,
        written: Option<u32>,
        need_changed: bool,
        trusted: impl FnOnce(&std::fs::Metadata) -> bool,
    ) -> Result<crate::worktree_fs::WorkRead> {
        use crate::worktree_fs::WorkRead;
        use std::io::Seek;
        wd.read_inspecting(&entry.path, |file, meta| {
            if trusted(meta) {
                return Ok(Some(WorkRead::Unchanged));
            }
            if meta.len() < 128 * 1024
                || entry.stage != 0
                || is_intent_to_add(entry)
                || !matches!(entry.mode, 0o100644 | 0o100755)
            {
                return Ok(None);
            }
            let converter = match self.converter() {
                Ok(cv) => cv,
                Err(_) => return Ok(None),
            };
            let Ok(at) = converter.at(&entry.path) else {
                return Ok(None);
            };
            let mode = crate::worktree::file_mode_of(meta);
            let matches = if !self.modes_agree(FileMode::from_mode_bits(entry.mode)?, mode) {
                Ok(false)
            } else if at.is_noop() {
                crate::hash::hash_object_reader(
                    self.repo.algo(),
                    ObjectType::Blob,
                    meta.len(),
                    &mut *file,
                )
                .map(|id| id == entry.id)
            } else if at.is_lfs() && !converter.has_lfs_extensions() {
                Pointer::from_reader(&mut *file).and_then(|pointer| {
                    Ok(pointer.size == meta.len()
                        && converter.matches_lfs_pointer(&entry.path, &pointer, &entry.id)?)
                })
            } else {
                return Ok(None);
            };
            // On a size race or conversion error fall back to the ordinary
            // read. Older matching stat data can also vouch for a CRLF-only
            // difference after an attributes change (see entry_matches).
            if let Ok(matches) = matches
                && (matches
                    || !(need_changed
                        || at.is_noop() && crate::repository::describes_file(written, entry, meta)))
            {
                return Ok(Some(WorkRead::Compared {
                    matches,
                    metadata: meta.clone(),
                }));
            }
            file.rewind()?;
            Ok(None)
        })
    }

    pub(crate) fn sparse_checkout_enabled(&self) -> bool {
        config_bool(&self.config, "sparsecheckout", false)
    }

    /// Whether `file`, found at the *tracked* path `path`, is unmodified with
    /// respect to a recorded `mode` and `id`. Nothing is written to the LFS
    /// store: only the pointer is computed.
    pub(crate) fn matches(
        &self,
        path: &[u8],
        file: &WorkEntry,
        mode: FileMode,
        id: &ObjectId,
    ) -> Result<bool> {
        self.compare(path, file, mode, id, |_, _| None)
    }

    /// Whether `file` is unmodified with respect to the index entry `e`, from an
    /// index written at the time `written` ([`Index::read_from`]).
    ///
    /// Unlike for [`matches`](Self::matches), a file that would be stored with
    /// other line endings now, because the settings or attributes are not what
    /// they were, passes as unmodified if git would not look at it.
    pub(crate) fn entry_matches(
        &self,
        written: Option<u32>,
        e: &IndexEntry,
        file: &WorkEntry,
    ) -> Result<bool> {
        let mode = FileMode::from_mode_bits(e.mode)?;
        self.compare(&e.path, file, mode, &e.id, |converter, at| {
            if converter.vouched(at, written, e, file) {
                return Some(true);
            }
            // Spares a file whose filter is not available, and which could
            // therefore not be compared, from being an error.
            let resized = e.size != 0 && u64::from(e.size) != file.metadata.len();
            (at.needs_filter() && resized).then_some(false)
        })
    }

    fn compare(
        &self,
        path: &[u8],
        file: &WorkEntry,
        mode: FileMode,
        id: &ObjectId,
        verdict: impl Fn(&Converter<'_>, &AtPath) -> Option<bool>,
    ) -> Result<bool> {
        if !self.modes_agree(mode, file.mode) {
            return Ok(false);
        }
        let is = |content: &[u8]| {
            crate::hash::hash_object(self.repo.algo(), ObjectType::Blob, content) == *id
        };
        // Without symbolic links, the file in place of one is not converted
        // either.
        if [mode, file.mode].contains(&FileMode::Symlink) {
            return Ok(is(&file.content));
        }
        let converter = self.converter()?;
        let at = converter.at(path)?;
        if at.is_noop() {
            return Ok(is(&file.content) || verdict(converter, &at) == Some(true));
        }
        // An empty file is staged as it is, but is also what a pointer to
        // empty content is checked out as: not a change either.
        if at.is_lfs() && file.content.is_empty() {
            return Ok(is(b"") || is(&Pointer::for_content(b"").serialize()));
        }
        if let Some(unmodified) = verdict(converter, &at) {
            return Ok(unmodified);
        }
        let how = Clean::compare(Some(id));
        Ok(is(&converter.clean(
            &at,
            path,
            (&file.content[..]).into(),
            how,
        )?))
    }

    /// The content staging `file` would store: the LFS pointer for a file the
    /// attributes route through Git LFS, else the file with its line endings and
    /// the like converted. A file that still holds a pointer (its object was
    /// never fetched) stays that pointer. `path` must be in the index.
    ///
    /// If the file has been compared with an index entry `e`, that is to be
    /// given; what the user should know of its line endings is reported then.
    pub(crate) fn cleaned(
        &self,
        path: &[u8],
        file: WorkEntry,
        e: Option<&IndexEntry>,
    ) -> Result<Vec<u8>> {
        let link = e.is_some_and(|e| e.mode & 0o170000 == 0o120000);
        if link || file.mode == FileMode::Symlink {
            return Ok(file.content);
        }
        let converter = self.converter()?;
        let safe_crlf = match (e, converter.settings.safe_crlf) {
            (None, _) | (_, SafeCrlf::Off) => SafeCrlf::Off,
            _ => SafeCrlf::Warn,
        };
        let how = Clean {
            safe_crlf,
            // The comparison has reported it.
            quiet: e.is_some_and(|e| !is_intent_to_add(e)),
            ..Clean::compare(e.map(|e| &e.id))
        };
        let content = converter.clean(&converter.at(path)?, path, file.content.into(), how)?;
        Ok(content.into_owned())
    }

    /// Whether a checked-out link must be a native symlink.
    pub(crate) fn symlinks(&self) -> bool {
        config_bool(&self.config, "symlinks", cfg!(unix))
    }

    fn modes_agree(&self, recorded: FileMode, file: FileMode) -> bool {
        modes_agree(
            recorded,
            file,
            self.filemode,
            recorded != FileMode::Symlink || self.symlinks(),
        )
    }

    fn converter(&self) -> Result<&Converter<'r>> {
        if let Some(converter) = self.converter.get() {
            return Ok(converter);
        }
        let index = self.repo.index()?;
        let paths = index.entries.iter().map(|e| &e.path[..]);
        let converter = Converter::for_paths(self.repo, self.config.clone(), Some(&index), paths)?;
        Ok(self.converter.get_or_init(|| converter))
    }
}

/// Whether a file's mode is the recorded one, as far as the platform and
/// `core.filemode` let it tell.
fn modes_agree(recorded: FileMode, file: FileMode, filemode: bool, symlinks: bool) -> bool {
    match (recorded, file) {
        (FileMode::Symlink, FileMode::Symlink) => true,
        // Without symbolic links, a link is checked out as a plain file.
        (FileMode::Symlink, _) => !symlinks,
        (_, FileMode::Symlink) => false,
        (a, b) => !filemode || a == b,
    }
}

/// A mode with the executable bit ignored, to tell a type change from a
/// modification.
fn kind_of(mode: FileMode) -> FileMode {
    match mode {
        FileMode::Executable => FileMode::Regular,
        other => other,
    }
}

fn is_gitlink(e: &IndexEntry) -> bool {
    e.mode & 0o170000 == 0o160000
}

fn is_intent_to_add(e: &IndexEntry) -> bool {
    e.extended_flags & EXT_INTENT_TO_ADD != 0
}

/// What an index entry records, comparable to a tree's entry. An intent-to-add
/// entry records nothing yet, so it equals no tree entry.
fn entry_value(e: &IndexEntry) -> Result<Option<(FileMode, ObjectId)>> {
    if is_intent_to_add(e) {
        // `None` would compare equal to "not in the tree"; no blob has mode
        // `Tree`, so this compares equal to nothing.
        return Ok(Some((FileMode::Tree, e.id)));
    }
    Ok(Some((FileMode::from_mode_bits(e.mode)?, e.id)))
}

/// An index entry for a path just taken from a tree. Its stat fields are zero,
/// which makes git (and `status`) compare the content.
pub fn fresh_entry(path: &[u8], mode: FileMode, id: ObjectId) -> IndexEntry {
    IndexEntry {
        ctime: (0, 0),
        mtime: (0, 0),
        dev: 0,
        ino: 0,
        mode: mode_bits(mode),
        uid: 0,
        gid: 0,
        size: 0,
        id,
        stage: 0,
        assume_valid: false,
        extended_flags: 0,
        path: path.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::Signature;
    use crate::repository::ResetMode;

    fn sig() -> Signature {
        Signature {
            name: b"T".to_vec(),
            email: b"t@e".to_vec(),
            time: 0,
            tz: b"+0000".to_vec(),
        }
    }

    /// A repository where `main` (checked out) and `other` differ: `f` is
    /// modified, `new` added, and the directory `d` becomes a file. Both have
    /// `keep`.
    fn setup(tag: &str) -> (std::path::PathBuf, Repository, ObjectId, ObjectId) {
        let dir = std::env::temp_dir().join(alloc::format!(
            "puregit-switch-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("d")).unwrap();
        let repo = Repository::init(&dir).unwrap();
        for (path, content) in [("f", "1\n"), ("keep", "k\n"), ("d/x", "x\n")] {
            std::fs::write(dir.join(path), content).unwrap();
            repo.add_path(path).unwrap();
        }
        let main = repo.commit(b"main\n", sig(), sig()).unwrap();
        repo.create_branch("other", Some(main)).unwrap();
        repo.checkout("other").unwrap();
        std::fs::remove_dir_all(dir.join("d")).unwrap();
        repo.add_path("d/x").unwrap();
        for (path, content) in [("f", "2\n"), ("new", "n\n"), ("d", "file\n")] {
            std::fs::write(dir.join(path), content).unwrap();
            repo.add_path(path).unwrap();
        }
        let other = repo.commit(b"other\n", sig(), sig()).unwrap();
        let start = match repo.refs().resolve("refs/heads/main") {
            Ok(_) => "main",
            Err(_) => "master",
        };
        repo.checkout(start).unwrap();
        assert!(crate::status::status(&repo).unwrap().is_clean());
        (dir, repo, main, other)
    }

    fn overwrites(e: Error) -> Overwrites {
        match e {
            Error::WouldOverwrite(o) => *o,
            other => panic!("expected a refusal, got {other}"),
        }
    }

    /// Everything a refusal must leave alone.
    fn snapshot(repo: &Repository) -> (Vec<u8>, Vec<u8>, ObjectId, Vec<u8>) {
        let git = |f: &str| std::fs::read(repo.git_dir().join(f)).unwrap_or_default();
        (
            git("index"),
            git("HEAD"),
            repo.head_id().unwrap(),
            git("logs/HEAD"),
        )
    }

    #[test]
    fn refusal_lists_every_path_and_changes_nothing() {
        let (dir, repo, _, other) = setup("refuse");
        std::fs::write(dir.join("f"), b"local\n").unwrap();
        std::fs::write(dir.join("new"), b"untracked\n").unwrap();
        std::fs::write(dir.join("d/u"), b"untracked\n").unwrap();
        let before = snapshot(&repo);

        let err = repo.checkout("other").unwrap_err();
        assert!(err.to_string().contains("f, d, new"), "{err}");
        let o = overwrites(err);
        assert_eq!(o.local_changes, [b"f".to_vec()]);
        assert_eq!(o.untracked_overwritten, [b"new".to_vec()]);
        assert_eq!(o.directories, [b"d".to_vec()]);
        assert_eq!(o.paths().count(), 3);

        // A fast-forward is held to the same rules, before the branch moves.
        let merged = repo.merge(&other, sig(), sig(), b"m\n").unwrap_err();
        assert_eq!(overwrites(merged), o);

        assert_eq!(snapshot(&repo), before);
        assert_eq!(std::fs::read(dir.join("f")).unwrap(), b"local\n");
        assert_eq!(std::fs::read(dir.join("new")).unwrap(), b"untracked\n");
        assert!(dir.join("d/x").exists());

        // Discarding changes still protects the untracked files; forcing does
        // not, and copes with the directory in the way.
        let err = repo.checkout_with("other", CheckoutMode::DiscardChanges);
        let o = overwrites(err.unwrap_err());
        assert!(o.local_changes.is_empty());
        assert_eq!(o.paths().count(), 2);
        assert_eq!(snapshot(&repo), before);
        repo.checkout_with("other", CheckoutMode::Force).unwrap();
        assert_eq!(std::fs::read(dir.join("d")).unwrap(), b"file\n");
        assert!(crate::status::status(&repo).unwrap().is_clean());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_and_staged_changes_are_carried_over() {
        let (dir, repo, _, other) = setup("carry");
        std::fs::write(dir.join("keep"), b"staged\n").unwrap();
        repo.add_path("keep").unwrap();
        let entry = repo.index().unwrap().get(b"keep").unwrap().clone();
        std::fs::write(dir.join("keep"), b"unstaged\n").unwrap();
        repo.checkout("other").unwrap();
        assert_eq!(repo.head_id().unwrap(), other);
        assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"unstaged\n");
        assert_eq!(*repo.index().unwrap().get(b"keep").unwrap(), entry);
        assert_eq!(std::fs::read(dir.join("f")).unwrap(), b"2\n");
        assert_eq!(
            repo.local_changes().unwrap(),
            [(b"keep".to_vec(), LocalChange::Modified)]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn true_merge_refuses_staged_and_modified_files() {
        use crate::merge::MergeOutcome;
        let (dir, repo, _, other) = setup("merge");
        std::fs::write(dir.join("mine"), b"m\n").unwrap();
        repo.add_path("mine").unwrap();
        repo.commit(b"mine\n", sig(), sig()).unwrap();

        std::fs::write(dir.join("keep"), b"staged\n").unwrap();
        repo.add_path("keep").unwrap();
        let before = snapshot(&repo);
        let err = repo.merge(&other, sig(), sig(), b"m\n").unwrap_err();
        assert_eq!(overwrites(err).staged, [b"keep".to_vec()]);
        assert_eq!(snapshot(&repo), before);

        repo.reset(ResetMode::Mixed, &repo.head_id().unwrap())
            .unwrap();
        std::fs::write(dir.join("f"), b"local\n").unwrap();
        let before = snapshot(&repo);
        let err = repo.merge(&other, sig(), sig(), b"m\n").unwrap_err();
        assert_eq!(overwrites(err).local_changes, [b"f".to_vec()]);
        assert_eq!(snapshot(&repo), before);

        let force = CheckoutMode::Force;
        let done = repo.merge_with(&other, sig(), sig(), b"m\n", force);
        assert!(matches!(done.unwrap(), MergeOutcome::Merged(_)));
        assert!(crate::status::status(&repo).unwrap().is_clean());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hard_reset_crosses_file_and_directory_changes() {
        let (dir, repo, main, other) = setup("reset");
        std::fs::write(dir.join("d/untracked"), b"u\n").unwrap();
        std::fs::create_dir_all(dir.join("new/sub")).unwrap();
        repo.reset(ResetMode::Hard, &other).unwrap();
        assert_eq!(std::fs::read(dir.join("d")).unwrap(), b"file\n");
        assert_eq!(std::fs::read(dir.join("new")).unwrap(), b"n\n");
        assert!(crate::status::status(&repo).unwrap().is_clean());
        repo.reset(ResetMode::Hard, &main).unwrap();
        assert_eq!(std::fs::read(dir.join("d/x")).unwrap(), b"x\n");
        assert!(crate::status::status(&repo).unwrap().is_clean());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_lfs_object_in_place_of_its_pointer_is_unmodified() {
        let (dir, repo, main, _) = setup("lfs");
        repo.lfs_track("*.bin").unwrap();
        std::fs::write(dir.join("a.bin"), b"large content\n").unwrap();
        repo.add_path(".gitattributes").unwrap();
        repo.add_path("a.bin").unwrap();
        repo.commit(b"lfs\n", sig(), sig()).unwrap();
        repo.create_branch("old", Some(main)).unwrap();
        assert!(repo.local_changes().unwrap().is_empty());
        repo.checkout("old").unwrap();
        assert!(!dir.join("a.bin").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pointer_no_rule_covers_stays_a_pointer() {
        let (dir, repo, _, _) = setup("lfs-uncovered");
        let pointer = repo.lfs_clean(b"large content\n").unwrap();
        repo.create_branch("pointers", None).unwrap();
        repo.checkout("pointers").unwrap();
        repo.lfs_track("*.bin").unwrap();
        repo.add_path(".gitattributes").unwrap();
        for path in ["a.bin", "a.txt"] {
            std::fs::write(dir.join(path), b"large content\n").unwrap();
        }
        repo.add_path("a.bin").unwrap();
        std::fs::write(dir.join("a.txt"), &pointer).unwrap();
        repo.add_path("a.txt").unwrap();
        let tip = repo.commit(b"pointers\n", sig(), sig()).unwrap();
        let check = |dir: &std::path::Path| {
            let read = |f: &str| std::fs::read(dir.join(f)).unwrap();
            assert_eq!(read("a.bin"), b"large content\n");
            assert_eq!(read("a.txt"), pointer);
        };
        // Away with the expanded file unmodified, and back: the rules come
        // from the branch being checked out.
        repo.checkout("other").unwrap();
        assert!(!dir.join("a.bin").exists() && !dir.join(".gitattributes").exists());
        repo.checkout("pointers").unwrap();
        check(&dir);
        assert!(repo.local_changes().unwrap().is_empty());
        // A real modification is still one.
        std::fs::write(dir.join("a.bin"), b"edited\n").unwrap();
        assert_eq!(
            overwrites(repo.checkout("other").unwrap_err()).local_changes,
            [b"a.bin".to_vec()]
        );
        repo.reset(ResetMode::Hard, &tip).unwrap();
        check(&dir);
        // The whole-tree writer follows the same rules.
        let out = dir.join("export");
        let tree = repo.commit_tree(&tip).unwrap();
        crate::worktree::checkout_tree(&repo, &tree, &out).unwrap();
        check(&out);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lfs_filter_works_on_the_side_of_the_work_tree() {
        // Line endings are converted in the pointer, never in the content.
        let (dir, repo, _, _) = setup("lfs-eol");
        let mut config = repo.config().unwrap();
        config.set("core", None, "autocrlf", "true");
        repo.write_config(&config).unwrap();
        std::fs::write(dir.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        let content = b"a\r\nb\nc\r\n";
        std::fs::write(dir.join("a.bin"), content).unwrap();
        repo.add_path(".gitattributes").unwrap();
        let id = repo.add_path("a.bin").unwrap();
        let pointer = Pointer::for_content(content);
        let blob = pointer.serialize();
        assert_eq!(repo.read_object(&id).unwrap(), Object::Blob(blob.clone()));
        let tip = repo.commit(b"lfs\n", sig(), sig()).unwrap();
        let clean = || repo.local_changes().unwrap().is_empty();
        assert!(clean());

        std::fs::remove_file(dir.join("a.bin")).unwrap();
        repo.reset(ResetMode::Hard, &tip).unwrap();
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), content);
        // Without the object, the pointer is a text file like any other.
        std::fs::remove_dir_all(repo.common_dir().join("lfs")).unwrap();
        std::fs::remove_file(dir.join("a.bin")).unwrap();
        repo.reset(ResetMode::Hard, &tip).unwrap();
        let text = String::from_utf8(blob).unwrap().replace('\n', "\r\n");
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), text.as_bytes());
        assert!(clean());
        assert_eq!(repo.add_path("a.bin").unwrap(), id);
        // Once it can be fetched, the content takes its place.
        let count = repo.lfs_smudge_worktree(|p| {
            assert_eq!(*p, pointer);
            Ok(content.to_vec())
        });
        assert_eq!(count.unwrap(), 1);
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), content);
        assert!(clean());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_case_only_rename_is_not_an_untracked_file() {
        // With `core.ignorecase`, looking up `F` may find the tracked `f`.
        let (dir, repo, _, _) = setup("case");
        let mut config = repo.config().unwrap();
        config.set("core", None, "ignorecase", "true");
        repo.write_config(&config).unwrap();
        repo.create_branch("renamed", None).unwrap();
        repo.checkout("renamed").unwrap();
        repo.mv("keep", "Keep").unwrap();
        repo.commit(b"rename\n", sig(), sig()).unwrap();
        repo.checkout("other").unwrap();
        repo.checkout("renamed").unwrap();
        assert_eq!(std::fs::read(dir.join("Keep")).unwrap(), b"k\n");
        assert!(repo.local_changes().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_object_stops_the_switch_before_it_starts() {
        let (dir, repo, _, _) = setup("missing");
        let id = crate::hash::hash_object(repo.algo(), ObjectType::Blob, b"n\n");
        let hex = id.to_hex();
        let object = repo.git_dir().join("objects").join(&hex[..2]);
        std::fs::remove_file(object.join(&hex[2..])).unwrap();
        let before = snapshot(&repo);
        assert!(matches!(
            repo.checkout("other").unwrap_err(),
            Error::NotFound(_)
        ));
        assert_eq!(snapshot(&repo), before);
        assert_eq!(std::fs::read(dir.join("f")).unwrap(), b"1\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
