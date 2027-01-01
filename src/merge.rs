//! Merging one line of history into another.
//!
//! [`Repository::start_merge`] is `git merge`: fast-forward when possible,
//! otherwise a three-way merge of the trees ([`merge_trees_with`]) that ends in a
//! merge commit or, if there are conflicts, in a **merge in progress**: what
//! merged cleanly is in the work tree and staged, conflicted files have
//! conflict markers and index entries for each version (stages 1 to 3), and the
//! state files git uses are in place (`MERGE_HEAD`, `MERGE_MSG`, `MERGE_MODE`,
//! `ORIG_HEAD`), so that either tool can finish it. From there,
//!
//! - staging a path resolves it, and [`Repository::commit`] concludes the merge
//!   with a commit of both parents,
//! - [`Repository::abort_merge`] goes back to where it started, and
//! - [`Repository::merge_state`] says what is going on.
//!
//! [`Repository::merge`] is the all-or-nothing variant: it does not leave a merge
//! in progress, but reports the conflicting paths with nothing changed.
//!
//! # Safety
//!
//! Before anything is touched, every file the merge would write to is checked
//! for local work, by the same rules as a branch switch (see
//! [`crate::checkout`]). In one respect this is stricter than git, which starts a
//! merge when a conflicted file that keeps our version (a binary file, say) has
//! uncommitted changes: aborting that merge would then discard them.

use alloc::string::String;
use alloc::vec::Vec;

use crate::checkout::{self, CheckoutMode};
use crate::diff::ConflictStyle;
use crate::error::{Error, Result};
use crate::object::{ObjectType, Signature};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::refs::{Expected, Reference};
use crate::rename::RenameOptions;
use crate::repository::Repository;
use crate::repository::conversion::Converter;
use crate::walk;

mod directories;
mod replay;
pub use replay::{ReplayKind, ReplayOptions, ReplayStep};
mod tree;

pub use tree::{
    Conflict, ConflictKind, ContentDriver, DirectoryRenames, DriverInput, MergeMessage,
    Renormalizer, SubmoduleDecider, SubmoduleMerge, TreeMerge, TreeMergeOptions, TreeMergeResult,
    default_merge_renames, merge_trees, merge_trees_with,
};

/// Opt-in execution policy for configured merge drivers. The second argument
/// is the command from Git configuration. No program runs by default.
pub type MergeDriverHandler = alloc::sync::Arc<
    dyn Fn(&Repository, &str, DriverInput<'_>) -> Result<crate::diff::Merge3>
        + Send
        + Sync
        + std::panic::UnwindSafe
        + std::panic::RefUnwindSafe
        + 'static,
>;

impl Repository {
    /// Install or clear a handler for configured external merge drivers.
    pub fn set_merge_driver_handler(&mut self, handler: Option<MergeDriverHandler>) {
        self.merge_driver = handler;
    }
}

/// The outcome of [`Repository::merge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// `HEAD` already contained `theirs`; nothing to do.
    AlreadyUpToDate,
    /// `HEAD` was fast-forwarded to `theirs` (the new tip).
    FastForward(ObjectId),
    /// A merge commit was created with the given id.
    Merged(ObjectId),
    /// The merge conflicted on these paths; no commit was made, and the work
    /// tree, index and refs are as they were.
    Conflicts(Vec<Vec<u8>>),
}

/// When a merge may just move the branch forward (`git merge --ff`, `--no-ff`,
/// `--ff-only`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FastForward {
    /// If `HEAD` has nothing the other side lacks.
    #[default]
    Allowed,
    /// Never: always create a merge commit.
    Never,
    /// Only that: if it is not possible, the merge fails
    /// ([`MergeStatus::NotFastForward`]).
    Only,
}

/// Settings for [`Repository::start_merge`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MergeOptions<'a> {
    /// What the commit merged is called, as in `git merge <name>`: in conflict
    /// markers, messages and the reflog.
    pub name: &'a [u8],
    /// Reflog prefix for a merge run by another operation such as pull.
    pub reflog_action: Option<&'a str>,
    /// Label for the current tree in conflict messages.
    pub our_name: &'a [u8],
    /// Whether to fast-forward.
    pub fast_forward: FastForward,
    /// Create the merge commit if there are no conflicts. Otherwise stop with
    /// the merge in progress (`--no-commit`).
    pub commit: bool,
    /// Merge histories without a common ancestor.
    pub allow_unrelated: bool,
    /// What conflicts show; `None` goes by `merge.conflictStyle`.
    pub style: Option<ConflictStyle>,
    /// Resolve only conflicting content in favor of this side.
    pub favor: Option<crate::diff::Favor>,
    /// Keep our entire tree and record the merge (`-s ours`).
    pub ours: bool,
    /// Stage the result without moving HEAD and prepare this squash message.
    pub squash: Option<&'a [u8]>,
    /// What the ancestor is called in the conflict styles that show it; `None`
    /// for an abbreviated commit id.
    pub ancestor_name: Option<&'a [u8]>,
    /// The user wrote the message. Fast-forwarding makes no use of it, which
    /// the reflog then mentions, as git's does.
    pub explicit_message: bool,
    /// Leave ORIG_HEAD with the enclosing operation, such as rebase.
    pub preserve_orig_head: bool,
}

impl<'a> MergeOptions<'a> {
    /// git's defaults, for a commit known as `name`.
    pub fn new(name: &'a [u8]) -> Self {
        MergeOptions {
            name,
            our_name: b"HEAD",
            reflog_action: None,
            fast_forward: FastForward::Allowed,
            commit: true,
            allow_unrelated: false,
            style: None,
            favor: None,
            ours: false,
            squash: None,
            ancestor_name: None,
            explicit_message: false,
            preserve_orig_head: false,
        }
    }

    /// Sets [`fast_forward`](Self::fast_forward).
    pub fn with_fast_forward(mut self, fast_forward: FastForward) -> Self {
        self.fast_forward = fast_forward;
        self
    }

    /// Sets [`commit`](Self::commit).
    pub fn with_commit(mut self, commit: bool) -> Self {
        self.commit = commit;
        self
    }

    /// Sets [`allow_unrelated`](Self::allow_unrelated).
    pub fn with_allow_unrelated(mut self, allow: bool) -> Self {
        self.allow_unrelated = allow;
        self
    }

    /// Sets [`style`](Self::style).
    pub fn with_style(mut self, style: Option<ConflictStyle>) -> Self {
        self.style = style;
        self
    }

    /// Sets [`ancestor_name`](Self::ancestor_name).
    pub fn with_ancestor_name(mut self, name: Option<&'a [u8]>) -> Self {
        self.ancestor_name = name;
        self
    }

    /// Sets [`explicit_message`](Self::explicit_message).
    pub fn with_explicit_message(mut self, explicit: bool) -> Self {
        self.explicit_message = explicit;
        self
    }
}

/// How far [`Repository::start_merge`] got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MergeStatus {
    /// `HEAD` already contained the commit; nothing to do.
    AlreadyUpToDate,
    /// The branch was moved forward to this commit.
    FastForward(ObjectId),
    /// This merge commit was created.
    Merged(ObjectId),
    /// There were no conflicts, and the merge is in progress, waiting for
    /// [`Repository::commit`] as requested.
    Uncommitted,
    /// The merge is in progress, with conflicts to resolve.
    Conflicted,
    /// [`FastForward::Only`] was asked for, but is not possible. Nothing was
    /// changed.
    NotFastForward,
    /// The histories have no common ancestor. Nothing was changed.
    Unrelated,
    /// A non-final octopus step conflicted. No index or work tree changes.
    OctopusFailed,
}

/// The outcome of [`Repository::start_merge`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MergeReport {
    /// How far it got.
    pub status: MergeStatus,
    /// The conflicts, ordered by path. Those without
    /// [stages](Conflict::stages) do not show in the index: there is nothing to
    /// resolve, but the merge stopped for the user to have a look.
    pub conflicts: Vec<Conflict>,
    /// What `git merge` prints about the individual files, one line each
    /// without the line end.
    pub messages: Vec<Vec<u8>>,
    /// Set when not all files were compared to find renames, because there were
    /// too many: the `merge.renameLimit` that would have allowed it.
    pub rename_limit_needed: Option<usize>,
}

/// A merge in progress: see [`Repository::merge_state`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MergeState {
    /// The commits being merged into `HEAD`, in parent order.
    pub heads: Vec<ObjectId>,
    /// The prepared commit message, with comment lines (`#`) listing the
    /// conflicts.
    pub message: Vec<u8>,
    /// The merge was started with [`FastForward::Never`].
    pub no_fast_forward: bool,
}

/// The files in the git directory that describe an operation in progress and
/// become meaningless when `HEAD` moves on by other means.
const STATE_FILES: [&str; 8] = [
    "MERGE_HEAD",
    "MERGE_MSG",
    "MERGE_MODE",
    "MERGE_RR",
    "AUTO_MERGE",
    "SQUASH_MSG",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
];

impl Repository {
    /// Merges the commit `theirs` into the current branch, or changes nothing.
    ///
    /// Fast-forwards when `HEAD` is an ancestor of `theirs`; otherwise performs
    /// a three-way merge against the merge base and, if it is conflict-free,
    /// writes a two-parent merge commit and advances the branch (and updates the
    /// work tree). On conflicts, no commit is made, nothing is written to the
    /// work tree or index, and the conflicted paths are returned. To have the
    /// conflicts to resolve, as after `git merge`, use
    /// [`start_merge`](Self::start_merge).
    ///
    /// Uncommitted work is never lost: like `git merge`, this fails with
    /// [`Error::WouldOverwrite`], before moving any ref or touching any file, if
    /// the index has unresolved conflicts, if the merge changes a file that has
    /// local changes or is untracked, or — unless fast-forwarding — if anything
    /// is staged. Other local changes are kept. Use
    /// [`merge_with`](Self::merge_with) to overwrite them deliberately. It also
    /// fails while another merge is in progress.
    pub fn merge(
        &self,
        theirs: &ObjectId,
        author: Signature,
        committer: Signature,
        message: &[u8],
    ) -> Result<MergeOutcome> {
        self.merge_with(theirs, author, committer, message, CheckoutMode::Safe)
    }

    /// [`merge`](Self::merge), choosing what happens to local work that is in
    /// the way: any other mode than [`CheckoutMode::Safe`] resets the index and
    /// tracked files to the merge result, whatever was staged or modified, and
    /// abandons a merge in progress.
    pub fn merge_with(
        &self,
        theirs: &ObjectId,
        author: Signature,
        committer: Signature,
        message: &[u8],
        mode: CheckoutMode,
    ) -> Result<MergeOutcome> {
        let name = theirs.to_hex();
        let options = MergeOptions::new(name.as_bytes()).with_allow_unrelated(true);
        let run = MergeRun {
            octopus: &[],
            theirs,
            author,
            committer,
            message,
            mode,
            leave_in_progress: false,
        };
        let report = self.run_merge(run, &options)?;
        Ok(match report.status {
            MergeStatus::AlreadyUpToDate => MergeOutcome::AlreadyUpToDate,
            MergeStatus::FastForward(id) => MergeOutcome::FastForward(id),
            MergeStatus::Merged(id) => MergeOutcome::Merged(id),
            _ => MergeOutcome::Conflicts(report.conflicts.into_iter().map(|c| c.path).collect()),
        })
    }

    /// Merges the commit `theirs` into the current branch the way `git merge`
    /// does, leaving a merge in progress if there are conflicts (or if told not
    /// to commit): see the [module docs](crate::merge). `message` is for the
    /// merge commit.
    ///
    /// On a branch without commits, the branch simply starts at `theirs`.
    ///
    /// Uncommitted work is protected as by [`merge`](Self::merge), with the same
    /// errors, before anything is changed. (`ORIG_HEAD` is set in any case.)
    /// Requires a work tree.
    pub fn start_merge(
        &self,
        theirs: &ObjectId,
        author: Signature,
        committer: Signature,
        message: &[u8],
        options: &MergeOptions<'_>,
    ) -> Result<MergeReport> {
        if self.work_tree().is_none() {
            return Err(Error::Io("merge: bare repository has no work tree".into()));
        }
        let run = MergeRun {
            octopus: &[],
            theirs,
            author,
            committer,
            message,
            mode: CheckoutMode::Safe,
            leave_in_progress: true,
        };
        self.run_merge(run, options)
    }

    /// Merge two or more independent tips into the current branch. Pass
    /// tips in parent order with their display names, after removing ancestors
    /// of HEAD and other tips using [`walk::independent`]. The name in
    /// `options` is used for the whole operation in the reflog.
    ///
    /// Intermediate results live in the object database. Only the final
    /// step can leave a merge in progress. An earlier conflict returns
    /// [`MergeStatus::OctopusFailed`] with no work tree or index changes.
    pub fn start_octopus(
        &self,
        tips: &[(ObjectId, &[u8])],
        author: Signature,
        committer: Signature,
        message: &[u8],
        options: &MergeOptions<'_>,
    ) -> Result<MergeReport> {
        if tips.len() < 2 || self.work_tree().is_none() {
            return Err(Error::Reference(
                "octopus merge requires a work tree and multiple tips".into(),
            ));
        }
        self.run_merge(
            MergeRun {
                theirs: &tips[0].0,
                octopus: tips,
                author,
                committer,
                message,
                mode: CheckoutMode::Safe,
                leave_in_progress: true,
            },
            options,
        )
    }

    /// What both ways of merging have in common.
    fn run_merge(&self, run: MergeRun<'_>, options: &MergeOptions<'_>) -> Result<MergeReport> {
        let theirs = run.theirs;
        let multi = !run.octopus.is_empty();
        // A bare repository has no local work, and no index to speak of.
        let has_work = self.work_tree().is_some();
        let guarded = has_work && run.mode == CheckoutMode::Safe;
        if guarded {
            checkout::refuse_unmerged(&self.index()?)?;
            if self.merge_state()?.is_some() {
                return Err(Error::Reference("a merge is in progress already".into()));
            }
        }
        let report = |status| MergeReport {
            status,
            conflicts: Vec::new(),
            messages: Vec::new(),
            rename_limit_needed: None,
        };
        let action = |what: &str| match options.reflog_action {
            Some(name) => alloc::format!("{name}: {what}"),
            None => alloc::format!("merge {}: {what}", String::from_utf8_lossy(options.name)),
        };

        let ours = match self.head_id() {
            Ok(id) => id,
            Err(Error::NotFound(_)) if run.leave_in_progress && !multi => {
                if options.squash.is_some() {
                    return Err(Error::Reference("squash into empty head".into()));
                }
                let tree = self.commit_tree(theirs)?;
                self.plan_trees(None, &tree, run.mode, false)?.apply(self)?;
                self.move_head(None, theirs, "initial pull")?;
                return Ok(report(MergeStatus::FastForward(*theirs)));
            }
            Err(e) => return Err(e),
        };
        if run.leave_in_progress && !options.preserve_orig_head {
            self.write_state_file("ORIG_HEAD", alloc::format!("{ours}\n").as_bytes())?;
        }
        // If theirs is already an ancestor of ours, we're up to date.
        if !multi && (ours == *theirs || walk::is_ancestor(self.history(), theirs, &ours)?) {
            return Ok(report(MergeStatus::AlreadyUpToDate));
        }
        let ours_tree = self.commit_tree(&ours)?;
        let theirs_tree = self.commit_tree(theirs)?;
        // If ours is an ancestor of theirs, fast-forward.
        if !multi
            && !options.ours
            && options.fast_forward != FastForward::Never
            && walk::is_ancestor(self.history(), &ours, theirs)?
        {
            if has_work {
                self.plan_trees(Some(&ours_tree), &theirs_tree, run.mode, false)?
                    .apply(self)?;
            }
            let what = match options.explicit_message {
                true => "Fast-forward (no commit created; -m option ignored)",
                false => "Fast-forward",
            };
            if let Some(squash) = options.squash {
                self.write_state_file("SQUASH_MSG", squash)?;
            } else {
                self.move_head(Some(&ours), theirs, &action(what))?;
            }
            if !guarded {
                self.clear_merge_state()?;
            }
            return Ok(report(MergeStatus::FastForward(*theirs)));
        }
        if options.fast_forward == FastForward::Only {
            return Ok(report(MergeStatus::NotFastForward));
        }

        if guarded {
            checkout::refuse_staged(self, &self.index()?, &ours_tree)?;
        }
        let mut parents = alloc::vec![ours];
        let mut merged = TreeMerge {
            tree: ours_tree,
            message_paths: Vec::new(),
            message_details: Vec::new(),
            conflicts: Vec::new(),
            messages: Vec::new(),
            rename_limit_needed: None,
        };
        if multi {
            for (i, &(tip, name)) in run.octopus.iter().enumerate() {
                let bases = walk::merge_bases_many(self.history(), &tip, &parents)?;
                if bases.is_empty() && !options.allow_unrelated {
                    return Ok(report(MergeStatus::Unrelated));
                }
                if !options.ours {
                    let step = |what: &str| {
                        let mut text = what.as_bytes().to_vec();
                        text.extend_from_slice(name);
                        text
                    };
                    if i == 0 && bases == [ours] {
                        merged.messages.push(step("Fast-forwarding to: "));
                        merged.tree = theirs_tree;
                    } else {
                        merged.messages.push(step("Trying simple merge with "));
                        let mut opts = options.clone();
                        opts.name = name;
                        let next = self.merge_histories(
                            &bases,
                            &merged.tree,
                            &self.commit_tree(&tip)?,
                            &opts,
                        )?;
                        if !next.messages.is_empty() || !next.conflicts.is_empty() {
                            merged.messages.push(
                                b"Simple merge did not work, trying automatic merge.".to_vec(),
                            );
                        }
                        merged.messages.extend(
                            next.messages
                                .into_iter()
                                .filter(|m| !m.starts_with(b"CONFLICT ")),
                        );
                        merged.tree = next.tree;
                        merged.rename_limit_needed =
                            merged.rename_limit_needed.max(next.rename_limit_needed);
                        merged.conflicts = next.conflicts;
                        if !merged.conflicts.is_empty() && i + 1 < run.octopus.len() {
                            return Ok(MergeReport {
                                status: MergeStatus::OctopusFailed,
                                conflicts: merged.conflicts,
                                messages: merged.messages,
                                rename_limit_needed: merged.rename_limit_needed,
                            });
                        }
                    }
                }
                parents.push(tip);
            }
            if options.fast_forward != FastForward::Never {
                parents = walk::independent(self.history(), &parents)?;
            }
        } else {
            let bases = walk::merge_bases(self.history(), &ours, theirs)?;
            if bases.is_empty() && !options.allow_unrelated {
                return Ok(report(MergeStatus::Unrelated));
            }
            if !options.ours {
                merged = self.merge_histories(&bases, &ours_tree, &theirs_tree, options)?;
            }
            parents.push(*theirs);
        }

        let clean = merged.conflicts.is_empty();
        // Checked before conflicts are reported, as git does: resolving them
        // would have to write to these same files.
        let mut plan = match has_work {
            true => Some(self.plan_trees(Some(&ours_tree), &merged.tree, run.mode, false)?),
            false => None,
        };
        let mut result = MergeReport {
            status: MergeStatus::Conflicted,
            conflicts: merged.conflicts,
            messages: merged.messages,
            rename_limit_needed: merged.rename_limit_needed,
        };
        if !clean && !run.leave_in_progress {
            return Ok(result);
        }
        if clean && options.commit && options.squash.is_none() {
            let commit = crate::object::Commit {
                tree: merged.tree,
                parents,
                author: run.author,
                committer: run.committer,
                extra_headers: Vec::new(),
                message: run.message.to_vec(),
            };
            let id = self
                .history()
                .write(ObjectType::Commit, &commit.serialize())?;
            if let Some(plan) = plan {
                plan.apply(self)?;
            }
            let what = action(if options.ours {
                "Merge made by the 'ours' strategy."
            } else if multi {
                "Merge made by the 'octopus' strategy."
            } else {
                "Merge made by the 'ort' strategy."
            });
            self.move_head(Some(&ours), &id, &what)?;
            if !guarded {
                self.clear_merge_state()?;
            }
            result.status = MergeStatus::Merged(id);
            return Ok(result);
        }

        let mut unmerged = result.conflicts.clone();
        unmerged.retain(|c| c.stages.iter().any(Option::is_some));
        if let Some(plan) = &mut plan {
            plan.add_conflicts(self, &unmerged)?;
        }
        let lock = self.lock_index()?;
        // The state comes first: should writing the files fail half way, it is
        // at least clear what was going on.
        let mut message = if options.squash.is_some() {
            Vec::new()
        } else {
            run.message.to_vec()
        };
        if options.squash.is_none() && !message.ends_with(b"\n") {
            message.push(b'\n');
        }
        if !clean {
            message.extend_from_slice(b"\n# Conflicts:\n");
            for c in &unmerged {
                message.extend_from_slice(b"#\t");
                message.extend_from_slice(&c.path);
                message.push(b'\n');
            }
        }
        let mode: &[u8] = match options.fast_forward {
            FastForward::Never => b"no-ff",
            _ => b"",
        };
        if let Some(squash) = options.squash {
            self.write_state_file("SQUASH_MSG", squash)?;
            if !clean {
                self.write_state_file("MERGE_MSG", &message)?;
            }
        } else {
            self.write_state_file("MERGE_MSG", &message)?;
            self.write_state_file("MERGE_MODE", mode)?;
            let mut heads = alloc::format!("{theirs}\n");
            for (tip, _) in run.octopus.iter().skip(1) {
                heads.push_str(&alloc::format!("{tip}\n"));
            }
            self.write_state_file("MERGE_HEAD", heads.as_bytes())?;
        }
        if !options.ours && !multi {
            let tree = alloc::format!("{}\n", merged.tree);
            self.write_state_file("AUTO_MERGE", tree.as_bytes())?;
        }
        if let Some(plan) = plan {
            plan.apply_locked(self, lock)?;
        }
        if clean {
            result.status = MergeStatus::Uncommitted;
        }
        Ok(result)
    }

    /// Merge two tree ids using the repository's settings and attributes.
    /// Only the object database is written. The index, work tree and refs
    /// stay unchanged even when there are conflicts. Pass the merge base
    /// commit ids, a single explicit base tree or no bases for an empty tree.
    /// The labels, conflict style and favor settings of `options` apply.
    pub fn merge_histories(
        &self,
        bases: &[ObjectId],
        ours: &ObjectId,
        theirs: &ObjectId,
        options: &MergeOptions<'_>,
    ) -> Result<TreeMerge> {
        let config = self.effective_config()?;
        let style = match options.style {
            Some(style) => style,
            None => match config.get("merge", None, "conflictstyle") {
                None | Some("merge") => ConflictStyle::Merge,
                Some("diff3") => ConflictStyle::Diff3,
                Some("zdiff3") => ConflictStyle::ZDiff3,
                Some(other) => {
                    return Err(Error::Config(alloc::format!(
                        "unknown style '{other}' given for 'merge.conflictstyle'"
                    )));
                }
            },
        };
        let renames = rename_settings(&config)?;
        let directory_renames = match config.get("merge", None, "directoryrenames") {
            Some(v) => match boolean(v) {
                Some(true) => DirectoryRenames::Apply,
                Some(false) => DirectoryRenames::Ignore,
                // `conflict`, and like git, anything else.
                None => DirectoryRenames::Conflict,
            },
            None => DirectoryRenames::Conflict,
        };

        let single = match bases {
            [id] => match self.read_object(id)? {
                crate::object::Object::Commit(c) => Some(c.tree),
                crate::object::Object::Tree(_) => Some(*id),
                _ => {
                    return Err(Error::Reference(
                        "merge base is not a tree or commit".into(),
                    ));
                }
            },
            _ => None,
        };
        if let Some(base) = single
            && config.get("merge", None, "renormalize").is_none()
            && let Some(clean) = tree::independent(self.history(), &base, ours, theirs)?
        {
            return Ok(clean);
        }
        // The attributes of the files that differ; as git does, those of the
        // work tree, before the merge changes any.
        let ours_flat = walk::flatten_tree(self.history(), ours)?;
        let theirs_flat = walk::flatten_tree(self.history(), theirs)?;
        let differing = ours_flat
            .iter()
            .filter(|(p, v)| theirs_flat.get(*p) != Some(v))
            .chain(
                theirs_flat
                    .iter()
                    .filter(|(p, _)| !ours_flat.contains_key(*p)),
            )
            .map(|(p, _)| &p[..]);
        let converter = Converter::for_paths(self, config.clone(), None, differing)?;
        let renormalize = |path: &[u8], blob| converter.renormalize(path, blob);
        let renormalizer: Option<&tree::Renormalizer<'_>> =
            match config.get("merge", None, "renormalize").map(boolean) {
                Some(Some(true)) => Some(&renormalize),
                Some(None) => {
                    let v = config.get("merge", None, "renormalize").unwrap_or_default();
                    return Err(Error::Config(alloc::format!(
                        "bad boolean config value '{v}' for 'merge.renormalize'"
                    )));
                }
                _ => None,
            };

        let label = tree::ancestor_label(bases);
        let ancestor = match options.ancestor_name {
            Some(name) if bases.len() == 1 => name,
            _ => &label,
        };
        let submodules = |path: &[u8], commits| self.merge_submodule(path, commits);
        let mut options = TreeMergeOptions::new()
            .with_labels(ancestor, options.our_name, options.name)
            .with_style(style)
            .with_favor(options.favor)
            .with_renames(renames.as_ref())
            .with_directory_renames(directory_renames)
            .with_attributes(Some(&converter.attributes))
            .with_renormalize(renormalizer)
            .with_submodules(&submodules);
        let run = |input: DriverInput<'_>| {
            if let Some(handler) = &self.merge_driver
                && let Some(command) = config.get("merge", Some(input.name), "driver")
            {
                return handler(self, command, input).map(Some);
            }
            Ok(None)
        };
        options.driver_config = Some(&config);
        if self.merge_driver.is_some() {
            options.driver = Some(&run);
        }
        let base = match single {
            Some(id) => Some(id),
            None => tree::ancestor_tree(self.history(), bases, &options)?,
        };
        tree::merge_flat(
            self.history(),
            base.as_ref(),
            [ours_flat, theirs_flat],
            &options,
            0,
        )
    }

    /// Whether, of two commits of the submodule at `path`, one contains the
    /// other, as far as the checked-out submodule can tell. Both must build on
    /// the ancestor's.
    fn merge_submodule(&self, path: &[u8], commits: [Option<ObjectId>; 3]) -> SubmoduleMerge {
        let name = String::from_utf8_lossy(path);
        let failed = |why: &str| {
            SubmoduleMerge::Conflict(alloc::format!("Failed to merge submodule {name}{why}"))
        };
        let [base, Some(ours), Some(theirs)] = commits else {
            return failed(" (no merge base)");
        };
        let Some(base) = base else {
            return failed(" (no merge base)");
        };
        let Some(sub) = checkout::open_submodule(self, path) else {
            return failed(" (not checked out)");
        };
        if [base, ours, theirs]
            .iter()
            .any(|c| sub.read_object(c).is_err())
        {
            return failed(" (commits not present)");
        }
        let contains = |new: &ObjectId, old: &ObjectId| {
            walk::is_ancestor(sub.history(), old, new).unwrap_or(false)
        };
        if !contains(&ours, &base) || !contains(&theirs, &base) {
            return failed(" (commits don't follow merge-base)");
        }
        if contains(&theirs, &ours) {
            SubmoduleMerge::FastForward(theirs)
        } else if contains(&ours, &theirs) {
            SubmoduleMerge::FastForward(ours)
        } else {
            failed("")
        }
    }

    // ---- a merge in progress ---------------------------------------------

    /// The merge in progress, if there is one: `git merge` or
    /// [`start_merge`](Self::start_merge) stopped for conflicts (or was told not
    /// to commit), and neither a commit nor an abort has ended it.
    pub fn merge_state(&self) -> Result<Option<MergeState>> {
        let Some(heads) = self.read_state_file("MERGE_HEAD")? else {
            return Ok(None);
        };
        let heads = String::from_utf8_lossy(&heads)
            .lines()
            .map(|l| ObjectId::from_hex(self.algo(), l.trim()))
            .collect::<Result<Vec<_>>>()?;
        let mode = self.read_state_file("MERGE_MODE")?.unwrap_or_default();
        Ok(Some(MergeState {
            heads,
            message: self.read_state_file("MERGE_MSG")?.unwrap_or_default(),
            no_fast_forward: mode.trim_ascii() == b"no-ff",
        }))
    }

    /// Forgets the merge in progress, if any, without touching the index or
    /// the work tree (`git merge --quit`). A prepared cherry-pick or revert is
    /// forgotten likewise.
    pub fn clear_merge_state(&self) -> Result<()> {
        for name in STATE_FILES {
            match std::fs::remove_file(self.git_dir().join(name)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Ends the merge in progress and restores the index and the files the merge
    /// changed to `HEAD` (`git merge --abort`). Fails with [`Error::NotFound`] if
    /// there is none.
    ///
    /// Changes to files the merge did not touch are kept. A conflicted file is
    /// restored whatever was done to it, but one that merged cleanly or has been
    /// resolved and staged, and was then changed again, is not: the abort fails
    /// with [`Error::WouldOverwrite`], having changed nothing.
    pub fn abort_merge(&self) -> Result<()> {
        if self.merge_state()?.is_none() {
            return Err(Error::NotFound(crate::error::ObjectKindHint::Reference(
                "MERGE_HEAD".into(),
            )));
        }
        let head = self.head_id()?;
        let plan = self.plan_reset_merge(&self.commit_tree(&head)?)?;
        self.write_state_file("ORIG_HEAD", alloc::format!("{head}\n").as_bytes())?;
        plan.apply(self)?;
        self.move_head(Some(&head), &head, "reset: moving to HEAD")?;
        self.clear_merge_state()
    }

    /// Reads a file of the git directory; `None` if it does not exist.
    pub(crate) fn read_state_file(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match std::fs::read(self.git_dir().join(name)) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn write_state_file(&self, name: &str, content: &[u8]) -> Result<()> {
        Ok(std::fs::write(self.git_dir().join(name), content)?)
    }

    /// Points the current branch (or a detached `HEAD`) at `new` and records
    /// that in the reflog. `old` is `None` on a branch without commits.
    ///
    /// Fails if it is no longer at `old`: somebody else has moved it, and `new`
    /// does not take that into account.
    pub(crate) fn move_head(
        &self,
        old: Option<&ObjectId>,
        new: &ObjectId,
        message: &str,
    ) -> Result<()> {
        // `HEAD` itself, if it is detached.
        let target = self.refs().follow("HEAD")?;
        let expected = match (old, self.refs().lookup(&target)) {
            (Some(old), _) => (*old).into(),
            // There is no telling what a damaged ref was, only replacing it.
            (None, Err(e)) if !matches!(e, Error::NotFound(_)) => Expected::Any,
            (None, _) => Expected::Missing,
        };
        self.refs()
            .update_if(&target, &Reference::Direct(*new), &expected)?;
        let name = match self.head()? {
            // Staying put is news for `HEAD` only.
            Reference::Symbolic(branch) if old != Some(new) => branch,
            // And not even that if it is detached.
            Reference::Direct(_) if old == Some(new) => return Ok(()),
            _ => "HEAD".into(),
        };
        let zero = ObjectId::zero(self.algo());
        self.write_reflog(&name, old.unwrap_or(&zero), new, message);
        Ok(())
    }
}

/// How merges detect renames, by `merge.renames` and `merge.renameLimit`, or
/// `diff.renames` and `diff.renameLimit` where those are not set. `None` is not
/// at all.
fn rename_settings(config: &crate::config::Config) -> Result<Option<RenameOptions>> {
    let mut wanted = true;
    let mut limit = 0;
    // git complains about a bad value even if the other setting overrides it.
    for section in ["diff", "merge"] {
        if let Some(v) = config.get(section, None, "renames") {
            // Merges have no use for copies: `copies` just means yes.
            let copies = ["copies", "copy"].iter().any(|c| v.eq_ignore_ascii_case(c));
            wanted = match boolean(v) {
                _ if copies => true,
                Some(wanted) => wanted,
                None => {
                    return Err(Error::Config(alloc::format!(
                        "bad boolean config value '{v}' for '{section}.renames'"
                    )));
                }
            };
        }
        if let Some(v) = config.get(section, None, "renamelimit") {
            limit = integer(v).ok_or_else(|| {
                Error::Config(alloc::format!(
                    "bad numeric config value '{v}' for '{section}.renamelimit'"
                ))
            })?;
        }
    }
    let mut renames = default_merge_renames();
    if let Some(limit) = usize::try_from(limit).ok().filter(|&limit| limit > 0) {
        renames = renames.with_limit(limit);
    }
    Ok(wanted.then_some(renames))
}

/// A boolean setting; numbers count as well.
fn boolean(v: &str) -> Option<bool> {
    let is = |words: &[&str]| words.iter().any(|w| v.eq_ignore_ascii_case(w));
    match v {
        _ if is(&["true", "yes", "on"]) => Some(true),
        _ if is(&["false", "no", "off", ""]) => Some(false),
        _ => integer(v).map(|n| n != 0),
    }
}

/// A numeric setting, which may end in `k`, `m` or `g`.
fn integer(v: &str) -> Option<i64> {
    let v = v.trim_start();
    let (digits, unit) = match v.as_bytes().last()?.to_ascii_lowercase() {
        b'k' => (&v[..v.len() - 1], 1 << 10),
        b'm' => (&v[..v.len() - 1], 1 << 20),
        b'g' => (&v[..v.len() - 1], 1 << 30),
        _ => (v, 1),
    };
    digits.parse::<i64>().ok()?.checked_mul(unit)
}

/// The parts of a merge that are not a matter of settings.
struct MergeRun<'a> {
    theirs: &'a ObjectId,
    octopus: &'a [(ObjectId, &'a [u8])],
    author: Signature,
    committer: Signature,
    message: &'a [u8],
    mode: CheckoutMode,
    /// Record conflicts for the user to resolve, rather than just report them.
    leave_in_progress: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::Object;

    fn sig() -> Signature {
        Signature {
            name: b"T".to_vec(),
            email: b"t@e".to_vec(),
            time: 0,
            tz: b"+0000".to_vec(),
        }
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(alloc::format!("puregit-merge-{name}-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn clean_three_way_merge() {
        let dir = scratch("clean");
        let repo = Repository::init(&dir).unwrap();

        // Base: two files on main.
        std::fs::write(dir.join("x.txt"), b"x-base\n").unwrap();
        std::fs::write(dir.join("y.txt"), b"y-base\n").unwrap();
        repo.add_path("x.txt").unwrap();
        repo.add_path("y.txt").unwrap();
        repo.commit(b"base\n", sig(), sig()).unwrap();

        // Branch `feature` off the base; change y there.
        repo.create_branch("feature", None).unwrap();
        repo.checkout("feature").unwrap();
        std::fs::write(dir.join("y.txt"), b"y-feature\n").unwrap();
        repo.add_path("y.txt").unwrap();
        let their = repo.commit(b"feature edits y\n", sig(), sig()).unwrap();

        // Back on main, change x (a different file → no conflict).
        repo.checkout("main").unwrap();
        std::fs::write(dir.join("x.txt"), b"x-main\n").unwrap();
        repo.add_path("x.txt").unwrap();
        repo.commit(b"main edits x\n", sig(), sig()).unwrap();

        // Merge feature into main.
        let outcome = repo
            .merge(&their, sig(), sig(), b"merge feature\n")
            .unwrap();
        let merge_id = match outcome {
            MergeOutcome::Merged(id) => id,
            other => panic!("expected a merge commit, got {other:?}"),
        };

        // The merge commit has two parents and the merged tree has both edits.
        let commit = match repo.read_object(&merge_id).unwrap() {
            Object::Commit(c) => c,
            _ => panic!("not a commit"),
        };
        assert_eq!(commit.parents.len(), 2);
        assert_eq!(std::fs::read(dir.join("x.txt")).unwrap(), b"x-main\n");
        assert_eq!(std::fs::read(dir.join("y.txt")).unwrap(), b"y-feature\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflicting_merge_reports_paths() {
        let dir = scratch("conflict");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), b"line1\nline2\nline3\n").unwrap();
        repo.add_path("f.txt").unwrap();
        repo.commit(b"base\n", sig(), sig()).unwrap();

        repo.create_branch("feature", None).unwrap();
        repo.checkout("feature").unwrap();
        std::fs::write(dir.join("f.txt"), b"line1\nTHEIRS\nline3\n").unwrap();
        repo.add_path("f.txt").unwrap();
        let their = repo.commit(b"theirs\n", sig(), sig()).unwrap();

        repo.checkout("main").unwrap();
        std::fs::write(dir.join("f.txt"), b"line1\nOURS\nline3\n").unwrap();
        repo.add_path("f.txt").unwrap();
        repo.commit(b"ours\n", sig(), sig()).unwrap();

        match repo.merge(&their, sig(), sig(), b"m\n").unwrap() {
            MergeOutcome::Conflicts(paths) => assert!(paths.iter().any(|p| p == b"f.txt")),
            other => panic!("expected a conflict, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `main` (checked out) and `feature` change the same line of `f.txt`;
    /// `feature` also changes `other`. Returns the tip of `feature`.
    fn conflicting(tag: &str) -> (std::path::PathBuf, Repository, ObjectId) {
        let dir = scratch(tag);
        let repo = Repository::init(&dir).unwrap();
        let commit = |files: &[(&str, &str)]| {
            for (path, content) in files {
                std::fs::write(dir.join(path), content).unwrap();
                repo.add_path(path).unwrap();
            }
            repo.commit(b"c\n", sig(), sig()).unwrap()
        };
        commit(&[("f.txt", "1\nx\n3\n"), ("other", "o\n")]);
        repo.create_branch("feature", None).unwrap();
        repo.checkout("feature").unwrap();
        let theirs = commit(&[("f.txt", "1\nT\n3\n"), ("other", "t\n")]);
        repo.checkout("main").unwrap();
        commit(&[("f.txt", "1\nO\n3\n")]);
        (dir, repo, theirs)
    }

    #[test]
    fn plain_merge_leaves_nothing_behind() {
        let (dir, repo, theirs) = conflicting("nothing");
        let index = std::fs::read(repo.git_dir().join("index")).unwrap();
        let done = repo.merge(&theirs, sig(), sig(), b"m\n").unwrap();
        assert_eq!(
            done,
            MergeOutcome::Conflicts(alloc::vec![b"f.txt".to_vec()])
        );
        assert_eq!(repo.merge_state().unwrap(), None);
        assert_eq!(std::fs::read(repo.git_dir().join("index")).unwrap(), index);
        assert_eq!(std::fs::read(dir.join("f.txt")).unwrap(), b"1\nO\n3\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_started_merge_can_be_concluded_or_aborted() {
        let (dir, repo, theirs) = conflicting("start");
        let ours = repo.head_id().unwrap();
        let options = MergeOptions::new(b"feature");
        let start = || repo.start_merge(&theirs, sig(), sig(), b"m\n", &options);

        let report = start().unwrap();
        assert_eq!(report.status, MergeStatus::Conflicted);
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(report.conflicts[0].kind, ConflictKind::Content);
        assert!(report.conflicts[0].stages.iter().all(Option::is_some));
        assert_eq!(
            std::fs::read(dir.join("f.txt")).unwrap(),
            b"1\n<<<<<<< HEAD\nO\n=======\nT\n>>>>>>> feature\n3\n"
        );
        assert_eq!(std::fs::read(dir.join("other")).unwrap(), b"t\n");
        let stages = |repo: &Repository| -> Vec<u8> {
            let index = repo.index().unwrap();
            index.entries.iter().map(|e| e.stage).collect()
        };
        assert_eq!(stages(&repo), [1, 2, 3, 0]);
        let state = repo.merge_state().unwrap().unwrap();
        assert_eq!(state.heads, [theirs]);
        assert_eq!(state.message, b"m\n\n# Conflicts:\n#\tf.txt\n");

        // Neither another merge nor a commit gets past it.
        assert!(matches!(start(), Err(Error::WouldOverwrite(_))));
        assert!(repo.commit(b"m\n", sig(), sig()).is_err());

        repo.abort_merge().unwrap();
        assert_eq!(stages(&repo), [0, 0]);
        assert_eq!(std::fs::read(dir.join("f.txt")).unwrap(), b"1\nO\n3\n");
        assert_eq!(std::fs::read(dir.join("other")).unwrap(), b"o\n");
        assert!(matches!(repo.abort_merge(), Err(Error::NotFound(_))));

        start().unwrap();
        std::fs::write(dir.join("f.txt"), b"both\n").unwrap();
        repo.add_path("f.txt").unwrap();
        // Resolved, but the merge is still not over.
        assert!(matches!(start(), Err(Error::Reference(_))));
        let id = repo.commit(b"m\n", sig(), sig()).unwrap();
        let Object::Commit(commit) = repo.read_object(&id).unwrap() else {
            panic!("not a commit");
        };
        assert_eq!(commit.parents, [ours, theirs]);
        assert_eq!(repo.merge_state().unwrap(), None);
        assert!(crate::status::status(&repo).unwrap().is_clean());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
