//! Three-way merge of trees: which file, from which side, ends up where.
//!
//! [`merge_trees_with`] works on whole trees, flattened to paths, in three
//! steps:
//!
//! 1. **Renames.** A file one side renamed and the other side changed is one
//!    file, not a deletion and an addition: the other side's change is applied
//!    at the new path. Renames that make no difference are left alone. Where the
//!    renames show that a whole *directory* was renamed, files the other side
//!    added to it follow.
//! 2. **Every path** is settled by comparing its three versions. A side that
//!    did not change it yields to the one that did; regular files both sides
//!    changed are merged line by line ([`crate::diff::merge3_with`]); anything
//!    else is a conflict.
//! 3. **Files in the way of directories** are moved aside, to `path~side`.
//!
//! The result is a tree in any case. Where there were conflicts, it holds what
//! `git merge` leaves in the work tree: files with conflict markers, our version
//! of a binary file, the surviving version of one that the other side deleted.
//! The versions that went into a conflict are listed with it, by index stage.
//!
//! External merge drivers require a caller-supplied callback.
//!
//! In a few rare situations the result is deliberately not git's (2.55), which
//! loses content there:
//!
//! - One side renamed a file, the other changed it and also added the very file
//!   the first one has at the new path. git takes one of the two and drops the
//!   change, or keeps conflict markers without reporting a conflict. Here, it is
//!   a conflict.
//! - Something follows a renamed directory to where a file is or was, or into a
//!   directory that only one side changed. git then stops with an internal
//!   error, or loses files. Here, the file makes way as usual, and everything is
//!   kept.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::diff::{ConflictStyle, Favor, Merge3Options, merge3_with};
use crate::error::{Error, Result};
use crate::lfs::Pointer;
use crate::lfs::attributes::{AttributeValue, Attributes};
use crate::object::tree::FileMode;
use crate::object::{Object, ObjectType};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::rename::{self, Candidate, Focus, RenameOptions, RenamePair};
use crate::tree_builder::write_tree_from_entries;
use crate::walk;

use super::directories::{self, Questions, Renamed, SearchOrder};

/// What a tree has at a path.
pub(super) type Version = (FileMode, ObjectId);

/// A tree flattened to path → version.
type FlatTree = BTreeMap<Vec<u8>, Version>;

/// The outcome of merging two trees.
pub struct TreeMergeResult {
    /// The id of the merged tree (conflicted files contain conflict markers).
    pub tree: ObjectId,
    /// Paths that could not be merged cleanly.
    pub conflicts: Vec<Vec<u8>>,
}

/// Why a path could not be merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConflictKind {
    /// Both sides changed the content (or the target of a link) differently.
    Content,
    /// Both sides added the path, with different content or modes.
    AddAdd,
    /// One side deleted what the other changed.
    ModifyDelete,
    /// One side renamed what the other deleted.
    RenameDelete,
    /// Both sides renamed the same file, to different paths.
    RenameRename,
    /// The sides have different types of files at the path.
    DistinctTypes,
    /// One side has a file where the other has a directory.
    FileDirectory,
    /// Both sides moved a submodule to different commits.
    Submodule,
    /// One side added a file to a directory that the other side renamed. It is
    /// at the path it would have in the renamed directory, for the user to
    /// confirm ([`DirectoryRenames::Conflict`]).
    FileLocation,
    /// The path is, or is in, a directory that the other side renamed, but it is
    /// unclear where it should go: the directory was split evenly, or something
    /// is in the way. It stays where it was added. There is nothing to resolve
    /// in the file itself, so all [stages](Conflict::stages) are `None`.
    DirectoryRename,
}

/// What to do about a file one side added to a directory that the other side
/// renamed (git's `merge.directoryRenames`). Only matters with
/// [`TreeMergeOptions::renames`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum DirectoryRenames {
    /// Leave it in the old directory (`false`).
    Ignore,
    /// Move it to the new directory, and report that as a
    /// [conflict](ConflictKind::FileLocation) (`conflict`, git's default).
    #[default]
    Conflict,
    /// Move it to the new directory (`true`).
    Apply,
}

/// A path that needs attention, as [`merge_trees_with`] reports it and the
/// index records it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Conflict {
    /// The path, which for a file moved aside is its new one.
    pub path: Vec<u8>,
    /// What kind of conflict it is.
    pub kind: ConflictKind,
    /// The ancestor's, our and their version: the index stages 1, 2 and 3. All
    /// `None` if the path has no conflict in the index, although the merge is
    /// not clean because of it ([`ConflictKind::DirectoryRename`]).
    pub stages: [Option<(FileMode, ObjectId)>; 3],
}

/// What became of a submodule both sides moved: the answer of
/// [`TreeMergeOptions::submodules`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubmoduleMerge {
    /// One of the two commits contains the other; this is it.
    FastForward(ObjectId),
    /// A conflict, with an explanation for the user (may be empty).
    Conflict(String),
}

/// Decides on a submodule that is at three different commits, given its path and
/// the ancestor's, our and their commit.
pub type SubmoduleDecider<'a> = dyn Fn(&[u8], [Option<ObjectId>; 3]) -> SubmoduleMerge + 'a;

/// Brings the content of a blob at a path into the form it would be stored in
/// today: see [`TreeMergeOptions::renormalize`].
pub type Renormalizer<'a> = dyn Fn(&[u8], Vec<u8>) -> Result<Vec<u8>> + 'a;

/// Inputs to a named low-level merge driver. Arrays use index stage order.
pub struct DriverInput<'a> {
    /// Driver selected by attributes or the configured default.
    pub name: &'a str,
    /// Repository-relative destination.
    pub path: &'a [u8],
    /// Ancestor, local and incoming content.
    pub versions: [&'a [u8]; 3],
    /// Labels for the three inputs.
    pub labels: [&'a [u8]; 3],
    /// Conflict marker width, including any nesting adjustment.
    pub marker_size: usize,
}

/// Return a merge result or None to use the built-in merge logic.
pub type ContentDriver<'a> = dyn Fn(DriverInput<'_>) -> Result<Option<crate::diff::Merge3>> + 'a;

/// Settings for [`merge_trees_with`].
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct TreeMergeOptions<'a> {
    /// What the ancestor, our and their side are called in conflict markers,
    /// messages and the names of files moved aside.
    pub labels: [&'a [u8]; 3],
    /// What a content conflict shows.
    pub style: ConflictStyle,
    /// Preferred side for content conflicts in the final merge.
    pub favor: Option<Favor>,
    /// How renames are detected; `None` turns that off.
    pub renames: Option<&'a RenameOptions>,
    /// Whether files follow a directory the other side renamed.
    pub directory_renames: DirectoryRenames,
    /// The attributes of the files: `merge` and `conflict-marker-size`
    /// are honoured, and Git
    /// LFS pointers are treated as the binary files they stand for.
    pub attributes: Option<&'a Attributes>,
    /// Configuration for default and recursive driver selection.
    pub driver_config: Option<&'a crate::config::Config>,
    /// Optional driver provided by the caller.
    pub driver: Option<&'a ContentDriver<'a>>,
    /// Decides on submodules both sides moved. Without it, that is always a
    /// conflict.
    pub submodules: Option<&'a SubmoduleDecider<'a>>,
    /// Applied to all versions of a file before they are merged or compared, so
    /// that a side that has just changed the line endings does not conflict with
    /// everything (git's `merge.renormalize`).
    pub renormalize: Option<&'a Renormalizer<'a>>,
}

impl core::fmt::Debug for TreeMergeOptions<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TreeMergeOptions")
            .field("labels", &self.labels.map(String::from_utf8_lossy))
            .field("style", &self.style)
            .field("favor", &self.favor)
            .field("renames", &self.renames)
            .field("directory_renames", &self.directory_renames)
            .field("submodules", &self.submodules.is_some())
            .field("renormalize", &self.renormalize.is_some())
            .finish_non_exhaustive()
    }
}

/// git's settings for merges: like the default ones, but willing to compare
/// more files.
const MERGE_RENAME_LIMIT: usize = 7000;

impl Default for TreeMergeOptions<'_> {
    fn default() -> Self {
        TreeMergeOptions {
            labels: [b"base", b"ours", b"theirs"],
            style: ConflictStyle::default(),
            favor: None,
            renames: None,
            directory_renames: DirectoryRenames::default(),
            attributes: None,
            driver_config: None,
            driver: None,
            submodules: None,
            renormalize: None,
        }
    }
}

impl<'a> TreeMergeOptions<'a> {
    /// The default settings: labels `base`, `ours` and `theirs`, no rename
    /// detection, no attributes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the [`labels`](Self::labels).
    pub fn with_labels(mut self, base: &'a [u8], ours: &'a [u8], theirs: &'a [u8]) -> Self {
        self.labels = [base, ours, theirs];
        self
    }

    /// Sets [`favor`](Self::favor).
    pub fn with_favor(mut self, favor: Option<Favor>) -> Self {
        self.favor = favor;
        self
    }

    /// Sets [`style`](Self::style).
    pub fn with_style(mut self, style: ConflictStyle) -> Self {
        self.style = style;
        self
    }

    /// Sets [`renames`](Self::renames).
    pub fn with_renames(mut self, renames: Option<&'a RenameOptions>) -> Self {
        self.renames = renames;
        self
    }

    /// Sets [`directory_renames`](Self::directory_renames).
    pub fn with_directory_renames(mut self, directory_renames: DirectoryRenames) -> Self {
        self.directory_renames = directory_renames;
        self
    }

    /// Sets [`attributes`](Self::attributes).
    pub fn with_attributes(mut self, attributes: Option<&'a Attributes>) -> Self {
        self.attributes = attributes;
        self
    }

    /// Sets [`submodules`](Self::submodules).
    pub fn with_submodules(mut self, decide: &'a SubmoduleDecider<'a>) -> Self {
        self.submodules = Some(decide);
        self
    }

    /// Sets [`renormalize`](Self::renormalize).
    pub fn with_renormalize(mut self, renormalize: Option<&'a Renormalizer<'a>>) -> Self {
        self.renormalize = renormalize;
        self
    }
}

/// The rename settings `git merge` uses by default.
pub fn default_merge_renames() -> RenameOptions {
    RenameOptions::new().with_limit(MERGE_RENAME_LIMIT)
}

/// Machine-readable information for a line of merge output.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MergeMessage {
    /// Stable message type as used by `git merge-tree -z`.
    pub kind: &'static str,
    /// Paths after the primary path, in Git's order.
    pub related: Vec<Vec<u8>>,
}

struct ReportLine {
    text: Vec<u8>,
    detail: MergeMessage,
}

/// The outcome of [`merge_trees_with`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TreeMerge {
    /// The merged tree. With conflicts, what the work tree is to look like
    /// (not something to commit).
    pub tree: ObjectId,
    /// The conflicts, ordered by path. The merge is clean if there are none.
    pub conflicts: Vec<Conflict>,
    /// What `git merge` prints about the merge, without the line ends: files
    /// merged, and conflicts. Paths are raw bytes.
    pub messages: Vec<Vec<u8>>,
    /// Primary path for each message, in the same order.
    pub message_paths: Vec<Vec<u8>>,
    /// Message types and any additional paths, aligned with [`Self::messages`].
    pub message_details: Vec<MergeMessage>,
    /// Set when not all files were compared to find renames, because of
    /// [`RenameOptions::limit`]: the limit that would have allowed it.
    pub rename_limit_needed: Option<usize>,
}

/// Three-way merges `ours` and `theirs` against their `base` tree (`None` for
/// an empty base), writing the merged tree and returning it plus any conflicted
/// paths.
///
/// This is [`merge_trees_with`] with default settings and rename detection.
pub fn merge_trees<D: ObjectDatabase>(
    odb: &D,
    base: Option<&ObjectId>,
    ours: &ObjectId,
    theirs: &ObjectId,
) -> Result<TreeMergeResult> {
    let renames = default_merge_renames();
    let options = TreeMergeOptions::new().with_renames(Some(&renames));
    let merged = merge_trees_with(odb, base, ours, theirs, &options)?;
    Ok(TreeMergeResult {
        tree: merged.tree,
        conflicts: merged.conflicts.into_iter().map(|c| c.path).collect(),
    })
}

/// Three-way merges the trees `ours` and `theirs` against their `base` (`None`
/// for an empty one), writing merged files and the resulting tree to `odb`. See
/// [`TreeMerge`] for what comes back; nothing else is touched.
pub fn merge_trees_with<D: ObjectDatabase>(
    odb: &D,
    base: Option<&ObjectId>,
    ours: &ObjectId,
    theirs: &ObjectId,
    options: &TreeMergeOptions<'_>,
) -> Result<TreeMerge> {
    merge_at_depth(odb, base, ours, theirs, options, 0)
}

/// [`merge_trees_with`]; at a `depth` above 0 the merge is of two common
/// ancestors with each other, and its result only serves as the ancestor of the
/// actual merge. Markers grow with the depth to tell them apart, and what cannot
/// be merged is taken from the ancestor.
fn merge_at_depth<D: ObjectDatabase>(
    odb: &D,
    base: Option<&ObjectId>,
    ours: &ObjectId,
    theirs: &ObjectId,
    options: &TreeMergeOptions<'_>,
    depth: usize,
) -> Result<TreeMerge> {
    let sides = [
        walk::flatten_tree(odb, ours)?,
        walk::flatten_tree(odb, theirs)?,
    ];
    merge_flat(odb, base, sides, options, depth)
}

/// The repository already flattened both sides while collecting attributes.
pub(super) fn merge_flat<D: ObjectDatabase>(
    odb: &D,
    base: Option<&ObjectId>,
    sides: [FlatTree; 2],
    options: &TreeMergeOptions<'_>,
    depth: usize,
) -> Result<TreeMerge> {
    let base = match base {
        Some(id) => walk::flatten_tree(odb, id)?,
        None => FlatTree::new(),
    };
    let mut merger = Merger {
        odb,
        options: *options,
        depth,
        slots: BTreeMap::new(),
        messages: BTreeMap::new(),
        unclear: BTreeSet::new(),
        taken_whole: BTreeSet::new(),
        limit_needed: None,
        moved: BTreeMap::new(),
        unremarkable: BTreeSet::new(),
        searched: [0, 1].map(|n| {
            let gone = directories::vacated(&base, &sides[n]);
            !directories::sources(&base, &sides[n], &sides[1 - n], &gone).is_empty()
        }),
    };
    for (path, v) in &base {
        merger.slot(path).stages[0] = Some(*v);
    }
    for (n, side) in sides.iter().enumerate() {
        for (path, v) in side {
            merger.slot(path).stages[n + 1] = Some(*v);
        }
    }
    merger.renames(&base, &sides)?;
    merger.finish(&sides[0])
}

/// A change that only adds files or modifies a file on one side cannot
/// require rename detection or content merging. Check only directories
/// that changed. Fall back for deletions (possible renames), overlapping
/// edits and file/directory changes, including at a deeper level.
pub(super) fn independent<D: ObjectDatabase>(
    odb: &D,
    base: &ObjectId,
    ours: &ObjectId,
    theirs: &ObjectId,
) -> Result<Option<TreeMerge>> {
    fn visit<D: ObjectDatabase>(
        odb: &D,
        ids: [ObjectId; 3],
        depth: usize,
    ) -> Result<Option<ObjectId>> {
        use crate::object::tree::{Tree, TreeEntry};
        if depth > MAX_DEPTH {
            return Ok(None);
        }
        let mut paths: BTreeMap<Vec<u8>, [Option<Version>; 3]> = BTreeMap::new();
        for (n, id) in ids.iter().enumerate() {
            let bytes = odb.read_typed(id, ObjectType::Tree)?;
            for e in Tree::parse(odb.algo(), &bytes)?.entries {
                if paths.entry(e.name).or_default()[n]
                    .replace((e.mode, e.id))
                    .is_some()
                {
                    return Ok(None);
                }
            }
        }
        let mut entries = Vec::with_capacity(paths.len());
        for (name, [old, left, right]) in paths {
            if old.is_some() && (left.is_none() || right.is_none()) {
                return Ok(None);
            }
            let (mode, id) = if old == left && left == right {
                old.expect("path on at least one side")
            } else if let [
                Some((FileMode::Tree, b)),
                Some((FileMode::Tree, l)),
                Some((FileMode::Tree, r)),
            ] = [old, left, right]
            {
                let Some(tree) = visit(odb, [b, l, r], depth + 1)? else {
                    return Ok(None);
                };
                (FileMode::Tree, tree)
            } else if [old, left, right]
                .into_iter()
                .flatten()
                .any(|v| v.0 == FileMode::Tree)
            {
                return Ok(None);
            } else if old == left {
                right.expect("non-deletion")
            } else if old == right {
                left.expect("non-deletion")
            } else {
                return Ok(None);
            };
            entries.push(TreeEntry { name, mode, id });
        }
        Ok(Some(
            odb.write(ObjectType::Tree, &Tree { entries }.serialize())?,
        ))
    }
    Ok(
        visit(odb, [*base, *ours, *theirs], 0)?.map(|tree| TreeMerge {
            tree,
            conflicts: Vec::new(),
            messages: Vec::new(),
            message_paths: Vec::new(),
            message_details: Vec::new(),
            rename_limit_needed: None,
        }),
    )
}

/// Merges the trees of all common ancestors of two commits into one, to serve
/// as the ancestor when there are several (after criss-cross merges): picking
/// just one would silently favour one side in what the others settled.
///
/// Returns `None` for unrelated histories.
pub(super) fn ancestor_tree<D: ObjectDatabase>(
    odb: &D,
    bases: &[ObjectId],
    options: &TreeMergeOptions<'_>,
) -> Result<Option<ObjectId>> {
    ancestor_tree_at(odb, bases, options, 1)
}

/// How deep ancestors of ancestors are merged before one of them is just
/// picked. Histories do not get anywhere near this; it bounds the recursion.
const MAX_DEPTH: usize = 50;

fn ancestor_tree_at<D: ObjectDatabase>(
    odb: &D,
    bases: &[ObjectId],
    options: &TreeMergeOptions<'_>,
    depth: usize,
) -> Result<Option<ObjectId>> {
    let mut dated = Vec::new();
    for id in bases {
        let c = commit(odb, id)?;
        dated.push((c.committer.time, *id, c.tree));
    }
    dated.sort();
    if depth > MAX_DEPTH {
        return Ok(dated.last().map(|(_, _, tree)| *tree));
    }
    let mut dated = dated.into_iter();
    let Some((_, first, mut tree)) = dated.next() else {
        return Ok(None);
    };
    let mut merged = alloc::vec![first];
    for (_, next, next_tree) in dated {
        // The ancestors of what has been merged so far and the next one.
        let best = walk::merge_bases_many(odb, &next, &merged)?;
        let base = ancestor_tree_at(odb, &best, options, depth + 1)?;
        let label = ancestor_label(&best);
        let mut inner = *options;
        inner.labels = [
            &label,
            b"Temporary merge branch 1",
            b"Temporary merge branch 2",
        ];
        tree = merge_at_depth(odb, base.as_ref(), &tree, &next_tree, &inner, depth)?.tree;
        merged.push(next);
    }
    Ok(Some(tree))
}

/// What conflicts call the ancestor of a merge with these bases: its commit id
/// (abbreviated, without checking that it is unique), if there is just one.
pub(super) fn ancestor_label(bases: &[ObjectId]) -> Vec<u8> {
    match bases {
        [] => b"empty tree".to_vec(),
        [one] => one.to_hex().as_bytes()[..7].to_vec(),
        _ => b"merged common ancestors".to_vec(),
    }
}

fn commit<D: ObjectDatabase>(odb: &D, id: &ObjectId) -> Result<crate::object::Commit> {
    crate::object::Commit::parse(odb.algo(), &odb.read_typed(id, ObjectType::Commit)?)
}

/// A path on its way through the merge.
#[derive(Debug, Clone, Default)]
struct Slot {
    /// The ancestor's, our and their version.
    stages: [Option<Version>; 3],
    /// The paths these versions come from, where renames are involved.
    names: Option<[Vec<u8>; 3]>,
    /// A conflict found before looking at the versions.
    conflict: Option<ConflictKind>,
}

impl Slot {
    /// Whether the merged tree has something at the path.
    fn survives(&self) -> bool {
        let [base, ours, theirs] = self.stages;
        if self.conflict.is_none() {
            if ours == theirs || theirs == base {
                return ours.is_some();
            }
            if ours == base {
                return theirs.is_some();
            }
        }
        ours.is_some() || theirs.is_some()
    }
}

/// A settled path.
struct Settled {
    /// What the merged tree has there.
    result: Option<Version>,
    stages: [Option<Version>; 3],
    conflict: Option<ConflictKind>,
    /// Report it as deleted by one side and changed by the other.
    modify_delete: bool,
}

struct Merger<'a, D: ObjectDatabase> {
    odb: &'a D,
    options: TreeMergeOptions<'a>,
    depth: usize,
    slots: BTreeMap<Vec<u8>, Slot>,
    /// What to print, by the path it is about.
    messages: BTreeMap<Vec<u8>, Vec<ReportLine>>,
    /// Paths with a [`ConflictKind::DirectoryRename`].
    unclear: BTreeSet<Vec<u8>>,
    /// Whether our and their side miss files that may have been renamed.
    searched: [bool; 2],
    /// See [`directories::taken_whole`].
    taken_whole: BTreeSet<Vec<u8>>,
    /// See [`TreeMerge::rename_limit_needed`].
    limit_needed: Option<usize>,
    /// Files that followed a directory: new path → original path by stage.
    moved: BTreeMap<Vec<u8>, [Option<Vec<u8>>; 3]>,
    /// Files the other side left alone, of which one side renamed, or has replaced
    /// the directory they are in.
    unremarkable: BTreeSet<Vec<u8>>,
}

/// The outcome of merging the content of two entries of the same type.
struct Content {
    version: Version,
    clean: bool,
}

impl<'a, D: ObjectDatabase> Merger<'a, D> {
    fn slot(&mut self, path: &[u8]) -> &mut Slot {
        if !self.slots.contains_key(path) {
            self.slots.insert(path.to_vec(), Slot::default());
        }
        self.slots.get_mut(path).expect("just inserted")
    }

    /// Records a line of output about `path`, made of `parts`.
    fn say(&mut self, path: &[u8], kind: &'static str, related: &[&[u8]], parts: &[&[u8]]) {
        self.messages
            .entry(path.to_vec())
            .or_default()
            .push(ReportLine {
                text: parts.concat(),
                detail: MergeMessage {
                    kind,
                    related: related.iter().map(|p| p.to_vec()).collect(),
                },
            });
    }

    /// Our (1) or their (2) side's name.
    fn side(&self, n: usize) -> &'a [u8] {
        self.options.labels[n]
    }

    // ---- renames -------------------------------------------------------

    /// Finds the files each side renamed and brings the versions of each
    /// together at the new path.
    fn renames(&mut self, base: &FlatTree, sides: &[FlatTree; 2]) -> Result<()> {
        let Some(options) = self.options.renames else {
            return Ok(());
        };
        // Those of the ancestors do not matter enough to follow directories.
        let follow = self.depth == 0 && self.options.directory_renames != DirectoryRenames::Ignore;
        let mut renamed = [BTreeMap::new(), BTreeMap::new()];
        let mut directories = [Renamed::default(), Renamed::default()];
        let gone = [0, 1].map(|n| directories::vacated(base, &sides[n]));
        let questions = gone
            .each_ref()
            .map(|gone| Questions::new(base, sides, gone));
        for n in 0..2 {
            renamed[n] = self.detect(base, sides, n, &questions[n], options)?;
        }
        let orders = [0, 1].map(|n| SearchOrder::new(base, sides, n));
        let two_rounds = self.limit_needed.is_none()
            && directories::two_rounds(base, sides, &orders, self.searched);
        if two_rounds {
            for n in 0..2 {
                let matters = directories::sources(base, &sides[n], &sides[1 - n], &gone[n]);
                renamed[n].retain(|old, _| matters.contains(&old[..]));
                // The second time around, directories only one side changed are
                // of no interest, unless a renamed file went there.
                let targets = directories::all(renamed[n].values());
                let paths = base.keys().filter(|p| {
                    let below = [p, &b"/"[..]].concat();
                    orders[n].own_directory(&below).is_some() && !targets.contains(&p[..])
                });
                self.unremarkable.extend(paths.cloned());
            }
        }
        self.taken_whole = directories::taken_whole(
            base,
            sides,
            &orders,
            &renamed,
            self.searched.map(|searched| two_rounds || !searched),
        );
        for n in 0..2 {
            if follow {
                let files = renamed[n].iter().map(|(old, new)| (&old[..], &new[..]));
                directories[n] = Renamed::conclude(files, &questions[n]);
            }
        }
        for dir in directories.iter().flat_map(|d| &d.split) {
            self.unclear(
                dir,
                "CONFLICT(directory rename unclear split)",
                &[],
                &[
                    b"CONFLICT (directory rename split): Unclear where to rename ",
                    dir,
                    b" to; it was renamed to multiple other directories, with no destination \
                      getting a majority of the files.",
                ],
            );
        }
        let [ours, theirs] = &mut directories;
        ours.drop_shared(theirs);
        for n in 0..2 {
            self.follow_directories(base, sides, &directories, n + 1, &mut renamed);
        }
        let sources: BTreeSet<Vec<u8>> = renamed.iter().flat_map(|r| r.keys()).cloned().collect();
        for old in &sources {
            match [renamed[0].get(old), renamed[1].get(old)] {
                [Some(a), Some(b)] if a == b => {
                    // Both the same way: only the ancestor's version is
                    // elsewhere.
                    let ancestor = self.slot(old).stages[0].take();
                    let slot = self.slot(a);
                    if slot.stages[0].is_none() {
                        slot.stages[0] = ancestor;
                    }
                }
                [Some(a), Some(b)] => self.renamed_twice(old, a, b)?,
                [Some(new), None] => self.renamed_once(old, new, 1)?,
                [None, Some(new)] => self.renamed_once(old, new, 2)?,
                [None, None] => {}
            }
        }
        Ok(())
    }

    /// The renames between the ancestor and side `n` of `sides`, old path → new
    /// path, as far as they matter for the merge.
    ///
    /// Files that are merely identical are always paired. Everything else is only
    /// compared if it matters, as in git: see [`Relevant`]. (This is not just
    /// faster: a file could otherwise take the place of one that matters.)
    fn detect(
        &mut self,
        base: &FlatTree,
        sides: &[FlatTree; 2],
        n: usize,
        questions: &Questions<'_>,
        options: &RenameOptions,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        // Empty files are all alike; one is not evidence of anything.
        let empty = crate::hash::hash_object(self.odb.algo(), ObjectType::Blob, b"");
        let order = SearchOrder::new(base, sides, n);
        let only_in = |x: &'_ FlatTree, y: &FlatTree| -> Vec<(Vec<u8>, Version)> {
            let mut list: Vec<(Vec<u8>, Version)> = x
                .iter()
                .filter(|(p, v)| !y.contains_key(*p) && v.1 != empty)
                .map(|(p, v)| (p.clone(), *v))
                .collect();
            order.sort(&mut list);
            list
        };
        let (deleted, added) = (only_in(base, &sides[n]), only_in(&sides[n], base));
        let gone = directories::vacated(base, &sides[n]);
        let relevant = Relevant {
            other: &sides[1 - n],
            deleted: &deleted,
            added: &added,
            matters: directories::sources(base, &sides[n], &sides[1 - n], &gone),
            questions,
            gone,
        };
        if !deleted
            .iter()
            .any(|(p, _)| relevant.matters.contains(&p[..]))
        {
            return Ok(BTreeMap::new());
        }
        fn candidates(list: &[(Vec<u8>, Version)]) -> Vec<Candidate<'_>> {
            list.iter()
                .map(|(p, (mode, id))| Candidate::new(p, *mode, *id))
                .collect()
        }
        let found = rename::detect_for_merge(
            &candidates(&deleted),
            &candidates(&added),
            options,
            relevant,
            |_, c| read_blob(self.odb, &c.id),
        )?;
        self.limit_needed = self.limit_needed.max(found.limit_needed);
        Ok(found
            .pairs
            .iter()
            .map(|p| (deleted[p.deleted].0.clone(), added[p.added].0.clone()))
            .collect())
    }

    /// Moves the files `side` added to a directory the other side renamed along
    /// to the new directory. `renamed`, the renames of both sides, is brought up
    /// to date.
    fn follow_directories(
        &mut self,
        base: &FlatTree,
        sides: &[FlatTree; 2],
        directories: &[Renamed; 2],
        side: usize,
        renamed: &mut [BTreeMap<Vec<u8>, Vec<u8>>; 2],
    ) {
        let (tree, other) = (&sides[side - 1], &sides[2 - side]);
        let (own, others) = (&directories[side - 1], &directories[2 - side]);
        // Paths that would have to be in two places at once: something of the
        // other side would move here, while this moves on.
        let crossed: BTreeSet<Vec<u8>> = other
            .keys()
            .filter(|p| !base.contains_key(*p))
            .filter_map(|p| own.destination(p))
            .collect();
        // New path → the paths that would end up there.
        let mut targets: BTreeMap<Vec<u8>, Vec<&[u8]>> = BTreeMap::new();
        let mut moves = Vec::new();
        for path in tree.keys().filter(|p| !base.contains_key(*p)) {
            let Some((old, new)) = others.around(path) else {
                continue;
            };
            if crossed.contains(path) {
                continue;
            }
            if own.contains(new) {
                self.say(
                    old,
                    "Directory rename skipped since directory was renamed on both sides",
                    &[path, new],
                    &[
                        b"WARNING: Avoiding applying ",
                        old,
                        b" -> ",
                        new,
                        b" rename to ",
                        path,
                        b", because ",
                        new,
                        b" itself was renamed.",
                    ],
                );
                continue;
            }
            let to = directories::moved(path, old, new);
            targets.entry(to.clone()).or_default().push(path);
            moves.push((path, to));
        }

        // Directories are in the way if this side has them, and also if git had
        // no reason to look into them.
        let mut there = directories::all(tree.keys());
        let taken_whole = core::mem::take(&mut self.taken_whole);
        there.extend(taken_whole.iter().map(|dir| &dir[..]));
        // The files among them that were renamed: new path → old path.
        let origins: BTreeMap<Vec<u8>, Vec<u8>> = renamed[side - 1]
            .iter()
            .map(|(old, new)| (new.clone(), old.clone()))
            .collect();
        for (path, to) in moves {
            let Some(from) = targets.get(&to) else {
                continue; // reported before
            };
            // Moved out of the directory, a file may now be moved back.
            let back = from.len() == 1 && renamed[side - 1].get(&to) == Some(path);
            if directories::parents(&to).any(|dir| taken_whole.contains(dir)) {
                // Not looked into either. If this side deleted what was there,
                // and the other left it alone, the place is free.
                let slot = self.slot(&to);
                if slot.stages[side].is_none() && slot.stages[0] == slot.stages[3 - side] {
                    slot.stages = [None; 3];
                }
            }
            let stages = self.slot(&to).stages;
            if stages[side].is_some() || stages[0].is_some() && !back || there.contains(&to[..]) {
                self.unclear(
                    &to,
                    "CONFLICT (file in way of directory rename)",
                    from,
                    &[
                        b"CONFLICT (implicit dir rename): Existing file/dir at ",
                        &to,
                        b" in the way of implicit directory rename(s) putting the following \
                          path(s) there: ",
                        &from.join(&b", "[..]),
                        b".",
                    ],
                );
                targets.remove(&to);
            } else if from.len() > 1 {
                self.unclear(
                    &to,
                    "CONFLICT(directory rename collision)",
                    from,
                    &[
                        b"CONFLICT (implicit dir rename): Cannot map more than one path to ",
                        &to,
                        b"; implicit directory renames tried to put these paths there: ",
                        &from.join(&b", "[..]),
                    ],
                );
                targets.remove(&to);
            } else {
                let origin = origins.get(path).map(Vec::as_slice);
                self.follow_directory(path, &to, side, origin);
                if let Some(old) = origin {
                    renamed[side - 1].insert(old.to_vec(), to.clone());
                }
                // Back where it was, it was not renamed at all. (Where both
                // sides renamed the file, git sees that only for ours.)
                let twice = renamed[2 - side].contains_key(&to);
                if back && (side == 1 || !twice) {
                    renamed[side - 1].remove(&to);
                    let slot = self.slot(&to);
                    if twice {
                        slot.conflict = None;
                    } else if slot.stages[3 - side].is_none() && slot.conflict.is_none() {
                        // Deleted by the other side. Even if the content is the
                        // ancestor's, this side did something with the file.
                        slot.conflict = Some(ConflictKind::ModifyDelete);
                    }
                }
            }
        }
        self.taken_whole = taken_whole;
    }

    /// Records that a renamed directory leaves a question open about `path`.
    fn unclear(&mut self, path: &[u8], kind: &'static str, related: &[&[u8]], parts: &[&[u8]]) {
        self.say(path, kind, related, parts);
        self.unclear.insert(path.to_vec());
    }

    /// `side` added `path` (perhaps by renaming a file, `origin`), but the other side renamed the directory: `to` is the right place now.
    fn follow_directory(&mut self, path: &[u8], to: &[u8], side: usize, origin: Option<&[u8]>) {
        let version = self.slot(path).stages[side].take();
        self.slot(to).stages[side] = version;
        self.moved.entry(to.to_vec()).or_default()[side] = Some(path.to_vec());
        let what = match origin {
            Some(old) => [old, b" renamed to ", path].concat(),
            None => [path, b" added"].concat(),
        };
        let sides = [self.side(side), self.side(3 - side)];
        // The comma is git's.
        let comma: &[u8] = if origin.is_some() { b"," } else { b"" };
        let conflict = self.options.directory_renames == DirectoryRenames::Conflict;
        let (before, after): (&[u8], &[u8]) = match conflict {
            true => (
                b"CONFLICT (file location): ",
                b", suggesting it should perhaps be moved to ",
            ),
            false => (b"Path updated: ", b"; moving it to "),
        };
        self.say(
            to,
            if conflict {
                "CONFLICT (directory rename suggested)"
            } else {
                "Path updated due to directory rename"
            },
            &[path],
            &[
                before,
                &what,
                b" in ",
                sides[0],
                comma,
                b" inside a directory that was renamed in ",
                sides[1],
                after,
                to,
                b".",
            ],
        );
        if conflict {
            self.slot(to).conflict = Some(ConflictKind::FileLocation);
        }
    }

    /// `side` renamed `old` to `new`; the other side did not rename it.
    fn renamed_once(&mut self, old: &[u8], new: &[u8], side: usize) -> Result<()> {
        let other = 3 - side;
        let source = self.slot(old).stages;
        let (Some(ancestor), theirs) = (source[0], source[other]) else {
            return Ok(());
        };
        if theirs == Some(ancestor) && self.slot(new).conflict.is_none() {
            // The other side did not touch it: a deletion here and an addition
            // there describe the same thing.
            self.unremarkable.insert(old.to_vec());
            return Ok(());
        }
        // Something else in place of the old file is not a new version of it.
        let theirs = theirs.filter(|t| same_type(t.0, ancestor.0));
        let slot = self.slot(old);
        slot.stages[0] = None;
        if theirs.is_some() {
            slot.stages[other] = None;
        }
        let taken = self.slot(new).stages[other].is_some();
        match theirs {
            None => {
                let sides = [self.side(side), self.side(other)];
                self.say(
                    new,
                    "CONFLICT (rename/delete)",
                    &[old],
                    &[
                        b"CONFLICT (rename/delete): ",
                        old,
                        b" renamed to ",
                        new,
                        b" in ",
                        sides[0],
                        b", but deleted in ",
                        sides[1],
                        b".",
                    ],
                );
                let slot = self.slot(new);
                slot.conflict = Some(ConflictKind::RenameDelete);
                if !taken {
                    slot.stages[0] = Some(ancestor);
                }
            }
            Some(theirs) => {
                let mut names = [old.to_vec(), new.to_vec(), new.to_vec()];
                names[other] = old.to_vec();
                if !taken {
                    let slot = self.slot(new);
                    // The new path may be the old one of another rename.
                    slot.stages[0] = Some(ancestor);
                    slot.stages[other] = Some(theirs);
                    slot.names = Some(names);
                    return Ok(());
                }
                // The other side has a file of its own there. First bring the
                // renamed one up to date, then the two compete for the path.
                let mut versions = [Some(ancestor), None, None];
                versions[side] = self.slot(new).stages[side];
                versions[other] = Some(theirs);
                let merged = self.content(old, versions, Some(&names), 1)?;
                if !merged.clean {
                    self.say(
                        new,
                        "CONFLICT (rename involved in collision)",
                        &[old],
                        &[
                            b"CONFLICT (rename involved in collision): rename of ",
                            old,
                            b" -> ",
                            new,
                            b" has content conflicts AND collides with another path; this \
                              may result in nested conflict markers.",
                        ],
                    );
                }
                self.slot(new).stages[side] = Some(merged.version);
            }
        }
        Ok(())
    }

    /// We renamed `old` to `a`, and they renamed it to `b`.
    fn renamed_twice(&mut self, old: &[u8], a: &[u8], b: &[u8]) -> Result<()> {
        let ancestor = self.slot(old).stages[0];
        let versions = [ancestor, self.slot(a).stages[1], self.slot(b).stages[2]];
        let names = [old.to_vec(), a.to_vec(), b.to_vec()];
        let merged = self.content(old, versions, Some(&names), 1)?;
        let sides = [self.side(1), self.side(2)];
        self.say(
            old,
            "CONFLICT (rename/rename)",
            &[a, b],
            &[
                b"CONFLICT (rename/rename): ",
                old,
                b" renamed to ",
                a,
                b" in ",
                sides[0],
                b" and to ",
                b,
                b" in ",
                sides[1],
                b".",
            ],
        );
        let kind = Some(ConflictKind::RenameRename);
        self.slot(old).conflict = kind;
        for (path, side) in [(a, 1), (b, 2)] {
            let slot = self.slot(path);
            slot.stages[side] = Some(merged.version);
            slot.conflict = kind;
        }
        Ok(())
    }

    // ---- single paths --------------------------------------------------

    /// Settles every path and writes the result.
    fn finish(mut self, ours: &FlatTree) -> Result<TreeMerge> {
        let mut settled: BTreeMap<Vec<u8>, Settled> = BTreeMap::new();
        let taken: BTreeSet<Vec<u8>> = self.slots.keys().cloned().collect();
        let slots = core::mem::take(&mut self.slots);
        let mut directories: BTreeSet<&[u8]> = BTreeSet::new();
        for (path, _) in slots.iter().filter(|(_, slot)| slot.survives()) {
            let slashes = path.iter().enumerate().filter(|(_, b)| **b == b'/');
            directories.extend(slashes.map(|(at, _)| &path[..at]));
        }
        for (path, slot) in &slots {
            if !directories.contains(&path[..]) {
                settled.extend(self.settle(path, slot, &taken)?);
                continue;
            }
            if !slot.survives() {
                // One side replaced the file by a directory, the other left it
                // alone: nobody wants it any more. git still says that it is
                // moved aside, provided it looked for renames without finding
                // out where the file went.
                if slot.conflict.is_none()
                    && !self.unremarkable.contains(path)
                    && let Some(kept) = (1..3).find(|&n| slot.stages[n].is_some())
                    && self.searched[2 - kept]
                {
                    let to = unique_path(path, self.side(kept), |p| taken.contains(p));
                    self.say_in_the_way(path, kept, &to);
                }
                // The ancestor's version alone cannot be recorded for what is a
                // directory now, and it would be of no use.
                continue;
            }
            // A file, where the other side has a directory of the same name
            // with something in it: the file makes way.
            let below = [&path[..], b"/"].concat();
            let named = match ours.range(below.clone()..).next() {
                Some((p, _)) if p.starts_with(&below) => 2,
                _ => 1,
            };
            // If the directory only got here by a rename, git names the file after
            // our side, whoever it is from.
            let side = match slot.stages {
                [_, Some(_), None] => 1,
                [_, None, Some(_)] => 2,
                _ => named,
            };
            let to = unique_path(path, self.side(named), |p| {
                taken.contains(p) || settled.contains_key(p) || directories.contains(p)
            });
            self.say_in_the_way(path, named, &to);
            for (path, mut s) in self.settle(&to, slot, &taken)? {
                // Merged cleanly, only its place is in doubt.
                let located = s.conflict == Some(ConflictKind::FileLocation)
                    && s.stages[1].is_some()
                    && s.stages[2].is_some();
                if s.conflict.is_none() || located {
                    s.conflict = Some(ConflictKind::FileDirectory);
                    s.stages = [None; 3];
                    s.stages[side] = s.result;
                }
                settled.insert(path, s);
            }
        }

        for (path, s) in settled.iter().filter(|(_, s)| s.modify_delete) {
            let (kept, gone) = if s.stages[1].is_some() {
                (1, 2)
            } else {
                (2, 1)
            };
            let names = [self.side(kept), self.side(gone)];
            self.say(
                path,
                "CONFLICT (modify/delete)",
                &[],
                &[
                    b"CONFLICT (modify/delete): ",
                    path,
                    b" deleted in ",
                    names[1],
                    b" and modified in ",
                    names[0],
                    b".  Version ",
                    names[0],
                    b" of ",
                    path,
                    b" left in tree.",
                ],
            );
        }

        let mut entries = Vec::new();
        let mut conflicts = Vec::new();
        for (path, s) in settled {
            if let Some((mode, id)) = s.result {
                entries.push((path.clone(), mode, id));
            }
            if let Some(kind) = s.conflict
                && s.stages.iter().any(Option::is_some)
            {
                conflicts.push(Conflict {
                    path,
                    kind,
                    stages: s.stages,
                });
            }
        }
        for path in core::mem::take(&mut self.unclear) {
            // Any other conflict there is reason enough to stop.
            if !conflicts.iter().any(|c| c.path == path) {
                conflicts.push(Conflict {
                    path,
                    kind: ConflictKind::DirectoryRename,
                    stages: [None; 3],
                });
            }
        }
        conflicts.sort_by(|a, b| a.path.cmp(&b.path));
        let mut message_paths = Vec::new();
        let mut messages = Vec::new();
        let mut message_details = Vec::new();
        for (path, reports) in self.messages {
            for report in reports {
                message_paths.push(path.clone());
                messages.push(report.text);
                message_details.push(report.detail);
            }
        }
        Ok(TreeMerge {
            tree: write_tree_from_entries(self.odb, entries)?,
            conflicts,
            message_paths,
            messages,
            message_details,
            rename_limit_needed: self.limit_needed,
        })
    }

    /// Reports that the file `path` of `side` goes to `to`, because there is a
    /// directory at `path`.
    fn say_in_the_way(&mut self, path: &[u8], side: usize, to: &[u8]) {
        self.say(
            to,
            "CONFLICT (file/directory)",
            &[path],
            &[
                b"CONFLICT (file/directory): directory in the way of ",
                path,
                b" from ",
                self.side(side),
                b"; moving it to ",
                to,
                b" instead.",
            ],
        );
    }

    /// Settles one path by its three versions. Usually yields that path; if
    /// two different types of files compete for it, one or both get another.
    fn settle(
        &mut self,
        path: &[u8],
        slot: &Slot,
        taken: &BTreeSet<Vec<u8>>,
    ) -> Result<Vec<(Vec<u8>, Settled)>> {
        let [base, ours, theirs] = slot.stages;
        let done = |result, conflict| {
            alloc::vec![(
                path.to_vec(),
                Settled {
                    result,
                    stages: slot.stages,
                    conflict,
                    modify_delete: false,
                },
            )]
        };
        if slot.conflict.is_none() {
            if ours == theirs || theirs == base {
                return Ok(done(ours, None));
            }
            if ours == base {
                return Ok(done(theirs, None));
            }
        }
        match (ours, theirs) {
            (Some(a), Some(b)) if same_type(a.0, b.0) => {
                let mut names = slot.names.clone();
                if let Some(originals) = self.moved.get(path) {
                    let names = names.get_or_insert_with(|| [(); 3].map(|()| path.to_vec()));
                    for (name, original) in names.iter_mut().zip(originals) {
                        if let Some(original) = original {
                            name.clone_from(original);
                        }
                    }
                }
                let merged = self.content(path, slot.stages, names.as_ref(), 0)?;
                let kind = match base {
                    _ if a.0 == FileMode::Gitlink => ConflictKind::Submodule,
                    Some(_) => ConflictKind::Content,
                    None => ConflictKind::AddAdd,
                };
                if !merged.clean {
                    let what: &[u8] = match kind {
                        ConflictKind::Submodule => b"submodule",
                        ConflictKind::Content => b"content",
                        _ => b"add/add",
                    };
                    self.say(
                        path,
                        "CONFLICT (contents)",
                        &[],
                        &[b"CONFLICT (", what, b"): Merge conflict in ", path],
                    );
                }
                let kind = if merged.clean {
                    slot.conflict
                } else {
                    Some(kind)
                };
                Ok(done(Some(merged.version), kind))
            }
            (Some(a), Some(b)) => {
                let kind = Some(ConflictKind::DistinctTypes);
                let regular = [a, b].map(|v| is_file(v.0));
                // The regular file makes way; between others, both do.
                let both = !regular[0] && !regular[1];
                let how: &[u8] = if both { b"both" } else { b"one" };
                let mut out = Vec::new();
                for (side, v) in [(1, a), (2, b)] {
                    let moves = both || regular[side - 1];
                    let to = match moves {
                        true => unique_path(path, self.side(side), |p| taken.contains(p)),
                        false => path.to_vec(),
                    };
                    let mut stages = [base.filter(|o| same_type(o.0, v.0)), None, None];
                    stages[side] = Some(v);
                    out.push((
                        to,
                        Settled {
                            result: Some(v),
                            stages,
                            conflict: kind,
                            modify_delete: false,
                        },
                    ));
                }
                let related: Vec<_> = out
                    .iter()
                    .map(|(to, _)| to.as_slice())
                    .filter(|to| *to != path)
                    .collect();
                self.say(
                    path,
                    "CONFLICT (distinct modes)",
                    &related,
                    &[
                        b"CONFLICT (distinct types): ",
                        path,
                        b" had different types on each side; renamed ",
                        how,
                        b" of them so each can be recorded somewhere.",
                    ],
                );
                Ok(out)
            }
            (None, None) => Ok(done(None, slot.conflict)),
            (one, other) => {
                let survivor = one.or(other);
                if slot.conflict.is_none() && self.only_renormalized(path, base, survivor)? {
                    return Ok(done(None, None));
                }
                // Of a rename, only a change to the content is worth a word.
                let modify_delete = base.is_some()
                    && (survivor != base || slot.conflict == Some(ConflictKind::ModifyDelete));
                let result = if self.depth > 0 && base.is_some() {
                    base
                } else {
                    survivor
                };
                let mut out = done(result, slot.conflict.or(Some(ConflictKind::ModifyDelete)));
                out[0].1.modify_delete = modify_delete;
                Ok(out)
            }
        }
    }

    /// Whether two versions of a file differ in nothing but what
    /// [`TreeMergeOptions::renormalize`] undoes.
    fn only_renormalized(
        &self,
        path: &[u8],
        base: Option<Version>,
        now: Option<Version>,
    ) -> Result<bool> {
        let (Some(renormalize), Some(base), Some(now)) = (self.options.renormalize, base, now)
        else {
            return Ok(false);
        };
        if base.0 != now.0 || !is_file(now.0) {
            return Ok(false);
        }
        let read = |id| renormalize(path, read_blob(self.odb, id)?);
        Ok(read(&base.1)? == read(&now.1)?)
    }

    /// Merges the content of two entries of the same type that are not both
    /// settled by the ancestor's version. `names` are the paths the versions
    /// come from; `nested` widens the conflict markers, when the result goes
    /// into another merge.
    fn content(
        &mut self,
        path: &[u8],
        versions: [Option<Version>; 3],
        names: Option<&[Vec<u8>; 3]>,
        nested: usize,
    ) -> Result<Content> {
        let [base, Some(a), Some(b)] = versions else {
            return Err(Error::Unsupported("merge: a side is missing".into()));
        };
        // An ancestor of another type has nothing to say about the content.
        let ancestor = base.filter(|o| same_type(o.0, a.0));
        // The executable bit, merged by itself.
        let (mode, mode_clean) = if a.0 == b.0 || base.is_some_and(|o| o.0 == a.0) {
            (b.0, true)
        } else {
            (a.0, base.is_some_and(|o| o.0 == b.0))
        };
        let done = |id, clean| {
            Ok(Content {
                version: (mode, id),
                clean: clean && mode_clean,
            })
        };
        if a.1 == b.1 || ancestor.is_some_and(|o| o.1 == b.1) {
            return done(a.1, true);
        }
        if ancestor.is_some_and(|o| o.1 == a.1) {
            return done(b.1, true);
        }
        let favor = if self.depth == 0 {
            self.options.favor
        } else {
            None
        };
        let preferred = favor.map(|side| if side == Favor::Ours { a.1 } else { b.1 });
        let fallback = match ancestor {
            Some(o) if self.depth > 0 => o.1,
            _ => a.1,
        };
        match a.0 {
            FileMode::Regular | FileMode::Executable => {}
            FileMode::Gitlink => {
                let commits = [ancestor, Some(a), Some(b)].map(|v| v.map(|v| v.1));
                let decided = match self.options.submodules {
                    Some(decide) if self.depth == 0 => decide(path, commits),
                    _ => SubmoduleMerge::Conflict(String::new()),
                };
                return match decided {
                    SubmoduleMerge::FastForward(id) => {
                        let hex = id.to_hex();
                        self.say(
                            path,
                            "Fast-forwarding submodule",
                            &[],
                            &[
                                b"Note: Fast-forwarding submodule ",
                                path,
                                b" to ",
                                hex.as_bytes(),
                            ],
                        );
                        done(id, true)
                    }
                    SubmoduleMerge::Conflict(why) => {
                        if !why.is_empty() {
                            let kind = if why.ends_with("(not checked out)") {
                                "CONFLICT (submodule not initialized)"
                            } else if why.ends_with("(commits not present)") {
                                "CONFLICT (submodule history not available)"
                            } else if why.ends_with("(no merge base)") {
                                "CONFLICT (submodule lacks merge base)"
                            } else if why.ends_with("(commits don't follow merge-base)") {
                                "CONFLICT (submodule may have rewinds)"
                            } else {
                                "CONFLICT (submodule)"
                            };
                            self.say(path, kind, &[], &[why.as_bytes()]);
                        }
                        done(fallback, false)
                    }
                };
            }
            _ => return done(preferred.unwrap_or(fallback), preferred.is_some()),
        }

        let read = |id: ObjectId| {
            let blob = read_blob(self.odb, &id)?;
            match self.options.renormalize {
                Some(renormalize) => renormalize(path, blob),
                None => Ok(blob),
            }
        };
        let old = match ancestor {
            Some(o) => read(o.1)?,
            None => Vec::new(),
        };
        let (ours, theirs) = (read(a.1)?, read(b.1)?);
        let attribute = |name| match self.options.attributes {
            Some(attributes) => attributes.get(path, name),
            None => AttributeValue::Unspecified,
        };
        let mut driver = attribute("merge");
        if let Some(cfg) = self.options.driver_config {
            if driver == AttributeValue::Unspecified
                && let Some(default) = cfg.get("merge", None, "default")
            {
                driver = AttributeValue::Value(default.as_bytes().to_vec());
            }
            if self.depth > 0
                && let AttributeValue::Value(name) = &driver
                && let Ok(name) = core::str::from_utf8(name)
                && let Some(recursive) = cfg.get("merge", Some(name), "recursive")
            {
                driver = AttributeValue::Value(recursive.as_bytes().to_vec());
            }
        }
        let pointers = [&ours, &theirs].iter().any(|c| Pointer::parse(c).is_ok())
            && self.options.attributes.is_some_and(|a| a.is_lfs(path));
        let union = matches!(&driver, AttributeValue::Value(v) if v == b"union");
        let binary = match &driver {
            AttributeValue::Unset => true,
            AttributeValue::Value(v) => v == b"binary",
            _ => false,
        };
        // Names are only worth showing where they differ.
        let labels = match names {
            Some(n) if n[1] != n[2] => {
                let mut with_names = self.options.labels.map(<[u8]>::to_vec);
                for (label, name) in with_names.iter_mut().zip(n) {
                    label.push(b':');
                    label.extend_from_slice(name);
                }
                with_names
            }
            _ => self.options.labels.map(<[u8]>::to_vec),
        };
        let size = match attribute("conflict-marker-size") {
            AttributeValue::Value(v) => core::str::from_utf8(&v)
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|n| (1..=1000).contains(n)),
            _ => None,
        };
        let marker_size = size.unwrap_or(7) + 2 * self.depth + nested;
        if let Some(run) = self.options.driver
            && let AttributeValue::Value(name) = &driver
            && let Ok(name) = core::str::from_utf8(name)
            && let Some(result) = run(DriverInput {
                name,
                path,
                versions: [&old, &ours, &theirs],
                labels: labels.each_ref().map(Vec::as_slice),
                marker_size,
            })?
        {
            let id = self.odb.write(ObjectType::Blob, &result.merged)?;
            self.say(path, "Auto-merging", &[], &[b"Auto-merging ", path]);
            return done(id, !result.conflicted);
        }
        let clean;
        let id;
        if binary || pointers || [&old, &ours, &theirs].iter().any(|c| is_binary(c)) {
            if let Some(id) = preferred {
                self.say(path, "Auto-merging", &[], &[b"Auto-merging ", path]);
                return done(id, true);
            }
            self.say(
                path,
                "CONFLICT (binary)",
                &[],
                &[
                    b"warning: Cannot merge binary files: ",
                    path,
                    b" (",
                    &labels[1],
                    b" vs. ",
                    &labels[2],
                    b")",
                ],
            );
            (id, clean) = (fallback, false);
        } else {
            let options = Merge3Options::new()
                .with_style(self.options.style)
                .with_labels(&labels[1], &labels[0], &labels[2])
                .with_marker_size(marker_size)
                .with_favor(favor)
                .with_union(union);
            let merged = merge3_with(&old, &ours, &theirs, &options);
            id = self.odb.write(ObjectType::Blob, &merged.merged)?;
            clean = !merged.conflicted;
        }
        self.say(path, "Auto-merging", &[], &[b"Auto-merging ", path]);
        done(id, clean)
    }
}

/// What to look for when detecting the renames of one side of a merge.
struct Relevant<'a> {
    /// The other side.
    other: &'a FlatTree,
    /// The candidates.
    deleted: &'a [(Vec<u8>, Version)],
    added: &'a [(Vec<u8>, Version)],
    /// The files that matter ([`directories::sources`]).
    matters: BTreeSet<&'a [u8]>,
    /// The directories that may have been renamed.
    questions: &'a Questions<'a>,
    /// All directories that are gone.
    gone: BTreeSet<&'a [u8]>,
}

impl Relevant<'_> {
    /// The paths of `pairs`.
    fn files<'p>(&'p self, pairs: &'p [RenamePair]) -> impl Iterator<Item = (&'p [u8], &'p [u8])> {
        let files = pairs.iter();
        files.map(|p| (&self.deleted[p.deleted].0[..], &self.added[p.added].0[..]))
    }
}

impl Focus for Relevant<'_> {
    /// Drops the files the other side has unchanged, unless they are from a
    /// directory in question.
    fn after_exact(&self, pairs: &[RenamePair], left: &mut Vec<usize>) -> rename::Directories {
        left.retain(|&d| self.matters.contains(&self.deleted[d].0[..]));
        self.questions
            .about_all(&self.gone)
            .guess(self.files(pairs))
    }

    /// Drops unchanged files from directories about which there is no question any
    /// more.
    fn after_names(&self, pairs: &[RenamePair], left: &mut Vec<usize>) {
        let unpaired: Vec<&[u8]> = left.iter().map(|&d| &self.deleted[d].0[..]).collect();
        let undecided = self.questions.undecided(&unpaired, self.files(pairs));
        left.retain(|&d| {
            let (path, version) = &self.deleted[d];
            self.other.get(path) != Some(version) || undecided.contains(&path[..])
        });
    }
}

/// `path~side`, with a number added if `taken` says that exists. A `/` in the
/// name of the side becomes `_`.
fn unique_path(path: &[u8], side: &[u8], taken: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut name = path.to_vec();
    name.push(b'~');
    name.extend(side.iter().map(|&b| if b == b'/' { b'_' } else { b }));
    let plain = name.len();
    let mut n = 0;
    while taken(&name) {
        name.truncate(plain);
        name.extend_from_slice(format!("_{n}").as_bytes());
        n += 1;
    }
    name
}

fn is_file(mode: FileMode) -> bool {
    matches!(mode, FileMode::Regular | FileMode::Executable)
}

/// Whether both are the same type of entry, the executable bit aside.
fn same_type(a: FileMode, b: FileMode) -> bool {
    a == b || (is_file(a) && is_file(b))
}

/// git's idea of binary: a NUL among the first 8000 bytes.
fn is_binary(content: &[u8]) -> bool {
    content.iter().take(8000).any(|&b| b == 0)
}

fn read_blob<D: ObjectDatabase>(odb: &D, id: &ObjectId) -> Result<Vec<u8>> {
    match Object::parse(
        odb.algo(),
        ObjectType::Blob,
        &odb.read_typed(id, ObjectType::Blob)?,
    )? {
        Object::Blob(b) => Ok(b),
        _ => Err(Error::Parse("merge: expected a blob".into())),
    }
}
