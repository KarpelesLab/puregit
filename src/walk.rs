//! Object-graph traversal — reachability and revision walking.
//!
//! Almost every non-trivial git operation needs to answer "what objects does
//! this commit reach?": packing a fetch/push response, `git log`, garbage
//! collection, and connectivity checks all walk the object graph. This module
//! provides that over any [`ObjectDatabase`]:
//!
//! - [`reachable_objects`] — the full closure of object ids reachable from a
//!   set of roots (commits → parents and tree; trees → entries; tags → target).
//! - [`objects_to_send`] — the closure of `wants` with everything reachable
//!   from `haves` excluded: exactly the object set a fetch/push must transfer.
//! - [`check_connected`] — whether everything new tips lead to is there, which a
//!   push must show before a ref may point at them.
//! - [`RevWalk`] — an iterator over commits in `git log` (newest-first date) order.
//!
//! Gitlink (submodule) tree entries are *not* followed — they name commits in
//! another repository. Objects missing from the database are skipped rather
//! than erroring, so a traversal bounded by `haves` (whose own history may be
//! incomplete in a shallow clone) does not fail.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::object::tree::FileMode;
use crate::object::{Commit, ObjectType, Tag, Tree};
use crate::odb::ObjectDatabase;
use crate::oid::{HashAlgo, ObjectId};

/// Returns every object id reachable from `roots` (inclusive).
pub fn reachable_objects<D: ObjectDatabase>(
    odb: &D,
    roots: &[ObjectId],
) -> Result<BTreeSet<ObjectId>> {
    let exclude = BTreeSet::new();
    collect_closure(odb, roots, &exclude)
}

/// Returns every object id reachable from `roots` (inclusive) without entering
/// any id in `exclude` — the closure of `roots` minus an already-computed set,
/// e.g. the objects a fetch client is known to hold.
pub fn reachable_objects_excluding<D: ObjectDatabase>(
    odb: &D,
    roots: &[ObjectId],
    exclude: &BTreeSet<ObjectId>,
) -> Result<BTreeSet<ObjectId>> {
    collect_closure(odb, roots, exclude)
}

/// Collects the objects reachable from tree `tree_id` — the tree itself, its
/// subtrees, and their blobs — that are **not present** in `odb`, descending
/// only as far as the present objects allow: a missing subtree is recorded but
/// not walked into (its contents are unknown until it is fetched).
///
/// This is the promisor backfill scan: iterating *fetch the returned ids, then
/// re-scan* until it returns empty makes a partial (`--filter`) clone's full
/// tree closure local, so the working tree can be checked out. Gitlink
/// (submodule) commits are not included — they name objects in another
/// repository.
pub fn missing_tree_objects<D: ObjectDatabase>(
    odb: &D,
    tree_id: &ObjectId,
) -> Result<Vec<ObjectId>> {
    let mut missing = Vec::new();
    let mut seen = BTreeSet::new();
    collect_missing(odb, tree_id, &mut missing, &mut seen)?;
    Ok(missing)
}

fn collect_missing<D: ObjectDatabase>(
    odb: &D,
    tree_id: &ObjectId,
    missing: &mut Vec<ObjectId>,
    seen: &mut BTreeSet<ObjectId>,
) -> Result<()> {
    if !seen.insert(*tree_id) {
        return Ok(());
    }
    // A missing tree is recorded as a leaf: we cannot descend until it arrives.
    let (ty, payload) = match odb.read(tree_id) {
        Ok(v) => v,
        Err(Error::NotFound(_)) => {
            missing.push(*tree_id);
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if ty != ObjectType::Tree {
        return Ok(());
    }
    let tree = Tree::parse(odb.algo(), &payload)?;
    for entry in tree.entries {
        match entry.mode {
            FileMode::Tree => collect_missing(odb, &entry.id, missing, seen)?,
            FileMode::Gitlink => {} // a commit in another repository
            _ => {
                // A blob (regular file, executable, or symlink target).
                if seen.insert(entry.id) && !odb.contains(&entry.id) {
                    missing.push(entry.id);
                }
            }
        }
    }
    Ok(())
}

/// Returns the objects a transfer must send to give a peer `wants`, given that
/// it already has `haves`: the closure of `wants` minus everything reachable
/// from `haves`.
///
/// This is the object set for a fetch response or a push pack. It is the
/// standard (not maximally minimal) computation: any object reachable from a
/// `have` is assumed already present and is neither sent nor traversed into.
pub fn objects_to_send<D: ObjectDatabase>(
    odb: &D,
    wants: &[ObjectId],
    haves: &[ObjectId],
) -> Result<BTreeSet<ObjectId>> {
    let exclude = collect_closure(odb, haves, &BTreeSet::new())?;
    collect_closure(odb, wants, &exclude)
}

/// The result of a depth-limited traversal for a shallow fetch.
pub struct ShallowResult {
    /// Every object id to send: the included commits plus their tree/blob
    /// closures.
    pub objects: BTreeSet<ObjectId>,
    /// The shallow boundary — included commits whose parents were cut because
    /// they lie just beyond `depth`. These are the `shallow <oid>` lines.
    pub shallow: BTreeSet<ObjectId>,
}

/// Computes the objects for a shallow fetch: history truncated to `depth`
/// commits per want (depth 1 = the want commits only), plus the shallow
/// boundary.
///
/// Starting from the `wants`, commits are visited breadth-first by depth; a
/// commit at exactly `depth` that still has parents becomes a boundary
/// (`shallow`) commit and its parents are not traversed. Every included commit
/// contributes its full tree/blob closure. A commit already at the client's
/// existing shallow boundary (`already_shallow`) is treated as having no parents.
pub fn shallow_objects_to_send<D: ObjectDatabase>(
    odb: &D,
    wants: &[ObjectId],
    depth: u32,
    already_shallow: &BTreeSet<ObjectId>,
) -> Result<ShallowResult> {
    let depth = depth.max(1);
    let mut best_depth: alloc::collections::BTreeMap<ObjectId, u32> =
        alloc::collections::BTreeMap::new();
    let mut shallow = BTreeSet::new();
    let mut trees: Vec<ObjectId> = Vec::new();
    let mut commits: BTreeSet<ObjectId> = BTreeSet::new();

    let mut queue: VecDeque<(ObjectId, u32)> = wants.iter().map(|w| (*w, 1u32)).collect();
    while let Some((id, d)) = queue.pop_front() {
        // Skip if we've already reached this commit at an equal-or-shallower
        // depth (a commit reachable by several paths keeps its shallowest).
        if best_depth.get(&id).is_some_and(|&prev| prev <= d) {
            continue;
        }
        best_depth.insert(id, d);

        // A want may name a tag or tree directly; peel/collect accordingly.
        let (ty, payload) = match odb.read(&id) {
            Ok(v) => v,
            Err(Error::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        match ty {
            ObjectType::Commit => {
                commits.insert(id);
                let commit = Commit::parse(odb.algo(), &payload)?;
                trees.push(commit.tree);
                let at_boundary = d >= depth || already_shallow.contains(&id);
                if at_boundary {
                    if !commit.parents.is_empty() {
                        shallow.insert(id);
                    }
                } else {
                    for parent in commit.parents {
                        queue.push_back((parent, d + 1));
                    }
                }
            }
            ObjectType::Tag => {
                let tag = Tag::parse(odb.algo(), &payload)?;
                // Follow the tag to its target at the same depth.
                queue.push_back((tag.object, d));
                commits.insert(id); // the tag object itself must be sent
            }
            ObjectType::Tree => trees.push(id),
            ObjectType::Blob => {
                commits.insert(id);
            }
        }
    }

    // The tree/blob closure of every included commit, plus the commits/tags.
    let mut objects = collect_closure(odb, &trees, &BTreeSet::new())?;
    objects.extend(commits);
    Ok(ShallowResult { objects, shallow })
}

/// Walks the object graph from `roots`, never entering an id in `exclude`,
/// returning the set of visited ids (excluding the excluded ones).
fn collect_closure<D: ObjectDatabase>(
    odb: &D,
    roots: &[ObjectId],
    exclude: &BTreeSet<ObjectId>,
) -> Result<BTreeSet<ObjectId>> {
    reachable_until(odb, roots, exclude, &BTreeSet::new())
}

/// Collect a transfer closure without traversing a shallow commit's parents.
pub(crate) fn reachable_until<D: ObjectDatabase>(
    odb: &D,
    roots: &[ObjectId],
    exclude: &BTreeSet<ObjectId>,
    shallow: &BTreeSet<ObjectId>,
) -> Result<BTreeSet<ObjectId>> {
    // A regular file or symlink is a leaf. Its tree entry already
    // supplies the ID and type. The pack writer validates the contents
    // when actually sending that blob, avoiding a full extra inflate.
    let mut leaves = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut stack: Vec<ObjectId> = roots
        .iter()
        .copied()
        .filter(|id| !exclude.contains(id))
        .collect();

    while let Some(id) = stack.pop() {
        if exclude.contains(&id) || !seen.insert(id) {
            continue;
        }
        let (ty, payload) = match odb.read(&id) {
            Ok(v) => v,
            Err(Error::NotFound(_)) => continue, // boundary / submodule / shallow
            Err(e) => return Err(e),
        };
        match ty {
            ObjectType::Commit => {
                let commit = Commit::parse(odb.algo(), &payload)?;
                push_if_new(&mut stack, &seen, exclude, commit.tree);
                if !shallow.contains(&id) {
                    for parent in commit.parents {
                        push_if_new(&mut stack, &seen, exclude, parent);
                    }
                }
            }
            ObjectType::Tree => {
                let tree = Tree::parse(odb.algo(), &payload)?;
                for entry in tree.entries {
                    match entry.mode {
                        FileMode::Gitlink => (),
                        FileMode::Tree => push_if_new(&mut stack, &seen, exclude, entry.id),
                        _ if !exclude.contains(&entry.id) => {
                            leaves.insert(entry.id);
                        }
                        _ => (),
                    }
                }
            }
            ObjectType::Tag => {
                let tag = Tag::parse(odb.algo(), &payload)?;
                push_if_new(&mut stack, &seen, exclude, tag.object);
            }
            ObjectType::Blob => {}
        }
    }
    seen.extend(leaves);
    Ok(seen)
}

fn push_if_new(
    stack: &mut Vec<ObjectId>,
    seen: &BTreeSet<ObjectId>,
    exclude: &BTreeSet<ObjectId>,
    id: ObjectId,
) {
    if !seen.contains(&id) && !exclude.contains(&id) {
        stack.push(id);
    }
}

/// Checks that everything `tips` lead to is there, so that refs can be pointed
/// at them (git's *connectivity check*), and returns the ids of the objects
/// looked at: all that `existing` does not account for, and possibly more.
///
/// `existing` are the objects the refs name already. What can be reached from
/// those is taken to be complete, which is what keeps the check affordable: a
/// push of one commit to a large repository reads that commit, its new trees
/// and the trees of its parents. An object merely being *present* does not say
/// as much; it may be left over from a transfer that was cut short. `is_new`
/// tells which objects have just arrived, and so cannot be part of the history
/// of `existing` unless they were sent for nothing.
///
/// The parents of the commits in `shallow` are missing on purpose, and gitlinks
/// name commits of other repositories.
///
/// # Errors
///
/// [`Error::NotFound`] names the first object found missing, and
/// [`Error::UnexpectedType`] says that one is not what the object referring to
/// it takes it for. Otherwise an object could not be read or made sense of.
/// Peculiarities that git puts up with, such as odd file modes, do not count.
pub fn check_connected<D: ObjectDatabase>(
    odb: &D,
    tips: &[ObjectId],
    existing: &[ObjectId],
    shallow: &BTreeSet<ObjectId>,
    is_new: &dyn Fn(&ObjectId) -> bool,
) -> Result<BTreeSet<ObjectId>> {
    check_connected_filtered(
        odb,
        tips,
        existing,
        shallow,
        is_new,
        crate::object_filter::ObjectFilter::None,
    )
}

// Only an explicitly filtered import may omit content. Ref tips, tags
// and parent commits must still be present and have their expected types.
pub(crate) fn check_connected_filtered<D: ObjectDatabase>(
    odb: &D,
    tips: &[ObjectId],
    existing: &[ObjectId],
    shallow: &BTreeSet<ObjectId>,
    is_new: &dyn Fn(&ObjectId) -> bool,
    filter: crate::object_filter::ObjectFilter,
) -> Result<BTreeSet<ObjectId>> {
    let read = |id: &ObjectId, expected: Option<ObjectType>| {
        let (actual, payload) = odb.read(id)?;
        match expected {
            Some(expected) if expected != actual => Err(Error::UnexpectedType { expected, actual }),
            _ => Ok((actual, payload)),
        }
    };
    let ref_tips: BTreeSet<ObjectId> = existing.iter().copied().collect();
    // Every commit and tag the refs lead to. Only needed for commits that no
    // ref names directly, as when a branch is made from an older commit.
    let mut history: Option<BTreeSet<ObjectId>> = None;

    // Commits and tags first, down to where the known history begins.
    let mut seen = BTreeSet::new();
    let mut boundary = Vec::new();
    let mut content: Vec<Link> = Vec::new();
    let mut stack: Vec<(ObjectId, Option<ObjectType>)> = tips.iter().map(|t| (*t, None)).collect();
    while let Some((id, expected)) = stack.pop() {
        if seen.contains(&id) && expected.is_none() {
            continue;
        }
        let (ty, payload) = read(&id, expected)?;
        if !seen.insert(id) {
            continue;
        }
        let known = matches!(ty, ObjectType::Commit | ObjectType::Tag)
            && (ref_tips.contains(&id)
                || !is_new(&id)
                    && history
                        .get_or_insert_with(|| history_of(odb, existing))
                        .contains(&id));
        if known {
            boundary.push(id);
            continue;
        }
        match ty {
            ObjectType::Commit | ObjectType::Tag => {
                for (child, kind) in links(odb.algo(), ty, &payload)? {
                    match kind {
                        ObjectType::Commit if ty == ObjectType::Commit && shallow.contains(&id) => {
                        }
                        ObjectType::Commit | ObjectType::Tag => stack.push((child, Some(kind))),
                        _ => content.push((child, kind)),
                    }
                }
            }
            ObjectType::Tree => content.extend(links(odb.algo(), ty, &payload)?),
            ObjectType::Blob => {}
        }
    }
    if content.is_empty() {
        return Ok(seen);
    }

    // What the commits at the boundary contain is there; most of the new trees
    // consists of the same objects.
    let mut known: BTreeMap<ObjectId, ObjectType> = BTreeMap::new();
    let mut stack: Vec<Link> = Vec::new();
    for id in boundary {
        if let Ok((ty, payload)) = odb.read(&id) {
            stack.extend(links(odb.algo(), ty, &payload).unwrap_or_default());
        }
    }
    while let Some((id, ty)) = stack.pop() {
        if matches!(ty, ObjectType::Commit | ObjectType::Tag)
            || known.insert(id, ty).is_some()
            || ty == ObjectType::Blob
        {
            continue;
        }
        // Damage that was there before is not for this check to report.
        if let Ok(payload) = odb.read_typed(&id, ObjectType::Tree) {
            stack.extend(links(odb.algo(), ObjectType::Tree, &payload).unwrap_or_default());
        }
    }

    let mut checked: BTreeMap<ObjectId, ObjectType> = BTreeMap::new();
    while let Some((id, expected)) = content.pop() {
        match known.get(&id).or_else(|| checked.get(&id)) {
            Some(actual) if *actual == expected => continue,
            Some(actual) => {
                return Err(Error::UnexpectedType {
                    expected,
                    actual: *actual,
                });
            }
            None => {}
        }
        let (ty, payload) = match read(&id, Some(expected)) {
            Err(Error::NotFound(_)) if !filter.keeps(expected, usize::MAX) => {
                checked.insert(id, expected);
                continue;
            }
            result => result?,
        };
        checked.insert(id, ty);
        if ty == ObjectType::Tree {
            content.extend(links(odb.algo(), ty, &payload)?);
        }
    }
    seen.extend(checked.into_keys());
    Ok(seen)
}

/// All commits and tags that can be reached from `tips`, as far as they exist.
pub(crate) fn history_of<D: ObjectDatabase>(odb: &D, tips: &[ObjectId]) -> BTreeSet<ObjectId> {
    let mut seen = BTreeSet::new();
    let mut stack = tips.to_vec();
    while let Some(id) = stack.pop() {
        if seen.contains(&id) {
            continue;
        }
        let Ok((ty @ (ObjectType::Commit | ObjectType::Tag), payload)) = odb.read(&id) else {
            continue;
        };
        seen.insert(id);
        for (child, kind) in links(odb.algo(), ty, &payload).unwrap_or_default() {
            if matches!(kind, ObjectType::Commit | ObjectType::Tag) {
                stack.push(child);
            }
        }
    }
    seen
}

/// A reference from one object to another, with the type the latter must have.
type Link = (ObjectId, ObjectType);

/// The objects that an object of type `ty` refers to.
///
/// This looks at no more than it needs, where [`Commit::parse`] and
/// [`Tree::parse`] insist on a well-formed object: old histories contain file
/// modes and dates that nobody writes any more, and are complete all the same.
fn links(algo: HashAlgo, ty: ObjectType, payload: &[u8]) -> Result<Vec<Link>> {
    let id_of = |hex: &[u8]| {
        let hex = core::str::from_utf8(hex)
            .map_err(|_| Error::Parse("object id is not hexadecimal".into()))?;
        ObjectId::from_hex(algo, hex)
    };
    let mut out = Vec::new();
    match ty {
        ObjectType::Blob => {}
        ObjectType::Commit => {
            let mut lines = payload.split(|&b| b == b'\n');
            let tree = (lines.next().and_then(|l| l.strip_prefix(b"tree ")))
                .ok_or_else(|| Error::Parse("commit: missing tree".into()))?;
            out.push((id_of(tree)?, ObjectType::Tree));
            for parent in lines.map_while(|l| l.strip_prefix(b"parent ")) {
                out.push((id_of(parent)?, ObjectType::Commit));
            }
        }
        ObjectType::Tag => {
            let mut lines = payload.split(|&b| b == b'\n');
            let object = (lines.next().and_then(|l| l.strip_prefix(b"object ")))
                .ok_or_else(|| Error::Parse("tag: missing object".into()))?;
            let kind = (lines.next().and_then(|l| l.strip_prefix(b"type ")))
                .and_then(|l| core::str::from_utf8(l).ok())
                .ok_or_else(|| Error::Parse("tag: missing type".into()))?;
            out.push((id_of(object)?, ObjectType::from_str(kind)?));
        }
        ObjectType::Tree => {
            let mut rest = payload;
            while !rest.is_empty() {
                let malformed = || Error::Parse("tree: malformed entry".into());
                let space = (rest.iter().position(|&b| b == b' ')).ok_or_else(malformed)?;
                let mode = core::str::from_utf8(&rest[..space])
                    .ok()
                    .and_then(|m| u32::from_str_radix(m, 8).ok())
                    .ok_or_else(malformed)?;
                rest = &rest[space + 1..];
                let nul = (rest.iter().position(|&b| b == 0)).ok_or_else(malformed)?;
                let name = &rest[..nul];
                // No file can have such a name, and nothing here reads it.
                if name.is_empty() || name.contains(&b'/') {
                    return Err(malformed());
                }
                let (id, after) = rest[nul + 1..]
                    .split_at_checked(algo.raw_len())
                    .ok_or_else(malformed)?;
                rest = after;
                let kind = match FileMode::from_mode_bits(mode)? {
                    FileMode::Gitlink => continue, // a commit in another repository
                    FileMode::Tree => ObjectType::Tree,
                    _ => ObjectType::Blob,
                };
                out.push((ObjectId::from_bytes(algo, id)?, kind));
            }
        }
    }
    Ok(out)
}

/// Whether `ancestor` is reachable from `descendant` by following commit
/// parents (a commit is its own ancestor). This is the fast-forward test:
/// pushing `new` over `old` is a fast-forward iff `old` is an ancestor of
/// `new`. Missing commits stop that branch of the walk rather than erroring.
pub fn is_ancestor<D: ObjectDatabase>(
    odb: &D,
    ancestor: &ObjectId,
    descendant: &ObjectId,
) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(*descendant);
    seen.insert(*descendant);
    while let Some(id) = queue.pop_front() {
        let payload = match odb.read_typed(&id, ObjectType::Commit) {
            Ok(p) => p,
            Err(Error::NotFound(_)) | Err(Error::UnexpectedType { .. }) => continue,
            Err(e) => return Err(e),
        };
        let commit = Commit::parse(odb.algo(), &payload)?;
        for parent in commit.parents {
            if &parent == ancestor {
                return Ok(true);
            }
            if seen.insert(parent) {
                queue.push_back(parent);
            }
        }
    }
    Ok(false)
}

/// Finds the best merge base of two commits (`git merge-base a b`), or `None`
/// if they share no history.
///
/// A *best* common ancestor is one that is not itself an ancestor of another
/// common ancestor. (A breadth-first "first common commit found" is not
/// enough: following a merge's first parent can reach an older common
/// ancestor before the newer one behind the second parent.) Criss-cross
/// histories have several best bases; [`merge_bases`] returns them all, and
/// this picks the one with the newest committer date (ties broken by id) —
/// always one of the bases `git merge-base --all` reports.
pub fn merge_base<D: ObjectDatabase>(
    odb: &D,
    a: &ObjectId,
    b: &ObjectId,
) -> Result<Option<ObjectId>> {
    let mut best: Option<(i64, ObjectId)> = None;
    for id in merge_bases(odb, a, b)? {
        let time = Commit::parse(odb.algo(), &odb.read_typed(&id, ObjectType::Commit)?)?
            .committer
            .time;
        // Newest first; on a date tie the smaller id wins, deterministically.
        if best.is_none_or(|(t, _)| time > t) {
            best = Some((time, id));
        }
    }
    Ok(best.map(|(_, id)| id))
}

/// All best common ancestors of two commits (`git merge-base --all a b`),
/// sorted by id; empty if the histories are unrelated.
///
/// Missing commits (a shallow boundary) end their branch of the walk.
pub fn merge_bases<D: ObjectDatabase>(
    odb: &D,
    a: &ObjectId,
    b: &ObjectId,
) -> Result<Vec<ObjectId>> {
    merge_bases_many(odb, a, core::slice::from_ref(b))
}

/// All best bases of `a` and a hypothetical merge of the other tips, sorted
/// by id. Each commit is read at most once, including shared history.
pub fn merge_bases_many<D: ObjectDatabase>(
    odb: &D,
    a: &ObjectId,
    others: &[ObjectId],
) -> Result<Vec<ObjectId>> {
    // Keep only the first side's edges. When the second walk encounters
    // one of them, all its ancestors are also common. Only the first hits
    // can be best bases, though one hit may still be below another one.
    let mut edges = BTreeMap::new();
    let mut stack = alloc::vec![*a];
    while let Some(id) = stack.pop() {
        if edges.contains_key(&id) {
            continue;
        }
        if let Some(parents) = parents_if_present(odb, &id)? {
            stack.extend_from_slice(&parents);
            edges.insert(id, parents);
        }
    }
    let mut hits = BTreeSet::new();
    let mut seen = BTreeSet::new();
    stack.extend_from_slice(others);
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        if edges.contains_key(&id) {
            hits.insert(id);
        } else if let Some(parents) = parents_if_present(odb, &id)? {
            stack.extend(parents);
        }
    }
    if hits.len() > 1 {
        stack.extend(hits.iter().copied());
        while let Some(id) = stack.pop() {
            if let Some(parents) = edges.remove(&id) {
                for parent in parents {
                    hits.remove(&parent);
                    stack.push(parent);
                }
            }
        }
    }
    Ok(hits.into_iter().collect())
}

/// Keep the tips which are not ancestors of any other tip. Order and the
/// first occurrence of each distinct id are retained (`merge-base --independent`).
pub fn independent<D: ObjectDatabase>(odb: &D, tips: &[ObjectId]) -> Result<Vec<ObjectId>> {
    let mut keep: BTreeSet<_> = tips.iter().copied().collect();
    if keep.len() > 1 {
        let mut seen = BTreeSet::new();
        let mut stack = tips.to_vec();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            if let Some(parents) = parents_if_present(odb, &id)? {
                for parent in parents {
                    keep.remove(&parent);
                    stack.push(parent);
                }
            }
        }
    }
    Ok(tips.iter().copied().filter(|id| keep.remove(id)).collect())
}

fn parents_if_present<D: ObjectDatabase>(odb: &D, id: &ObjectId) -> Result<Option<Vec<ObjectId>>> {
    match odb.read_typed(id, ObjectType::Commit) {
        Ok(bytes) => Ok(Some(Commit::parse(odb.algo(), &bytes)?.parents)),
        Err(Error::NotFound(_) | Error::UnexpectedType { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

mod trees;
pub use trees::{TreeVisit, visit_tree_changes};

/// One entry of a tree-to-tree diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeDiffEntry {
    /// The path (relative to the tree root).
    pub path: alloc::vec::Vec<u8>,
    /// How the path changed from the old tree to the new.
    pub change: TreeChange,
}

/// How a path differs between two trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeChange {
    /// Only in the new tree.
    Added,
    /// In both, with a different id or mode.
    Modified,
    /// Only in the old tree.
    Deleted,
}

/// Computes the name-status diff between two trees (`git diff --name-status` /
/// `git diff-tree`): every path that was added, modified, or deleted, sorted by
/// path. Either id may be `None` to diff against the empty tree.
pub fn diff_trees<D: ObjectDatabase>(
    odb: &D,
    old: Option<&ObjectId>,
    new: Option<&ObjectId>,
) -> Result<alloc::vec::Vec<TreeDiffEntry>> {
    let mut out = Vec::new();
    visit_tree_changes(odb, old.copied(), new.copied(), |path, a, b| {
        if a.or(b).is_some_and(|(m, _)| m.is_tree()) {
            return TreeVisit::Descend;
        }
        let change = match (a, b) {
            (None, _) => TreeChange::Added,
            (_, None) => TreeChange::Deleted,
            _ => TreeChange::Modified,
        };
        out.push(TreeDiffEntry {
            path: path.to_vec(),
            change,
        });
        TreeVisit::Skip
    })?;
    Ok(out)
}

/// Recursively flattens a tree into a `path → (mode, id)` map, with `/`-joined
/// paths relative to the tree root (the shape `git status`/`diff` compare
/// against). Subtrees are descended into; gitlinks are included as-is.
pub fn flatten_tree<D: ObjectDatabase>(
    odb: &D,
    tree_id: &ObjectId,
) -> Result<alloc::collections::BTreeMap<alloc::vec::Vec<u8>, (FileMode, ObjectId)>> {
    let mut out = alloc::collections::BTreeMap::new();
    visit_tree(odb, tree_id, |path, entry| {
        if entry.mode != FileMode::Tree {
            out.insert(path.to_vec(), (entry.mode, entry.id));
        }
        Ok(true)
    })?;
    Ok(out)
}

/// Visit each entry in tree order. The callback receives the raw, root-relative
/// path and returns whether to descend into a directory. Sibling entries may
/// share a subtree. A replacement that makes a tree contain itself is an error.
/// The stack and path buffer grow with depth without recursion.
pub fn visit_tree<D: ObjectDatabase>(
    odb: &D,
    root: &ObjectId,
    mut visit: impl FnMut(&[u8], &crate::object::TreeEntry) -> Result<bool>,
) -> Result<()> {
    let entries = |id: &ObjectId| -> Result<_> {
        let payload = odb.read_typed(id, ObjectType::Tree)?;
        Ok(Tree::parse(odb.algo(), &payload)?.entries.into_iter())
    };
    let mut path = Vec::new();
    let mut active = BTreeSet::from([*root]);
    let mut stack = alloc::vec![(*root, 0usize, entries(root)?)];
    while let Some((id, len, iter)) = stack.last_mut() {
        let Some(entry) = iter.next() else {
            active.remove(id);
            stack.pop();
            continue;
        };
        path.truncate(*len);
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&entry.name);
        if visit(&path, &entry)? && entry.mode == FileMode::Tree {
            if !active.insert(entry.id) {
                return Err(Error::Parse(alloc::format!("cyclic tree at {}", entry.id)));
            }
            stack.push((entry.id, path.len(), entries(&entry.id)?));
        }
    }
    Ok(())
}

/// A commit waiting in a [`RevWalk`] queue, ordered like git's date-sorted
/// commit list: newest committer date first, and among equal dates the one
/// queued first.
struct Queued {
    time: i64,
    seq: u64,
    id: ObjectId,
    commit: Commit,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == core::cmp::Ordering::Equal
    }
}
impl Eq for Queued {}
impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Queued {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        // BinaryHeap is a max-heap: a later date, then an *earlier* sequence
        // number, compares greater.
        self.time
            .cmp(&other.time)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// An iterator over commits reachable from one or more tips, in `git log` /
/// `git rev-list` default order.
///
/// Like git's default (unlimited) revision walk, commits are emitted newest
/// committer date first: the walk keeps a date-ordered queue seeded with the
/// tips, pops the newest commit, and queues its not-yet-seen parents; commits
/// with equal dates come out in the order they were queued. Each commit is
/// yielded once. Commits missing from the database (a shallow boundary) are
/// skipped.
pub struct RevWalk<'a, D: ObjectDatabase> {
    odb: &'a D,
    /// Tips not yet loaded into `queue` (loaded lazily by the first step).
    pending_tips: Vec<ObjectId>,
    queue: alloc::collections::BinaryHeap<Queued>,
    seen: BTreeSet<ObjectId>,
    seq: u64,
}

impl<'a, D: ObjectDatabase> RevWalk<'a, D> {
    /// Starts a walk from the given commit tips.
    pub fn new(odb: &'a D, tips: &[ObjectId]) -> Self {
        RevWalk {
            odb,
            pending_tips: tips.to_vec(),
            queue: alloc::collections::BinaryHeap::new(),
            seen: BTreeSet::new(),
            seq: 0,
        }
    }

    /// Reads `id` and queues it (once); a missing commit is skipped.
    fn enqueue(&mut self, id: ObjectId) -> Result<()> {
        if !self.seen.insert(id) {
            return Ok(());
        }
        let payload = match self.odb.read_typed(&id, ObjectType::Commit) {
            Ok(p) => p,
            Err(Error::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let commit = Commit::parse(self.odb.algo(), &payload)?;
        self.seq += 1;
        self.queue.push(Queued {
            time: commit.committer.time,
            seq: self.seq,
            id,
            commit,
        });
        Ok(())
    }

    /// Advances to the next commit, returning its id and parsed value.
    fn step(&mut self) -> Result<Option<(ObjectId, Commit)>> {
        for tip in core::mem::take(&mut self.pending_tips) {
            self.enqueue(tip)?;
        }
        let Some(Queued { id, commit, .. }) = self.queue.pop() else {
            return Ok(None);
        };
        for &parent in &commit.parents {
            self.enqueue(parent)?;
        }
        Ok(Some((id, commit)))
    }
}

impl<'a, D: ObjectDatabase> Iterator for RevWalk<'a, D> {
    type Item = Result<(ObjectId, Commit)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.step().transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::tree::TreeEntry;
    use crate::object::{Signature, Tree};
    use crate::odb::MemoryOdb;
    use crate::oid::HashAlgo;

    fn sig() -> Signature {
        Signature {
            name: b"T".to_vec(),
            email: b"t@e".to_vec(),
            time: 0,
            tz: b"+0000".to_vec(),
        }
    }

    fn commit(odb: &MemoryOdb, tree: ObjectId, parents: Vec<ObjectId>) -> ObjectId {
        commit_msg(odb, tree, parents, b"m\n")
    }

    fn commit_msg(odb: &MemoryOdb, tree: ObjectId, parents: Vec<ObjectId>, msg: &[u8]) -> ObjectId {
        let c = Commit {
            tree,
            parents,
            author: sig(),
            committer: sig(),
            extra_headers: Vec::new(),
            message: msg.to_vec(),
        };
        odb.write(ObjectType::Commit, &c.serialize()).unwrap()
    }

    #[test]
    fn reachability_and_send_set() {
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let blob = odb.write(ObjectType::Blob, b"hello\n").unwrap();
        let tree = Tree {
            entries: alloc::vec![TreeEntry {
                mode: FileMode::Regular,
                name: b"a".to_vec(),
                id: blob,
            }],
        };
        let tree_id = odb.write(ObjectType::Tree, &tree.serialize()).unwrap();
        let c1 = commit(&odb, tree_id, Vec::new());
        let c2 = commit(&odb, tree_id, alloc::vec![c1]);

        // Closure of c2 includes both commits, the tree, and the blob.
        let all = reachable_objects(&odb, &[c2]).unwrap();
        assert!(all.contains(&c1) && all.contains(&c2));
        assert!(all.contains(&tree_id) && all.contains(&blob));
        assert_eq!(all.len(), 4);

        // What to send for c2 given the peer has c1: only c2 (tree+blob shared).
        let send = objects_to_send(&odb, &[c2], &[c1]).unwrap();
        assert!(send.contains(&c2));
        assert!(!send.contains(&c1) && !send.contains(&tree_id) && !send.contains(&blob));
        assert_eq!(send.len(), 1);
    }

    #[test]
    fn missing_tree_objects_reports_absent_blobs_across_subtrees() {
        // The root tree references a top-level blob and a subtree; the subtree
        // references an inner blob. The local odb (a `blob:none` partial clone)
        // holds both trees but neither blob.
        let full = MemoryOdb::new(HashAlgo::Sha1);
        let top = full.write(ObjectType::Blob, b"top\n").unwrap();
        let inner = full.write(ObjectType::Blob, b"inner\n").unwrap();
        let subtree = Tree {
            entries: alloc::vec![TreeEntry {
                mode: FileMode::Regular,
                name: b"inner.txt".to_vec(),
                id: inner,
            }],
        };
        let subtree_id = full.write(ObjectType::Tree, &subtree.serialize()).unwrap();
        let root = Tree {
            entries: alloc::vec![
                TreeEntry {
                    mode: FileMode::Regular,
                    name: b"top.txt".to_vec(),
                    id: top,
                },
                TreeEntry {
                    mode: FileMode::Tree,
                    name: b"sub".to_vec(),
                    id: subtree_id,
                },
            ],
        };
        let root_id = full.write(ObjectType::Tree, &root.serialize()).unwrap();

        // A partial clone: trees present, blobs absent.
        let local = MemoryOdb::new(HashAlgo::Sha1);
        local.write(ObjectType::Tree, &subtree.serialize()).unwrap();
        local.write(ObjectType::Tree, &root.serialize()).unwrap();

        let mut missing = missing_tree_objects(&local, &root_id).unwrap();
        missing.sort();
        let mut expected = alloc::vec![top, inner];
        expected.sort();
        assert_eq!(missing, expected, "both blobs are reported missing");

        // After backfilling the blobs, nothing is missing.
        local.write(ObjectType::Blob, b"top\n").unwrap();
        local.write(ObjectType::Blob, b"inner\n").unwrap();
        assert!(missing_tree_objects(&local, &root_id).unwrap().is_empty());

        // A missing subtree is itself reported (and not descended into).
        let empty = MemoryOdb::new(HashAlgo::Sha1);
        empty.write(ObjectType::Tree, &root.serialize()).unwrap();
        let missing = missing_tree_objects(&empty, &root_id).unwrap();
        assert!(missing.contains(&subtree_id));
        assert!(missing.contains(&top));
    }

    #[test]
    fn shallow_walk_truncates_history_and_marks_the_boundary() {
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let tree = odb
            .write(ObjectType::Tree, &Tree::default().serialize())
            .unwrap();
        // A linear chain c1 → c2 → c3 (c3 is the tip).
        let c1 = commit(&odb, tree, Vec::new());
        let c2 = commit_msg(&odb, tree, alloc::vec![c1], b"c2\n");
        let c3 = commit_msg(&odb, tree, alloc::vec![c2], b"c3\n");
        let none = BTreeSet::new();

        // Depth 1: only the tip; the tip is the shallow boundary.
        let d1 = shallow_objects_to_send(&odb, &[c3], 1, &none).unwrap();
        assert!(d1.objects.contains(&c3) && d1.objects.contains(&tree));
        assert!(!d1.objects.contains(&c2) && !d1.objects.contains(&c1));
        assert_eq!(d1.shallow, BTreeSet::from([c3]));

        // Depth 2: tip and its parent; the parent is the boundary.
        let d2 = shallow_objects_to_send(&odb, &[c3], 2, &none).unwrap();
        assert!(d2.objects.contains(&c3) && d2.objects.contains(&c2));
        assert!(!d2.objects.contains(&c1));
        assert_eq!(d2.shallow, BTreeSet::from([c2]));

        // Depth 3 reaches the root, which has no parents → no shallow boundary.
        let d3 = shallow_objects_to_send(&odb, &[c3], 3, &none).unwrap();
        assert!(d3.objects.contains(&c1));
        assert!(d3.shallow.is_empty());
    }

    #[test]
    fn ancestry_and_merge_base() {
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let tree = odb
            .write(ObjectType::Tree, &Tree::default().serialize())
            .unwrap();
        // root → a → {b, c} (a fork; b and c differ by message so their ids differ)
        let root = commit(&odb, tree, Vec::new());
        let a = commit(&odb, tree, alloc::vec![root]);
        let b = commit_msg(&odb, tree, alloc::vec![a], b"b\n");
        let c = commit_msg(&odb, tree, alloc::vec![a], b"c\n");

        assert!(is_ancestor(&odb, &root, &b).unwrap());
        assert!(is_ancestor(&odb, &a, &c).unwrap());
        assert!(is_ancestor(&odb, &b, &b).unwrap()); // reflexive
        assert!(!is_ancestor(&odb, &b, &c).unwrap()); // siblings
        assert!(!is_ancestor(&odb, &c, &a).unwrap()); // descendant is not ancestor

        // The merge base of the two forks is their common parent `a`.
        assert_eq!(merge_base(&odb, &b, &c).unwrap(), Some(a));
        // A linear pair's base is the older commit.
        assert_eq!(merge_base(&odb, &root, &b).unwrap(), Some(root));
    }

    #[test]
    fn tree_diff_name_status() {
        use crate::object::tree::TreeEntry;
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let blob1 = odb.write(ObjectType::Blob, b"one\n").unwrap();
        let blob2 = odb.write(ObjectType::Blob, b"two\n").unwrap();

        // old: {keep, gone}
        let old = odb
            .write(
                ObjectType::Tree,
                &Tree {
                    entries: alloc::vec![
                        TreeEntry {
                            mode: FileMode::Regular,
                            name: b"keep".to_vec(),
                            id: blob1
                        },
                        TreeEntry {
                            mode: FileMode::Regular,
                            name: b"gone".to_vec(),
                            id: blob1
                        },
                    ],
                }
                .serialize(),
            )
            .unwrap();
        // new: {keep (changed), added}
        let new = odb
            .write(
                ObjectType::Tree,
                &Tree {
                    entries: alloc::vec![
                        TreeEntry {
                            mode: FileMode::Regular,
                            name: b"keep".to_vec(),
                            id: blob2
                        },
                        TreeEntry {
                            mode: FileMode::Regular,
                            name: b"added".to_vec(),
                            id: blob1
                        },
                    ],
                }
                .serialize(),
            )
            .unwrap();

        let diff = diff_trees(&odb, Some(&old), Some(&new)).unwrap();
        let find = |p: &[u8]| diff.iter().find(|e| e.path == p).map(|e| e.change);
        assert_eq!(find(b"added"), Some(TreeChange::Added));
        assert_eq!(find(b"keep"), Some(TreeChange::Modified));
        assert_eq!(find(b"gone"), Some(TreeChange::Deleted));
        assert_eq!(diff.len(), 3);
    }

    /// [`check_connected`] with the objects of `received` on top of `odb`.
    fn connected(
        odb: &MemoryOdb,
        received: &[ObjectId],
        tip: ObjectId,
        existing: &[ObjectId],
    ) -> Result<BTreeSet<ObjectId>> {
        let is_new = |id: &ObjectId| received.contains(id);
        check_connected(odb, &[tip], existing, &BTreeSet::new(), &is_new)
    }

    /// Copies the objects `ids` into a store of their own.
    fn only(from: &MemoryOdb, ids: &[ObjectId]) -> MemoryOdb {
        let to = MemoryOdb::new(HashAlgo::Sha1);
        for id in ids {
            let (ty, payload) = from.read(id).unwrap();
            to.write(ty, &payload).unwrap();
        }
        to
    }

    #[test]
    fn connectivity_finds_whatever_is_missing() {
        let all = MemoryOdb::new(HashAlgo::Sha1);
        let blob = all.write(ObjectType::Blob, b"x\n").unwrap();
        let entry = |mode, name: &[u8], id| TreeEntry {
            mode,
            name: name.to_vec(),
            id,
        };
        let tree_of =
            |entries| (all.write(ObjectType::Tree, &Tree { entries }.serialize())).unwrap();
        let elsewhere = ObjectId::from_bytes(HashAlgo::Sha1, &[7; 20]).unwrap();
        let sub = tree_of(alloc::vec![entry(FileMode::Regular, b"f", blob)]);
        let top = tree_of(alloc::vec![
            entry(FileMode::Gitlink, b"module", elsewhere),
            entry(FileMode::Tree, b"sub", sub),
        ]);
        let c1 = commit(&all, top, Vec::new());
        let c2 = commit_msg(&all, top, alloc::vec![c1], b"two\n");
        let objects = [blob, sub, top, c1, c2];

        let whole = only(&all, &objects);
        assert_eq!(connected(&whole, &objects, c2, &[]).unwrap().len(), 5);
        for missing in objects {
            let rest: Vec<ObjectId> = (objects.into_iter()).filter(|i| *i != missing).collect();
            let odb = only(&all, &rest);
            // Whether what is there has just come or was lying about already.
            for received in [&rest[..], &[]] {
                let err = connected(&odb, received, c2, &[]).unwrap_err();
                assert!(matches!(err, Error::NotFound(_)), "{missing}: {err}");
            }
        }

        // What the refs lead to is not looked at again, damaged or not: neither
        // a tip nor an ancestor of one.
        let c3 = commit_msg(&all, top, alloc::vec![c1], b"three\n");
        let odb = only(&all, &[c1, c2, c3, top]);
        assert!(connected(&odb, &[c2], c2, &[c1]).is_ok());
        assert!(connected(&odb, &[c3], c3, &[c2]).is_ok());
        assert!(connected(&odb, &[], c1, &[c2]).is_ok());
        assert!(connected(&odb, &[c3], c3, &[]).is_err());

        // A shallow boundary ends the history.
        let odb = only(&all, &[blob, sub, top, c2]);
        let shallow = [c2].into_iter().collect();
        assert!(check_connected(&odb, &[c2], &[], &shallow, &|_| true).is_ok());
    }

    #[test]
    fn connectivity_minds_the_types() {
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let blob = odb.write(ObjectType::Blob, b"x\n").unwrap();
        let bad = Tree {
            entries: alloc::vec![TreeEntry {
                mode: FileMode::Tree,
                name: b"d".to_vec(),
                id: blob,
            }],
        };
        let tree = odb.write(ObjectType::Tree, &bad.serialize()).unwrap();
        let not_a_tree = commit(&odb, blob, Vec::new());
        for tip in [commit(&odb, tree, Vec::new()), not_a_tree] {
            let err = connected(&odb, &[], tip, &[]).unwrap_err();
            assert!(matches!(err, Error::UnexpectedType { .. }), "{err}");
        }
        // A mode of old times is not a defect.
        let mut old = b"100664 f\0".to_vec();
        old.extend_from_slice(blob.as_bytes());
        let old = odb.write(ObjectType::Tree, &old).unwrap();
        assert!(connected(&odb, &[], commit(&odb, old, Vec::new()), &[]).is_ok());
    }

    #[test]
    fn revwalk_yields_history() {
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let tree = odb
            .write(ObjectType::Tree, &Tree::default().serialize())
            .unwrap();
        let c1 = commit(&odb, tree, Vec::new());
        let c2 = commit(&odb, tree, alloc::vec![c1]);
        let c3 = commit(&odb, tree, alloc::vec![c2]);

        let ids: Vec<ObjectId> = RevWalk::new(&odb, &[c3]).map(|r| r.unwrap().0).collect();
        assert_eq!(ids, alloc::vec![c3, c2, c1]);
    }

    fn commit_at(odb: &MemoryOdb, parents: Vec<ObjectId>, time: i64) -> ObjectId {
        let tree = odb.write(ObjectType::Tree, b"").unwrap();
        let mut s = sig();
        s.time = time;
        let c = Commit {
            tree,
            parents,
            author: s.clone(),
            committer: s,
            extra_headers: Vec::new(),
            message: alloc::format!("at {time}\n").into_bytes(),
        };
        odb.write(ObjectType::Commit, &c.serialize()).unwrap()
    }

    #[test]
    fn merge_base_prefers_the_newest_common_ancestor() {
        // o ← a1 ← a2          (a)
        //  ↖     ↖
        //    m ───┘             (b = merge [o, a1])
        // Breadth-first from b meets `o` (first parent) before `a1`, but a1 is
        // the best base: o is an ancestor of a1.
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let o = commit_at(&odb, alloc::vec![], 1);
        let a1 = commit_at(&odb, alloc::vec![o], 2);
        let a2 = commit_at(&odb, alloc::vec![a1], 3);
        let m = commit_at(&odb, alloc::vec![o, a1], 4);
        assert_eq!(merge_base(&odb, &a2, &m).unwrap(), Some(a1));
        assert_eq!(merge_base(&odb, &m, &a2).unwrap(), Some(a1));
        assert_eq!(merge_bases(&odb, &a2, &m).unwrap(), alloc::vec![a1]);

        // Criss-cross: p and q each merge the other's parent → two bases.
        let p1 = commit_at(&odb, alloc::vec![a2], 5);
        let q1 = commit_at(&odb, alloc::vec![a2], 6);
        let p2 = commit_at(&odb, alloc::vec![p1, q1], 7);
        let q2 = commit_at(&odb, alloc::vec![q1, p1], 8);
        let mut want = alloc::vec![p1, q1];
        want.sort();
        assert_eq!(merge_bases(&odb, &p2, &q2).unwrap(), want);
        // The single answer is the newer of the two.
        assert_eq!(merge_base(&odb, &p2, &q2).unwrap(), Some(q1));
    }

    #[test]
    fn revwalk_is_date_ordered_like_rev_list() {
        // A merge of a long branch and a short one: breadth-first would emit
        // the short branch's old commit before the long branch's newer ones.
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let root = commit_at(&odb, alloc::vec![], 10);
        let short = commit_at(&odb, alloc::vec![root], 20);
        let l1 = commit_at(&odb, alloc::vec![root], 30);
        let l2 = commit_at(&odb, alloc::vec![l1], 40);
        let l3 = commit_at(&odb, alloc::vec![l2], 50);
        let merge = commit_at(&odb, alloc::vec![short, l3], 60);
        let ids: Vec<ObjectId> = RevWalk::new(&odb, &[merge]).map(|r| r.unwrap().0).collect();
        assert_eq!(ids, alloc::vec![merge, l3, l2, l1, short, root]);
    }
}
