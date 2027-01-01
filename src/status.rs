//! Working-tree status — comparing `HEAD`, the index, and the working tree.
//!
//! [`status`] computes the three-way comparison `git status` reports:
//!
//! - **staged** — the index versus the `HEAD` tree (what a commit would record).
//! - **unstaged** — the working tree versus the index (changes not yet `add`ed).
//! - **untracked** — files in the working tree absent from the index.
//!
//! Paths are raw bytes relative to the working-tree root. Untracked paths are
//! filtered through the repository's ignore rules (`core.excludesFile`,
//! `.git/info/exclude`, and every `.gitignore` in the work tree, nested ones
//! included; see [`crate::ignore`] and [`load_ignore`]). Excluded directories
//! are not descended into. A file counts as modified when staging it would change
//! the index: what is compared is the pointer of a file under Git LFS, and the
//! content after converting line endings and the like (see [`crate::convert`]).
//!
//! Two functions report that comparison:
//!
//! - [`status`] returns the plain [`Status`] lists. A moved file is a deletion
//!   plus an addition there, like `git status --no-renames`: that is what code
//!   acting on the paths one by one needs, and what the function has always
//!   returned.
//! - [`status_with`] returns a [`StatusReport`], everything `git status` prints:
//!   renames paired up (see [`crate::rename`]), type changes, unmerged paths,
//!   and untracked directories collapsed to one entry. [`StatusOptions`]
//!   selects what is looked for.

mod cache;
mod monitor;
pub use monitor::Monitor;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use std::path::Path;

use crate::config::layered::{self, Places};
use crate::error::{Error, Result};
use crate::hash::hash_object;
use crate::object::tree::FileMode;
use crate::object::{Object, ObjectType};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::rename::{Candidate, RenameOptions, Side, Similarity};
use crate::repository::Repository;
use crate::repository::submodule::SubmoduleRules;
pub use crate::repository::submodule::{IgnoreSubmodules, SubmoduleChange};

/// How a path changed between two of the three states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// Present on the newer side, absent on the older.
    Added,
    /// Present on both with differing content.
    Modified,
    /// Absent on the newer side, present on the older.
    Deleted,
}

/// The result of [`status`]: staged, unstaged, and untracked path lists.
#[derive(Debug, Clone, Default)]
pub struct Status {
    /// Index versus `HEAD` (staged for the next commit).
    pub staged: Vec<(Vec<u8>, Change)>,
    /// Working tree versus index (not yet staged).
    pub unstaged: Vec<(Vec<u8>, Change)>,
    /// Working-tree paths not in the index.
    pub untracked: Vec<Vec<u8>>,
}

impl Status {
    /// Whether the working tree and index are clean relative to `HEAD`.
    pub fn is_clean(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty() && self.untracked.is_empty()
    }
}

/// Computes the working-tree status of `repo` (requires a non-bare repository).
///
/// Renames are not looked for, unmerged paths are not listed, and every
/// untracked file is named individually. See [`status_with`] for all that.
pub fn status(repo: &Repository) -> Result<Status> {
    // Submodules are left out below, so there is no need to look into them.
    let c = compare(repo, true, Some(IgnoreSubmodules::None), None, None, None)?;
    // The plain lists predate type changes and submodule checks; keep to what
    // they have always held. A staged deletion with an intent-to-add entry
    // put back in its place is not in them either.
    let plain = |raw: RawChange| {
        let change = match raw.kind {
            ChangeKind::Added => Change::Added,
            ChangeKind::Deleted => Change::Deleted,
            ChangeKind::Modified | ChangeKind::TypeChanged | ChangeKind::Renamed => {
                Change::Modified
            }
        };
        (raw.path, change)
    };
    let staged = c
        .staged
        .into_iter()
        .filter(|r| r.kind != ChangeKind::Deleted || !c.tracked.contains(&r.path))
        .map(plain)
        .collect();
    let unstaged = c
        .unstaged
        .into_iter()
        .filter(|r| !matches!(r.old, Some((FileMode::Gitlink, _))))
        .map(plain)
        .collect();
    let untracked = c
        .found
        .files
        .into_iter()
        .filter(|p| !c.tracked.contains(p))
        .collect();
    Ok(Status {
        staged,
        unstaged,
        untracked,
    })
}

/// How a path changed, in a [`StatusReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChangeKind {
    /// Only on the newer side.
    Added,
    /// On both sides, with different content or executable bit.
    Modified,
    /// Only on the older side.
    Deleted,
    /// On both sides, but as a different type of entry (a file replaced by a
    /// symbolic link, for instance).
    TypeChanged,
    /// Present on the older side under [`FileChange::old_path`].
    Renamed,
}

/// One changed path of a [`StatusReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileChange {
    /// Mode and id before the change, at the source path for a rename.
    pub old: Option<(FileMode, ObjectId)>,
    /// Mode and id after the change. An all-zero id means that worktree
    /// content did not need to be hashed to determine the change.
    pub new: Option<(FileMode, ObjectId)>,
    /// The path; for a rename, the new one.
    pub path: Vec<u8>,
    /// How it changed.
    pub kind: ChangeKind,
    /// The path before a rename, `None` for any other change.
    pub old_path: Option<Vec<u8>>,
    /// How alike the content is across a rename, `None` for any other change.
    pub similarity: Option<Similarity>,
    /// For a submodule that is in place but not as recorded: in what way. Such
    /// a change is a [`ChangeKind::Modified`] one of the work tree.
    pub submodule: Option<SubmoduleChange>,
}

/// Which sides of a merge changed an unmerged path, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnmergedKind {
    /// Deleted by both sides (`DD`).
    BothDeleted,
    /// Added by our side only (`AU`).
    AddedByUs,
    /// Deleted by their side, changed by ours (`UD`).
    DeletedByThem,
    /// Added by their side only (`UA`).
    AddedByThem,
    /// Deleted by our side, changed by theirs (`DU`).
    DeletedByUs,
    /// Added by both sides with different content (`AA`).
    BothAdded,
    /// Changed by both sides (`UU`).
    BothModified,
}

/// A path with an unresolved merge conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnmergedPath {
    /// Index stages one through three (base, ours, theirs).
    pub stages: [Option<(u32, ObjectId)>; 3],
    /// The path.
    pub path: Vec<u8>,
    /// What the two sides did to it.
    pub kind: UnmergedKind,
}

/// How [`status_with`] lists untracked files (git's `--untracked-files`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UntrackedFiles {
    /// Do not look for them. The work tree is not walked, only the tracked
    /// files are examined.
    No,
    /// A directory without tracked files is one entry, ending in `/`.
    #[default]
    Normal,
    /// Every file is listed.
    All,
}

/// What [`status_with`] looks for. `Default` is what plain `git status` does.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StatusOptions {
    /// Trust exact, non-racy index stat data for regular files. The status
    /// CLI enables this for reporting only. Off by default so callers that
    /// plan to change files continue comparing their full contents.
    pub trust_stat: bool,
    /// Cache directory listings under the worktree's git directory for
    /// reporting. Other operations always walk the tree afresh.
    pub untracked_cache: bool,
    /// How to detect renames; `None` turns detection off, so a moved file is a
    /// deletion plus an addition.
    pub renames: Option<RenameOptions>,
    /// How to list untracked files.
    pub untracked: UntrackedFiles,
    /// What to overlook in submodules, whatever is configured. With `None`,
    /// `submodule.<name>.ignore` decides, in the configuration or else in
    /// `.gitmodules`, and for submodules without it
    /// [`submodule_default`](Self::submodule_default).
    ///
    /// Staged changes are only ever overlooked if this is
    /// [`IgnoreSubmodules::All`].
    pub ignore_submodules: Option<IgnoreSubmodules>,
    /// What to overlook in submodules without a setting of their own: git's
    /// `diff.ignoreSubmodules` (see [`IgnoreSubmodules::configured`]).
    pub submodule_default: IgnoreSubmodules,
}

impl Default for StatusOptions {
    fn default() -> Self {
        StatusOptions {
            trust_stat: false,
            untracked_cache: false,
            renames: Some(RenameOptions::default()),
            untracked: UntrackedFiles::default(),
            ignore_submodules: None,
            submodule_default: IgnoreSubmodules::None,
        }
    }
}

impl StatusOptions {
    /// The settings of a plain `git status`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`renames`](Self::renames).
    pub fn with_renames(mut self, renames: Option<RenameOptions>) -> Self {
        self.renames = renames;
        self
    }

    /// Sets [`untracked`](Self::untracked).
    pub fn with_untracked(mut self, untracked: UntrackedFiles) -> Self {
        self.untracked = untracked;
        self
    }

    /// Sets [`ignore_submodules`](Self::ignore_submodules).
    pub fn with_ignore_submodules(mut self, ignore: Option<IgnoreSubmodules>) -> Self {
        self.ignore_submodules = ignore;
        self
    }
}

/// The result of [`status_with`]. Every list is sorted by path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct StatusReport {
    /// Index versus `HEAD`: what the next commit would record.
    pub staged: Vec<FileChange>,
    /// Working tree versus index. An intent-to-add file is `Added` here, and
    /// can be the new path of a rename.
    pub unstaged: Vec<FileChange>,
    /// Paths with merge conflicts. They are in neither list above.
    pub unmerged: Vec<UnmergedPath>,
    /// Paths not in the index and not ignored. One ending in `/` is a
    /// directory: collapsed under [`UntrackedFiles::Normal`], or (in every
    /// mode) a repository of its own, whose files are its own business.
    pub untracked: Vec<Vec<u8>>,
}

impl StatusReport {
    /// Whether there is nothing to report: no change, conflict or untracked
    /// file.
    pub fn is_clean(&self) -> bool {
        self.staged.is_empty()
            && self.unstaged.is_empty()
            && self.unmerged.is_empty()
            && self.untracked.is_empty()
    }
}

/// Computes everything `git status` reports about `repo` (requires a non-bare
/// repository).
///
/// This reads no `status.*` or `diff.*` configuration: `options` alone decides.
/// The exception are submodules, which are examined under their own.
pub fn status_with(repo: &Repository, options: &StatusOptions) -> Result<StatusReport> {
    status_with_monitor(repo, options, None)
}

/// Compute a status report with an optional v2 file monitor. Only reporting
/// with `trust_stat` enabled can skip clean paths. A failed query or invalid
/// response falls back to the ordinary comparison.
pub fn status_with_monitor(
    repo: &Repository,
    options: &StatusOptions,
    monitor: Option<&Monitor<'_>>,
) -> Result<StatusReport> {
    let mut c = compare(
        repo,
        options.untracked != UntrackedFiles::No,
        options.ignore_submodules,
        Some(options.submodule_default),
        Some(options),
        monitor,
    )?;
    if options.ignore_submodules == Some(IgnoreSubmodules::All) {
        // Not even what is staged. A file in the place of a submodule is not
        // one, though, nor is the reverse.
        c.staged.retain(|r| {
            let link = |side: Option<(FileMode, ObjectId)>| {
                side.is_none_or(|(mode, _)| mode == FileMode::Gitlink)
            };
            !(link(r.old) && link(r.new))
        });
    }
    let wd = &c.work;
    let staged = with_renames(c.staged, options.renames.as_ref(), |_, f| {
        repo.history().read_typed(&f.id, ObjectType::Blob)
    })?;
    let unstaged = with_renames(c.unstaged, options.renames.as_ref(), |side, f| match side {
        Side::Deleted => repo.history().read_typed(&f.id, ObjectType::Blob),
        // Gone since it was compared: nothing to be similar to.
        Side::Added => match wd.read(f.path)? {
            Some(entry) => c.cleaner.cleaned(f.path, entry, None),
            None => Ok(Vec::new()),
        },
    })?;
    Ok(StatusReport {
        staged,
        unstaged,
        unmerged: c.unmerged,
        untracked: list_untracked(&c.found, &c.tracked, options.untracked),
    })
}

/// A changed path as [`compare`] finds it, before renames are considered
/// (`kind` is never `Renamed`).
struct RawChange {
    path: Vec<u8>,
    kind: ChangeKind,
    /// Mode and content id on the older side, unless added.
    old: Option<(FileMode, ObjectId)>,
    /// Mode and content id on the newer side of an addition. Other changes
    /// may leave it out: only additions are candidates for a rename.
    new: Option<(FileMode, ObjectId)>,
    /// See [`FileChange::submodule`].
    submodule: Option<SubmoduleChange>,
}

/// Turns raw changes into reported ones, replacing each deletion and addition
/// that [`crate::rename::detect`] pairs up by a rename at the new path.
fn with_renames<F>(
    raw: Vec<RawChange>,
    options: Option<&RenameOptions>,
    read: F,
) -> Result<Vec<FileChange>>
where
    F: FnMut(Side, &Candidate<'_>) -> Result<Vec<u8>>,
{
    // New path -> (old path, similarity), and the old paths taken.
    let mut renamed: BTreeMap<Vec<u8>, (Vec<u8>, Similarity)> = BTreeMap::new();
    let mut taken: BTreeSet<Vec<u8>> = BTreeSet::new();
    if let Some(options) = options {
        fn candidates(
            raw: &[RawChange],
            kind: ChangeKind,
            side: impl Fn(&RawChange) -> Option<(FileMode, ObjectId)>,
        ) -> Vec<Candidate<'_>> {
            raw.iter()
                .filter(|r| r.kind == kind)
                .filter_map(|r| side(r).map(|(mode, id)| Candidate::new(&r.path, mode, id)))
                .collect()
        }
        let deleted = candidates(&raw, ChangeKind::Deleted, |r| r.old);
        let added = candidates(&raw, ChangeKind::Added, |r| r.new);
        for pair in crate::rename::detect(&deleted, &added, options, read)?.pairs {
            let old = deleted[pair.deleted].path.to_vec();
            taken.insert(old.clone());
            renamed.insert(added[pair.added].path.to_vec(), (old, pair.similarity));
        }
    }
    let sources: BTreeMap<_, _> = raw
        .iter()
        .filter(|r| taken.contains(&r.path))
        .map(|r| (r.path.clone(), r.old))
        .collect();
    let mut out = Vec::with_capacity(raw.len());
    for r in raw {
        if r.kind == ChangeKind::Deleted && taken.contains(&r.path) {
            continue;
        }
        let (kind, old_path, similarity) = match r.kind {
            ChangeKind::Added => match renamed.remove(&r.path) {
                Some((old, similarity)) => (ChangeKind::Renamed, Some(old), Some(similarity)),
                None => (r.kind, None, None),
            },
            kind => (kind, None, None),
        };
        out.push(FileChange {
            old: old_path
                .as_ref()
                .and_then(|p| sources.get(p).copied().flatten())
                .or(r.old),
            new: r.new,
            path: r.path,
            kind,
            old_path,
            similarity,
            submodule: r.submodule,
        });
    }
    Ok(out)
}

/// The untracked entries among what the walk `found`, in path order.
fn list_untracked(
    found: &Found,
    tracked: &BTreeSet<Vec<u8>>,
    mode: UntrackedFiles,
) -> Vec<Vec<u8>> {
    if found.files.is_empty() && found.repositories.is_empty() {
        return Vec::new();
    }
    /// The directories leading to `path`, outermost first, without the `/`.
    fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
        path.iter()
            .enumerate()
            .filter(|(_, b)| **b == b'/')
            .map(|(i, _)| &path[..i])
    }
    let tracked_dirs: BTreeSet<&[u8]> = tracked.iter().flat_map(|p| parents(p)).collect();
    let as_dir = |dir: &[u8]| [dir, b"/"].concat();

    let mut out = BTreeSet::new();
    let untracked_repositories = found
        .repositories
        .iter()
        .filter(|d| !tracked_dirs.contains(&d[..]));
    for path in found.files.iter().chain(untracked_repositories) {
        if tracked.contains(path) {
            continue;
        }
        // A path inside another repository stands for that repository, unless
        // this one tracks files in there. A submodule is tracked itself.
        let repository = parents(path)
            .chain(core::iter::once(&path[..]))
            .find(|d| found.repositories.contains(*d) && !tracked_dirs.contains(d));
        if repository.is_some_and(|d| tracked.contains(d)) {
            continue;
        }
        if mode == UntrackedFiles::Normal {
            // Collapse to the outermost directory holding no tracked file.
            // One that took the place of a tracked file goes unmentioned: that
            // file is already reported as deleted.
            let outer = repository
                .into_iter()
                .chain(parents(path))
                .filter(|d| !tracked_dirs.contains(d))
                .min_by_key(|d| d.len());
            if let Some(dir) = outer {
                if !tracked.contains(dir) {
                    out.insert(as_dir(dir));
                }
                continue;
            }
        }
        out.insert(match repository {
            Some(dir) => as_dir(dir),
            None => path.clone(),
        });
    }
    out.into_iter().collect()
}

/// The raw three-way comparison both [`status`] and [`status_with`] report.
struct Comparison<'r> {
    /// The work tree, held open.
    work: crate::worktree_fs::WorkDir,
    /// Turns what is in the work tree into what staging it would record.
    cleaner: crate::checkout::WorkCompare<'r>,
    /// Index versus `HEAD`, sorted by path.
    staged: Vec<RawChange>,
    /// Work tree versus index, sorted by path.
    unstaged: Vec<RawChange>,
    /// Paths with conflict stages in the index, sorted.
    unmerged: Vec<UnmergedPath>,
    /// Every path in the index, whatever its stage.
    tracked: BTreeSet<Vec<u8>>,
    /// What the work-tree walk found (nothing if it was not asked for).
    found: Found,
}

/// Compares `HEAD`, the index and the work tree of `repo`; `walk` says whether
/// to look for files that are not in the index. What is overlooked in
/// submodules is as in [`StatusOptions`]; without a default for that, they are
/// not looked into at all.
fn compare<'r>(
    repo: &'r Repository,
    walk: bool,
    ignore_submodules: Option<IgnoreSubmodules>,
    submodule_default: Option<IgnoreSubmodules>,
    options: Option<&StatusOptions>,
    monitor: Option<&Monitor<'_>>,
) -> Result<Comparison<'r>> {
    let work = repo
        .work_tree()
        .ok_or_else(|| Error::Io("status: bare repository has no work tree".into()))?
        .to_path_buf();

    // Skip a sparse directory altogether when its tree ID matches HEAD
    // and no checkout has appeared there. A differing tree or a visible
    // directory must still be compared file by file.
    let wd = crate::worktree_fs::WorkDir::open(&work)?;
    let (mut index, written) = repo.disk_index()?;
    let trust_stat = options.is_some_and(|o| o.trust_stat);
    let mut cache =
        if walk && trust_stat && options.is_some_and(|o| o.untracked_cache) && !index.is_sparse() {
            cache::Cache::open(repo, index.source_checksum)
        } else {
            None
        };
    let mut monitor = monitor
        .filter(|_| trust_stat)
        .and_then(|m| monitor::State::start(repo, &index, m));
    let mut omitted = BTreeSet::new();
    let mut same_tree = false;
    // HEAD tree, flattened to path → (mode, id) (empty on an unborn branch).
    let head_map: BTreeMap<Vec<u8>, (FileMode, ObjectId)> = match repo.head_id() {
        Ok(commit_id) => {
            let commit = match repo.read_object(&commit_id)? {
                Object::Commit(c) => c,
                _ => return Err(Error::Parse("HEAD is not a commit".into())),
            };
            // An unchanged stage needs no HEAD map or per-path lookups.
            // Compute the ID from actual entries, even when a cached TREE
            // extension is present. A replacement can change a subtree
            // without changing the commit's root ID.
            if trust_stat
                && !repo.modified_history()
                && !index.is_sparse()
                && !index.entries.iter().any(is_intent_to_add)
                && crate::tree_builder::hash_tree_from_index(&index).ok() == Some(commit.tree)
            {
                same_tree = true;
                BTreeMap::new()
            } else if !index.is_sparse() {
                crate::walk::flatten_tree(repo.history(), &commit.tree)?
            } else {
                let sparse: BTreeMap<_, _> = index
                    .entries
                    .iter()
                    .filter(|e| e.is_sparse_directory())
                    .map(|e| (&e.path[..e.path.len() - 1], e.id))
                    .collect();
                let mut files = BTreeMap::new();
                crate::walk::visit_tree(repo.history(), &commit.tree, |path, item| {
                    if item.mode != FileMode::Tree {
                        files.insert(path.to_vec(), (item.mode, item.id));
                    } else if sparse.get(path) == Some(&item.id) && wd.kind(path)?.is_none() {
                        omitted.insert([path, b"/"].concat());
                        return Ok(false);
                    }
                    Ok(true)
                })?;
                files
            }
        }
        Err(_) => BTreeMap::new(),
    };

    // Index (stage 0), path → entry. Every stage counts as tracked.
    if !omitted.is_empty() {
        index
            .entries
            .retain(|e| !e.is_sparse_directory() || !omitted.contains(&e.path));
    }
    let index = repo.expand_index(index)?;
    let index_map: BTreeMap<&[u8], &crate::index::IndexEntry> = index
        .entries
        .iter()
        .filter(|e| e.stage == 0)
        .map(|e| (e.path.as_slice(), e))
        .collect();
    let tracked: BTreeSet<Vec<u8>> = index.entries.iter().map(|e| e.path.clone()).collect();

    // Unmerged paths: which of the stages 1 (base), 2 (ours) and 3 (theirs)
    // are present, as a bit set.
    let mut stages = BTreeMap::new();
    for e in index.entries.iter().filter(|e| e.stage != 0) {
        let (bits, entries) = stages.entry(&e.path).or_insert((0u8, [None; 3]));
        *bits |= 1 << (e.stage - 1);
        entries[usize::from(e.stage - 1)] = Some((e.mode, e.id));
    }
    let unmerged = stages
        .into_iter()
        .map(|(path, (bits, stages))| UnmergedPath {
            path: path.to_vec(),
            stages,
            kind: match bits {
                0b001 => UnmergedKind::BothDeleted,
                0b010 => UnmergedKind::AddedByUs,
                0b011 => UnmergedKind::DeletedByThem,
                0b100 => UnmergedKind::AddedByThem,
                0b101 => UnmergedKind::DeletedByUs,
                0b110 => UnmergedKind::BothAdded,
                _ => UnmergedKind::BothModified,
            },
        })
        .collect();

    // Staged: index vs HEAD — the content *or* the mode (e.g. a staged
    // `chmod +x`) differing counts. An intent-to-add entry (`git add -N`) is
    // a placeholder, not staged content: git reports it as added in the work
    // tree instead, and a `HEAD` file of that name as deleted from the index.
    let mut staged = Vec::new();
    if !same_tree {
        for (&path, &e) in &index_map {
            if is_intent_to_add(e) {
                continue;
            }
            let new = (FileMode::from_mode_bits(e.mode)?, e.id);
            let old = head_map.get(path).copied();
            if old == Some(new) {
                continue;
            }
            staged.push(RawChange {
                path: path.to_vec(),
                kind: match old {
                    None => ChangeKind::Added,
                    Some((mode, _)) if !same_type(mode, new.0) => ChangeKind::TypeChanged,
                    Some(_) => ChangeKind::Modified,
                },
                old,
                new: Some(new),
                submodule: None,
            });
        }
        for (path, old) in &head_map {
            if !tracked.contains(path)
                || index_map
                    .get(path.as_slice())
                    .is_some_and(|e| is_intent_to_add(e))
            {
                staged.push(RawChange {
                    path: path.to_vec(),
                    kind: ChangeKind::Deleted,
                    old: Some(*old),
                    new: None,
                    submodule: None,
                });
            }
        }
    }

    // Working-tree files, relative paths.
    // The walk reads each directory's `.gitignore` as it enters it, and skips
    // ignored files and directories, so `found` holds only the non-ignored
    // files.
    //
    // One race-free handle on the work tree serves both the walk and the
    // per-entry comparison below: every path is looked up beneath it with
    // symbolic links refused, so neither can be led outside the work tree.
    let mut found = Found::default();
    if walk {
        let mut ignore = base_ignore(repo, &work, ExcludesFile::Default)?;
        walk_dir(
            wd.root(),
            Vec::new(),
            &mut ignore,
            &mut Some(&mut found),
            Some(&tracked),
            &mut cache,
        )?;
        if let Some(cache) = cache {
            cache.save();
        }
    }
    // Unstaged: index vs working tree. (Tracked paths are compared straight
    // from the index, so an ignore rule never hides a change to them.)
    let compare = crate::checkout::WorkCompare::new(repo)?;
    let mut unstaged = Vec::new();
    // Read when the first submodule comes along.
    let mut rules: Option<SubmoduleRules> = None;
    for (position, (&path, &e)) in index_map.iter().enumerate() {
        // Defense in depth (D4): `Index::parse` rejects unsafe paths, but
        // re-validate so a stray unvalidated path is skipped rather than
        // looked up (the lookup itself refuses `..` and links regardless).
        if !crate::index::is_safe_index_path(path) {
            continue;
        }
        // Sparse paths are deliberately absent. If a user brings a file
        // back, report its contents instead of hiding their local edits.
        if e.assume_valid
            || e.extended_flags & crate::index::EXT_SKIP_WORKTREE != 0
                && (!compare.sparse_checkout_enabled() || wd.kind(path)?.is_none())
        {
            continue;
        }
        let index_mode = FileMode::from_mode_bits(e.mode)?;
        let old = (index_mode, e.id);
        let mut change = |kind, old, new| {
            unstaged.push(RawChange {
                path: path.to_vec(),
                kind,
                old,
                new,
                submodule: None,
            });
        };
        // A gitlink (submodule) is a directory with its own repository.
        if index_mode == FileMode::Gitlink {
            use toctou::oscall::fs::FileType;
            if rules.is_none() {
                let mut default = submodule_default.unwrap_or_default();
                if !walk {
                    // Nor are untracked files of interest in there, unless
                    // something says so about submodules in particular.
                    default = default.max(IgnoreSubmodules::Untracked);
                }
                rules = Some(SubmoduleRules::new(repo, &wd, ignore_submodules, default)?);
            }
            let ignore = rules
                .as_ref()
                .map_or(IgnoreSubmodules::None, |r| r.at(path));
            if ignore == IgnoreSubmodules::All {
                continue;
            }
            match wd.kind(path).ok().flatten() {
                Some(FileType::Directory) if submodule_default.is_none() => {}
                Some(FileType::Directory) => {
                    let submodule = repo.submodule_change(path, &e.id, ignore)?;
                    if submodule.is_some() {
                        unstaged.push(RawChange {
                            path: path.to_vec(),
                            kind: ChangeKind::Modified,
                            old: Some(old),
                            new: Some((FileMode::Gitlink, ObjectId::zero(repo.algo()))),
                            submodule,
                        });
                    }
                }
                Some(FileType::File | FileType::Symlink) => {
                    let new =
                        worktree_blob(&wd, path).map(|e| (e.mode, ObjectId::zero(repo.algo())));
                    change(ChangeKind::TypeChanged, Some(old), new);
                }
                _ => change(ChangeKind::Deleted, Some(old), None),
            }
            continue;
        }
        if matches!(index_mode, FileMode::Regular | FileMode::Executable)
            && e.extended_flags == 0
            && monitor.as_ref().is_some_and(|m| m.unchanged(position))
        {
            continue;
        }
        use crate::worktree_fs::WorkRead;
        let entry = match compare.read_compared(&wd, e, index.read_from, false, |meta| {
            trust_stat && trusted_stat(e, written, meta)
        }) {
            Ok(WorkRead::Unchanged) => {
                if let Some(state) = &mut monitor {
                    state.clean(position);
                }
                continue;
            }
            Ok(WorkRead::Compared { matches: true, .. }) => continue,
            Ok(WorkRead::Compared { metadata, .. }) => {
                let mode = crate::worktree::file_mode_of(&metadata);
                change(
                    ChangeKind::Modified,
                    Some(old),
                    Some((mode, ObjectId::zero(repo.algo()))),
                );
                continue;
            }
            Ok(WorkRead::Entry(entry)) => entry,
            _ => {
                change(ChangeKind::Deleted, Some(old), None);
                continue;
            }
        };
        if is_intent_to_add(e) {
            // By the content staging it would store, or a moved Git LFS file
            // would never pair up with the pointer it was committed as.
            let mode = entry.mode;
            let id = hash_object(
                repo.algo(),
                ObjectType::Blob,
                &compare.cleaned(path, entry, None)?,
            );
            change(ChangeKind::Added, None, Some((mode, id)));
        } else if !compare.entry_matches(index.read_from, e, &entry)? {
            // Without symbolic links, a link is checked out as a plain file:
            // that is not a change of type.
            let mode = if index_mode == FileMode::Symlink && !compare.symlinks() {
                FileMode::Symlink
            } else {
                entry.mode
            };
            let kind = if same_type(index_mode, mode) {
                ChangeKind::Modified
            } else {
                ChangeKind::TypeChanged
            };
            change(kind, Some(old), Some((mode, ObjectId::zero(repo.algo()))));
        }
    }

    if let Some(monitor) = monitor {
        monitor.save(&index);
    }
    staged.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Comparison {
        work: wd,
        cleaner: compare,
        staged,
        unstaged,
        unmerged,
        tracked,
        found,
    })
}

/// Require both timestamps, including their sub-second parts. A matching
/// mtime by itself cannot detect same-size edits with a restored mtime.
/// On backends without inode change time always compare contents.
#[cfg(unix)]
pub(crate) fn trusted_stat(
    e: &crate::index::IndexEntry,
    written: Option<std::time::Duration>,
    meta: &std::fs::Metadata,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(written) = written else {
        return false;
    };
    if e.extended_flags != 0
        || e.mtime.0 == 0
        || e.ctime.0 == 0
        || e.size == 0
        || meta.len() != u64::from(e.size)
    {
        return false;
    }
    let timestamp = (written.as_secs(), written.subsec_nanos());
    let earlier = |time: (u32, u32)| {
        (u64::from(time.0), time.1) < timestamp && (u64::from(time.0) < timestamp.0 || time.1 != 0)
    };
    earlier(e.mtime)
        && earlier(e.ctime)
        && (i64::from(e.mtime.0), i64::from(e.mtime.1)) == (meta.mtime(), meta.mtime_nsec())
        && (i64::from(e.ctime.0), i64::from(e.ctime.1)) == (meta.ctime(), meta.ctime_nsec())
        && (e.ino, e.uid, e.gid) == (meta.ino() as u32, meta.uid(), meta.gid())
        && e.mode
            == if meta.mode() & 0o111 != 0 {
                0o100755
            } else {
                0o100644
            }
}

#[cfg(not(unix))]
pub(crate) fn trusted_stat(
    _: &crate::index::IndexEntry,
    _: Option<std::time::Duration>,
    _: &std::fs::Metadata,
) -> bool {
    false
}

/// Whether two modes are the same type of entry; the executable bit is not a
/// type.
fn same_type(a: FileMode, b: FileMode) -> bool {
    use FileMode::*;
    a == b || matches!((a, b), (Regular, Executable) | (Executable, Regular))
}

/// Whether an index entry is an intent-to-add placeholder (`git add -N`).
fn is_intent_to_add(e: &crate::index::IndexEntry) -> bool {
    e.extended_flags & crate::index::EXT_INTENT_TO_ADD != 0
}

/// Reads a working-tree path the way git would stage it, through the
/// race-free [`WorkDir`](crate::worktree_fs::WorkDir): a symlink yields its
/// *target* (not the file it points at) with [`FileMode::Symlink`]; a regular
/// file yields its content with its executable bit.
///
/// `None` if the path is missing, is not a file/symlink (e.g. replaced by a
/// directory), or lies behind a symbolic link — a tracked `sub/f` whose `sub`
/// became a link to elsewhere is *gone* from the work tree, exactly as git
/// (which never follows a link in a tracked path's leading directories)
/// reports it; the file at the far end is never read. Any other failure to
/// read it (permissions, ...) also counts as missing, as it always has here,
/// so one unreadable file does not abort the whole status.
fn worktree_blob(
    wd: &crate::worktree_fs::WorkDir,
    rel: &[u8],
) -> Option<crate::worktree_fs::WorkEntry> {
    wd.read(rel).ok().flatten()
}

/// Where to take the `core.excludesFile` (global, per-user ignore file) from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcludesFile<'a> {
    /// Resolve it as git does: `core.excludesFile` from the configuration (see
    /// [`Repository::effective_config`]), else the default
    /// `$XDG_CONFIG_HOME/git/ignore` (`~/.config/git/ignore`). A leading `~/`
    /// is expanded.
    Default,
    /// Read this file instead (missing is fine).
    Path(&'a Path),
    /// Read no per-user excludes file (repository rules only) — useful for
    /// reproducible results independent of the user's environment.
    None,
}

/// Loads the repository's complete ignore rules, lowest precedence first:
/// `core.excludesFile` (see [`ExcludesFile::Default`]), `.git/info/exclude`,
/// the root `.gitignore`, then every nested `.gitignore` in the work tree. Like
/// git, the `.gitignore` of an ignored directory is never read. Missing files
/// are skipped. A bare repository yields only the first two sources. Matching
/// disregards case if `core.ignoreCase` is set.
///
/// The result answers [`Ignore::is_ignored`](crate::ignore::Ignore::is_ignored)
/// / [`is_ignored_dir`](crate::ignore::Ignore::is_ignored_dir) for any path.
pub fn load_ignore(repo: &Repository) -> Result<crate::ignore::Ignore> {
    load_ignore_with(repo, ExcludesFile::Default)
}

/// [`load_ignore`], choosing where the per-user excludes file comes from.
pub fn load_ignore_with(
    repo: &Repository,
    excludes: ExcludesFile<'_>,
) -> Result<crate::ignore::Ignore> {
    let Some(work) = repo.work_tree().map(Path::to_path_buf) else {
        return base_ignore(repo, repo.common_dir(), excludes);
    };
    let mut ignore = base_ignore(repo, &work, excludes)?;
    let wd = crate::worktree_fs::WorkDir::open(&work)?;
    walk_dir(
        wd.root(),
        Vec::new(),
        &mut ignore,
        &mut None,
        None,
        &mut None,
    )?;
    Ok(ignore)
}

/// The non-tree ignore sources: the per-user excludes file, then
/// `.git/info/exclude`. `work` anchors a relative `core.excludesFile`.
fn base_ignore(
    repo: &Repository,
    work: &Path,
    excludes: ExcludesFile<'_>,
) -> Result<crate::ignore::Ignore> {
    let places = Places::current();
    let config = places.config(repo)?;
    let mut ignore = crate::ignore::Ignore::new();
    ignore.set_case(layered::case(repo, &config));
    let path = match excludes {
        ExcludesFile::Default => places.user_file(&config, work, "excludesfile", "ignore"),
        ExcludesFile::Path(p) => Some(p.to_path_buf()),
        ExcludesFile::None => None,
    };
    if let Some(path) = path
        && let Ok(bytes) = std::fs::read(path)
    {
        ignore.add_bytes(&bytes);
    }
    if let Ok(bytes) = std::fs::read(repo.git_path("info/exclude")) {
        ignore.add_bytes(&bytes);
    }
    Ok(ignore)
}

/// What [`walk_dir`] found, as repository-relative paths.
#[derive(Default)]
struct Found {
    /// Every untracked file and symbolic link that is not ignored.
    files: BTreeSet<Vec<u8>>,
    /// The directories below the root holding a repository of their own (a
    /// checked-out submodule, or just a clone inside the work tree). Their
    /// files are in `files` all the same; it is for the caller to treat such a
    /// directory as one opaque entry, as git does.
    repositories: BTreeSet<Vec<u8>>,
}

/// Whether the directory held open by `dir` is the work tree of a repository:
/// `.git` is a `gitdir:` file, or a directory with the parts git insists on (a
/// valid `HEAD`, `objects` and `refs`). A stray `.git` is not enough.
fn is_repository(dir: &toctou::Dir) -> bool {
    use toctou::oscall::fs::FileType;

    let kind = |path: &str| dir.symlink_metadata(path).ok().map(|m| m.file_type());
    let read = |path: &str| {
        let handle = dir.open_file(path).ok()?;
        read_handle(&handle).ok()
    };
    match kind(".git") {
        Some(FileType::File) => read(".git").is_some_and(|b| b.starts_with(b"gitdir:")),
        Some(FileType::Directory) => {
            kind(".git/objects") == Some(FileType::Directory)
                && kind(".git/refs") == Some(FileType::Directory)
                && read(".git/HEAD").is_some_and(|b| {
                    let b = b.trim_ascii();
                    let target = b.strip_prefix(b"ref:").map(|t| t.trim_ascii());
                    target.is_some_and(|t| t.starts_with(b"refs/"))
                        || (b.len() >= 40 && b.iter().all(u8::is_ascii_hexdigit))
                })
        }
        _ => false,
    }
}

/// Walks the working tree held open by `dir`, skipping `.git`.
///
/// On entering each directory it adds that directory's `.gitignore` to
/// `ignore` (so parents are always added before their children, as the
/// last-match-wins order requires), then skips ignored entries — an ignored
/// directory is not descended into. Non-ignored regular files and symbolic
/// links go to `out`, when given (as git, other file types are not listed), and
/// so do the directories that are repositories of their own.
///
/// The walk is race-free ([`toctou`]): each directory is held open and every
/// entry is looked up from that handle, beneath it, with symbolic links
/// refused. A directory swapped for a link while the walk runs therefore
/// fails to open (and is skipped) instead of leading the walk — or the
/// `.gitignore` read — outside the work tree. As in git (since 2.32), a
/// `.gitignore` that is itself a symbolic link is not followed.
fn walk_dir(
    dir: &toctou::Dir,
    rel_dir: Vec<u8>,
    ignore: &mut crate::ignore::Ignore,
    out: &mut Option<&mut Found>,
    tracked: Option<&BTreeSet<Vec<u8>>>,
    cache: &mut Option<cache::Cache>,
) -> Result<()> {
    use toctou::oscall::fs::FileType;

    if let Ok(handle) = dir.open_file(".gitignore") {
        ignore.add_bytes_in(&rel_dir, &read_handle(&handle)?);
    }
    for (name, file_type) in cache::entries(dir, &rel_dir, tracked, cache)? {
        let mut rel = rel_dir.clone();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(&name);
        match file_type {
            FileType::Directory => {
                if ignore.is_ignored_dir(&rel) {
                    continue;
                }
                // Refuses a link (and anything no longer a directory): the
                // entry changed since the listing, so it is skipped.
                if let Ok(sub) = dir.open_dir(&name[..]) {
                    if let Some(out) = out.as_deref_mut()
                        && is_repository(&sub)
                    {
                        out.repositories.insert(rel.clone());
                    }
                    walk_dir(&sub, rel, ignore, out, tracked, cache)?;
                }
            }
            FileType::File | FileType::Symlink => {
                if !ignore.is_ignored(&rel)
                    && let Some(out) = out.as_deref_mut()
                {
                    out.files.insert(rel);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Reads all of an open file.
fn read_handle(handle: &toctou::oscall::OwnedHandle) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = toctou::oscall::io::read(handle, &mut buf)
            .map_err(|e| crate::worktree_fs::fs_err(e.into()))?;
        if n == 0 {
            return Ok(data);
        }
        data.extend_from_slice(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::Signature;

    fn sig() -> Signature {
        Signature {
            name: b"T".to_vec(),
            email: b"t@e".to_vec(),
            time: 0,
            tz: b"+0000".to_vec(),
        }
    }

    #[test]
    fn reports_staged_unstaged_untracked() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-status-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();

        // Commit one file.
        std::fs::write(dir.join("committed.txt"), b"v1\n").unwrap();
        repo.add_path("committed.txt").unwrap();
        repo.commit(b"c\n", sig(), sig()).unwrap();
        assert!(status(&repo).unwrap().is_clean());

        // Modify the committed file in the working tree (unstaged).
        std::fs::write(dir.join("committed.txt"), b"v2\n").unwrap();
        // Stage a brand-new file (staged add).
        std::fs::write(dir.join("staged.txt"), b"new\n").unwrap();
        repo.add_path("staged.txt").unwrap();
        // Leave an untracked file.
        std::fs::write(dir.join("untracked.txt"), b"loose\n").unwrap();

        let st = status(&repo).unwrap();
        assert!(
            st.staged
                .iter()
                .any(|(p, c)| p == b"staged.txt" && *c == Change::Added)
        );
        assert!(
            st.unstaged
                .iter()
                .any(|(p, c)| p == b"committed.txt" && *c == Change::Modified)
        );
        assert!(st.untracked.iter().any(|p| p == b"untracked.txt"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gitignore_filters_untracked() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-status-ign-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();

        std::fs::write(dir.join(".gitignore"), b"*.log\nbuild/\n").unwrap();
        std::fs::write(dir.join("keep.txt"), b"k\n").unwrap();
        std::fs::write(dir.join("debug.log"), b"noise\n").unwrap();
        std::fs::create_dir_all(dir.join("build")).unwrap();
        std::fs::write(dir.join("build/out.bin"), b"art\n").unwrap();

        let st = status(&repo).unwrap();
        // The ignored files are absent; the real untracked ones remain.
        assert!(st.untracked.iter().any(|p| p == b"keep.txt"));
        assert!(st.untracked.iter().any(|p| p == b".gitignore"));
        assert!(!st.untracked.iter().any(|p| p == b"debug.log"));
        assert!(!st.untracked.iter().any(|p| p == b"build/out.bin"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_mode_change_and_intent_to_add() {
        let dir =
            std::env::temp_dir().join(alloc::format!("puregit-status-mode-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("tool.sh"), b"echo\n").unwrap();
        repo.add_path("tool.sh").unwrap();
        repo.commit(b"c\n", sig(), sig()).unwrap();

        // Stage only a mode change (content identical).
        let mut index = repo.index().unwrap();
        index.entries[0].mode = 0o100755;
        // And an intent-to-add placeholder for a new file.
        std::fs::write(dir.join("later.txt"), b"later\n").unwrap();
        let mut ita = index.entries[0].clone();
        ita.path = b"later.txt".to_vec();
        ita.mode = 0o100644;
        ita.id = hash_object(repo.algo(), ObjectType::Blob, b"");
        ita.extended_flags = crate::index::EXT_INTENT_TO_ADD;
        index.entries.push(ita);
        repo.write_index(&index).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("tool.sh");
            let mut perm = std::fs::metadata(&p).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&p, perm).unwrap();
        }

        let st = status(&repo).unwrap();
        assert_eq!(
            st.staged,
            alloc::vec![(b"tool.sh".to_vec(), Change::Modified)]
        );
        // git: " A later.txt" — added in the work tree, nothing staged.
        assert_eq!(
            st.unstaged,
            alloc::vec![(b"later.txt".to_vec(), Change::Added)]
        );
        assert!(st.untracked.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The index of an LFS file holds a pointer, the work tree its content:
    /// they are compared after the clean filter, and without storing anything.
    #[test]
    fn lfs_files_are_compared_cleaned() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-status-lfs-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join(".gitattributes"), b"*.bin filter=lfs\n").unwrap();
        std::fs::write(dir.join("big.bin"), b"content\n").unwrap();
        std::fs::write(dir.join("small.txt"), b"text\n").unwrap();
        for f in [".gitattributes", "big.bin", "small.txt"] {
            repo.add_path(f).unwrap();
        }
        repo.commit(b"c\n", sig(), sig()).unwrap();
        let pointer = crate::lfs::Pointer::for_content(b"content\n");
        let blob = hash_object(repo.algo(), ObjectType::Blob, &pointer.serialize());
        assert_eq!(repo.index().unwrap().get(b"big.bin").unwrap().id, blob);

        // Expanded and unmodified: clean.
        assert!(status(&repo).unwrap().is_clean());
        // Edited: modified, and the new content is not stored.
        std::fs::write(dir.join("big.bin"), b"edited\n").unwrap();
        assert_eq!(
            status(&repo).unwrap().unstaged,
            alloc::vec![(b"big.bin".to_vec(), Change::Modified)]
        );
        let edited = crate::lfs::Pointer::for_content(b"edited\n");
        assert!(!repo.lfs_store().contains(&edited.oid));
        // The unexpanded pointer (object not fetched): clean as well.
        std::fs::write(dir.join("big.bin"), pointer.serialize()).unwrap();
        assert!(status(&repo).unwrap().is_clean());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `status_with` pairs renames up; `status` keeps listing both halves.
    #[test]
    fn renames_are_reported_by_status_with_only() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-status-ren-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("old.txt"), b"1\n2\n3\n4\n").unwrap();
        repo.add_path("old.txt").unwrap();
        repo.commit(b"c\n", sig(), sig()).unwrap();
        repo.mv("old.txt", "new.txt").unwrap();
        std::fs::write(dir.join("new.txt"), b"1\n2\n3\n5\n").unwrap();
        repo.add_path("new.txt").unwrap();
        std::fs::create_dir_all(dir.join("d/e")).unwrap();
        std::fs::write(dir.join("d/e/f"), b"loose\n").unwrap();

        let plain = status(&repo).unwrap();
        assert_eq!(
            plain.staged,
            alloc::vec![
                (b"new.txt".to_vec(), Change::Added),
                (b"old.txt".to_vec(), Change::Deleted)
            ]
        );
        assert_eq!(plain.untracked, alloc::vec![b"d/e/f".to_vec()]);

        let options = StatusOptions::new();
        let report = status_with(&repo, &options).unwrap();
        assert_eq!(report.staged.len(), 1);
        let change = &report.staged[0];
        assert_eq!(change.kind, ChangeKind::Renamed);
        assert_eq!(change.path, b"new.txt");
        assert_eq!(change.old_path.as_deref(), Some(&b"old.txt"[..]));
        assert_eq!(change.similarity.map(Similarity::percent), Some(75));
        assert_eq!(report.untracked, alloc::vec![b"d/".to_vec()]);

        let options = options
            .with_renames(None)
            .with_untracked(UntrackedFiles::All);
        let report = status_with(&repo, &options).unwrap();
        assert_eq!(report.staged.len(), 2);
        assert_eq!(report.untracked, alloc::vec![b"d/e/f".to_vec()]);
        let options = options.with_untracked(UntrackedFiles::No);
        assert!(status_with(&repo, &options).unwrap().untracked.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_staged_and_compared_as_links() {
        let dir =
            std::env::temp_dir().join(alloc::format!("puregit-status-link-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("target.txt"), b"content\n").unwrap();
        std::os::unix::fs::symlink("target.txt", dir.join("link")).unwrap();
        repo.add_path("target.txt").unwrap();
        let id = repo.add_path("link").unwrap();
        // The blob is the link text, the mode 120000.
        assert_eq!(
            id,
            hash_object(repo.algo(), ObjectType::Blob, b"target.txt")
        );
        assert_eq!(repo.index().unwrap().get(b"link").unwrap().mode, 0o120000);
        repo.commit(b"c\n", sig(), sig()).unwrap();
        assert!(status(&repo).unwrap().is_clean());

        // Editing the target does not modify the link; retargeting does.
        std::fs::write(dir.join("target.txt"), b"changed\n").unwrap();
        let st = status(&repo).unwrap();
        assert_eq!(
            st.unstaged,
            alloc::vec![(b"target.txt".to_vec(), Change::Modified)]
        );
        std::fs::remove_file(dir.join("link")).unwrap();
        std::os::unix::fs::symlink("elsewhere", dir.join("link")).unwrap();
        let st = status(&repo).unwrap();
        assert!(st.unstaged.contains(&(b"link".to_vec(), Change::Modified)));
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// A tracked `sub/f` whose directory `sub` is swapped for a symbolic link
    /// to an outside directory holding an identical `f`: git (2.55) reports
    /// ` D sub/f` and `?? sub` — the path is gone from the work tree, and the
    /// link is a new untracked entry. The outside file must never be read:
    /// were it followed, its matching content would hide the deletion.
    #[cfg(unix)]
    #[test]
    fn path_behind_symlinked_directory_is_deleted() {
        let dir =
            std::env::temp_dir().join(alloc::format!("puregit-status-sublink-{}", core::line!()));
        let outside = std::env::temp_dir().join(alloc::format!(
            "puregit-status-sublink-out-{}",
            core::line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("sub/f"), b"same\n").unwrap();
        repo.add_path("sub/f").unwrap();
        repo.commit(b"c\n", sig(), sig()).unwrap();
        assert!(status(&repo).unwrap().is_clean());

        std::fs::remove_dir_all(dir.join("sub")).unwrap();
        std::fs::write(outside.join("f"), b"same\n").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("sub")).unwrap();

        let st = status(&repo).unwrap();
        assert!(st.staged.is_empty());
        assert_eq!(
            st.unstaged,
            alloc::vec![(b"sub/f".to_vec(), Change::Deleted)]
        );
        assert_eq!(st.untracked, alloc::vec![b"sub".to_vec()]);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn nested_gitignore_and_excludes_file() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-status-ign-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub/gen")).unwrap();
        let repo = Repository::init(&dir).unwrap();

        // A nested `.gitignore` anchors to its own directory and overrides root.
        std::fs::write(dir.join(".gitignore"), b"*.log\n").unwrap();
        std::fs::write(dir.join("sub/.gitignore"), b"/local\ngen/\n!keep.log\n").unwrap();
        for f in [
            "local",
            "sub/local",
            "sub/gen/x",
            "sub/keep.log",
            "sub/a.log",
            "x.tmp",
        ] {
            std::fs::write(dir.join(f), b"x\n").unwrap();
        }
        // A per-user excludes file, named by `core.excludesFile`.
        let excl = dir.join("my-excludes");
        std::fs::write(&excl, b"*.tmp\nmy-excludes\n").unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set("core", None, "excludesFile", excl.to_str().unwrap());
        repo.write_config(&cfg).unwrap();

        let st = status(&repo).unwrap();
        let has = |p: &str| st.untracked.iter().any(|u| u == p.as_bytes());
        assert!(has("local"));
        assert!(has("sub/keep.log"));
        assert!(!has("sub/local"));
        assert!(!has("sub/gen/x"));
        assert!(!has("sub/a.log"));
        assert!(!has("x.tmp"));
        assert!(!has("my-excludes"));

        // The same rules through the public loader, directories included.
        let ig = repo.ignore().unwrap();
        assert!(ig.is_ignored_dir(b"sub/gen"));
        assert!(!ig.is_ignored_dir(b"sub"));
        assert!(ig.is_ignored(b"x.tmp"));
        // ...and without the per-user file.
        let ig = load_ignore_with(&repo, ExcludesFile::None).unwrap();
        assert!(!ig.is_ignored(b"x.tmp"));
        assert!(ig.is_ignored(b"sub/local"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
