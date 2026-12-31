//! Three-way merge of trees: which file, from which side, ends up where.
//!
//! [`merge_trees_with`] works on whole trees, flattened to paths, in three
//! steps:
//!
//! 1. **Renames.** A file one side renamed and the other side changed is one
//!    file, not a deletion and an addition: the other side's change is applied
//!    at the new path. Renames that make no difference are left alone.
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
//! What git does and this module does not: noticing that a *directory* was
//! renamed (a file added to the old directory on the other side stays where it
//! was added), and running external merge drivers.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::diff::{ConflictStyle, Merge3Options, merge3_with};
use crate::error::{Error, Result};
use crate::lfs::Pointer;
use crate::lfs::attributes::{AttributeValue, Attributes};
use crate::object::tree::FileMode;
use crate::object::{Object, ObjectType};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::rename::{self, Candidate, RenameOptions};
use crate::tree_builder::write_tree_from_entries;
use crate::walk;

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
    /// The ancestor's, our and their version: the index stages 1, 2 and 3.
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

/// Settings for [`merge_trees_with`].
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct TreeMergeOptions<'a> {
    /// What the ancestor, our and their side are called in conflict markers,
    /// messages and the names of files moved aside.
    pub labels: [&'a [u8]; 3],
    /// What a content conflict shows.
    pub style: ConflictStyle,
    /// How renames are detected; `None` turns that off.
    pub renames: Option<&'a RenameOptions>,
    /// The attributes of the files: `merge` (`union`, `binary` or unset; other
    /// drivers are not run) and `conflict-marker-size` are honoured, and Git
    /// LFS pointers are treated as the binary files they stand for.
    pub attributes: Option<&'a Attributes>,
    /// Decides on submodules both sides moved. Without it, that is always a
    /// conflict.
    pub submodules: Option<&'a SubmoduleDecider<'a>>,
}

impl core::fmt::Debug for TreeMergeOptions<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TreeMergeOptions")
            .field("labels", &self.labels.map(String::from_utf8_lossy))
            .field("style", &self.style)
            .field("renames", &self.renames)
            .field("submodules", &self.submodules.is_some())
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
            renames: None,
            attributes: None,
            submodules: None,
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
}

/// The rename settings `git merge` uses by default.
pub fn default_merge_renames() -> RenameOptions {
    RenameOptions::new().with_limit(MERGE_RENAME_LIMIT)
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
    let flat = |id: Option<&ObjectId>| match id {
        Some(id) => walk::flatten_tree(odb, id),
        None => Ok(FlatTree::new()),
    };
    let sides = [flat(Some(ours))?, flat(Some(theirs))?];
    let base = flat(base)?;
    let mut merger = Merger {
        odb,
        options: *options,
        depth,
        slots: BTreeMap::new(),
        messages: BTreeMap::new(),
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
        let mut common: Vec<ObjectId> = Vec::new();
        for m in &merged {
            for b in walk::merge_bases(odb, m, &next)? {
                if !common.contains(&b) {
                    common.push(b);
                }
            }
        }
        let mut best = Vec::new();
        for (i, b) in common.iter().enumerate() {
            let mut redundant = false;
            for (j, other) in common.iter().enumerate() {
                redundant |= i != j && walk::is_ancestor(odb, b, other)?;
            }
            if !redundant {
                best.push(*b);
            }
        }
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
    messages: BTreeMap<Vec<u8>, Vec<Vec<u8>>>,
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
    fn say(&mut self, path: &[u8], parts: &[&[u8]]) {
        self.messages
            .entry(path.to_vec())
            .or_default()
            .push(parts.concat());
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
        let mut renamed = [BTreeMap::new(), BTreeMap::new()];
        for (side, renamed) in sides.iter().zip(&mut renamed) {
            *renamed = self.detect(base, side, options)?;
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

    /// The renames between the ancestor and one side, old path → new path.
    fn detect(
        &self,
        base: &FlatTree,
        side: &FlatTree,
        options: &RenameOptions,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        // Empty files are all alike; one is not evidence of anything.
        let empty = crate::hash::hash_object(self.odb.algo(), ObjectType::Blob, b"");
        let only_in = |x: &'_ FlatTree, y: &FlatTree| -> Vec<(Vec<u8>, Version)> {
            x.iter()
                .filter(|(p, v)| !y.contains_key(*p) && v.1 != empty)
                .map(|(p, v)| (p.clone(), *v))
                .collect()
        };
        let (gone, added) = (only_in(base, side), only_in(side, base));
        fn candidates(list: &[(Vec<u8>, Version)]) -> Vec<Candidate<'_>> {
            list.iter()
                .map(|(p, (mode, id))| Candidate::new(p, *mode, *id))
                .collect()
        }
        let found = rename::detect(&candidates(&gone), &candidates(&added), options, |_, c| {
            read_blob(self.odb, &c.id)
        })?;
        Ok(found
            .pairs
            .iter()
            .map(|p| (gone[p.deleted].0.clone(), added[p.added].0.clone()))
            .collect())
    }

    /// `side` renamed `old` to `new`; the other side did not rename it.
    fn renamed_once(&mut self, old: &[u8], new: &[u8], side: usize) -> Result<()> {
        let other = 3 - side;
        let source = self.slot(old).stages;
        let (Some(ancestor), theirs) = (source[0], source[other]) else {
            return Ok(());
        };
        if theirs == Some(ancestor) {
            // The other side did not touch it: a deletion here and an addition
            // there describe the same thing.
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
            if !directories.contains(&path[..]) || !slot.survives() {
                settled.extend(self.settle(path, slot, &taken)?);
                continue;
            }
            // A file, where the other side has a directory of the same name
            // with something in it: the file makes way.
            let below = [&path[..], b"/"].concat();
            let side = match ours.range(below.clone()..).next() {
                Some((p, _)) if p.starts_with(&below) => 2,
                _ => 1,
            };
            let from = self.side(side);
            let to = unique_path(path, from, |p| {
                taken.contains(p) || settled.contains_key(p) || directories.contains(p)
            });
            self.say(
                &to,
                &[
                    b"CONFLICT (file/directory): directory in the way of ",
                    path,
                    b" from ",
                    from,
                    b"; moving it to ",
                    &to,
                    b" instead.",
                ],
            );
            for (path, mut s) in self.settle(&to, slot, &taken)? {
                if s.conflict.is_none() {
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
        Ok(TreeMerge {
            tree: write_tree_from_entries(self.odb, entries)?,
            conflicts,
            messages: self.messages.into_values().flatten().collect(),
        })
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
                let merged = self.content(path, slot.stages, slot.names.as_ref(), 0)?;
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
                    self.say(path, &[b"CONFLICT (", what, b"): Merge conflict in ", path]);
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
                self.say(
                    path,
                    &[
                        b"CONFLICT (distinct types): ",
                        path,
                        b" had different types on each side; renamed ",
                        how,
                        b" of them so each can be recorded somewhere.",
                    ],
                );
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
                Ok(out)
            }
            (None, None) => Ok(done(None, slot.conflict)),
            (one, other) => {
                let survivor = one.or(other);
                // Of a rename, only a change to the content is worth a word.
                let modify_delete = base.is_some() && survivor != base;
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
                            self.say(path, &[why.as_bytes()]);
                        }
                        done(fallback, false)
                    }
                };
            }
            _ => return done(fallback, false),
        }

        let old = match ancestor {
            Some(o) => read_blob(self.odb, &o.1)?,
            None => Vec::new(),
        };
        let (ours, theirs) = (read_blob(self.odb, &a.1)?, read_blob(self.odb, &b.1)?);
        let attribute = |name| match self.options.attributes {
            Some(attributes) => attributes.get(path, name),
            None => AttributeValue::Unspecified,
        };
        let driver = attribute("merge");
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
        let clean;
        let id;
        if binary || pointers || [&old, &ours, &theirs].iter().any(|c| is_binary(c)) {
            self.say(
                path,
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
            let size = match attribute("conflict-marker-size") {
                AttributeValue::Value(v) => core::str::from_utf8(&v)
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .filter(|n| (1..=1000).contains(n)),
                _ => None,
            };
            let options = Merge3Options::new()
                .with_style(self.options.style)
                .with_labels(&labels[1], &labels[0], &labels[2])
                .with_marker_size(size.unwrap_or(7) + 2 * self.depth + nested)
                .with_union(union);
            let merged = merge3_with(&old, &ours, &theirs, &options);
            id = self.odb.write(ObjectType::Blob, &merged.merged)?;
            clean = !merged.conflicted;
        }
        self.say(path, &[b"Auto-merging ", path]);
        done(id, clean)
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
