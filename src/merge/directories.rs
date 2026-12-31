//! Directory renames: what the renames of single files say about the directory
//! they were in.
//!
//! When one side moves the files of `lib/` to `src/lib/` and the other adds
//! `lib/new`, the new file most likely belongs in `src/lib/` as well. git never
//! records that a directory was renamed, so it is concluded from the files, by
//! the rules in git's `technical/directory-rename-detection`:
//!
//! - Only a directory that is **gone** on the renaming side counts as renamed. If
//!   anything is left in it, or was added to it, it still exists.
//! - The files may have gone to several places. The one that got **most** of
//!   them wins; without a single winner, there is no telling, and the user is
//!   told so.
//! - A file moved from `a/s/f` to `b/s/f` speaks for `a/s` → `b/s` as much as for
//!   `a` → `b`: every parent counts, as long as the rest of the path is the
//!   same.
//!
//! This module only deals in paths; [`super::tree`] applies the result.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

/// The directory a path is in; the root is the empty path.
fn parent(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(at) => &path[..at],
        None => b"",
    }
}

/// The last component of a path.
fn name(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(at) => &path[at + 1..],
        None => path,
    }
}

/// All directories a path is in, innermost first, without the root.
pub(super) fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    let slashes = path.iter().enumerate().rev();
    slashes
        .filter(|(_, b)| **b == b'/')
        .map(|(at, _)| &path[..at])
}

/// Every directory with a file somewhere below it, without the root (which is
/// always there).
pub(super) fn all<'p>(paths: impl Iterator<Item = &'p Vec<u8>>) -> BTreeSet<&'p [u8]> {
    let mut found = BTreeSet::new();
    for path in paths {
        for dir in parents(path) {
            if !found.insert(dir) {
                // The outer ones came along with it.
                break;
            }
        }
    }
    found
}

/// The directories one side renamed.
#[derive(Debug, Default)]
pub(super) struct Renamed {
    /// Old directory → new one (empty for the root).
    pub(super) to: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Directories whose files went to several places, none of which got the
    /// most.
    pub(super) split: Vec<Vec<u8>>,
}

impl Renamed {
    /// Concludes from `files`, the renames (old and new path) of one side, where
    /// the directories in question went.
    pub(super) fn conclude<'p>(
        files: impl Iterator<Item = (&'p [u8], &'p [u8])>,
        questions: &Questions<'_>,
    ) -> Renamed {
        let mut found = Renamed::default();
        for (old, votes) in questions.votes(files) {
            let most = votes.values().copied().max().unwrap_or(0);
            let mut winners = votes.iter().filter(|(_, n)| **n == most);
            match (winners.next(), winners.next()) {
                (Some((new, _)), None) => {
                    found.to.insert(old.to_vec(), new.to_vec());
                }
                _ => found.split.push(old.to_vec()),
            }
        }
        found
    }

    pub(super) fn contains(&self, dir: &[u8]) -> bool {
        self.to.contains_key(dir)
    }

    /// Forgets the directories the `other` side renamed too: with both sides
    /// having made up their mind, there is nothing to conclude.
    pub(super) fn drop_shared(&mut self, other: &mut Renamed) {
        let shared: Vec<Vec<u8>> = self
            .to
            .keys()
            .filter(|dir| other.contains(dir))
            .cloned()
            .collect();
        for dir in shared {
            self.to.remove(&dir);
            other.to.remove(&dir);
        }
    }

    /// Where `path` would go with the directory it is in, if that was renamed.
    pub(super) fn destination(&self, path: &[u8]) -> Option<Vec<u8>> {
        let (old, new) = self.around(path)?;
        Some(moved(path, old, new))
    }

    /// The innermost renamed directory `path` is in, and where it went.
    pub(super) fn around<'s>(&'s self, path: &[u8]) -> Option<(&'s [u8], &'s [u8])> {
        parents(path).find_map(|dir| {
            let (old, new) = self.to.get_key_value(dir)?;
            Some((&old[..], &new[..]))
        })
    }
}

/// `path`, which is in the directory `old`, moved along to `new`.
pub(super) fn moved(path: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let rest = &path[old.len()..]; // starts with a slash
    match new.is_empty() {
        true => rest[1..].to_vec(),
        false => [new, rest].concat(),
    }
}

/// The directories of `base` that are `gone` from one side while the other,
/// `adding`, put new files directly into them.
fn revived<'a, V>(
    base: &BTreeMap<Vec<u8>, V>,
    gone: &BTreeSet<&[u8]>,
    adding: &'a BTreeMap<Vec<u8>, V>,
) -> BTreeSet<&'a [u8]> {
    let added = adding.keys().filter(|p| !base.contains_key(*p));
    added
        .map(|p| parent(p))
        .filter(|dir| gone.contains(dir))
        .collect()
}

/// The directories of `base` that are gone from one side while the other put new
/// files directly into them, whichever side is which.
fn revived_by_either<'s, V>(
    base: &BTreeMap<Vec<u8>, V>,
    sides: &'s [BTreeMap<Vec<u8>, V>; 2],
) -> BTreeSet<&'s [u8]> {
    let mut found = revived(base, &vacated(base, &sides[0]), &sides[1]);
    found.extend(revived(base, &vacated(base, &sides[1]), &sides[0]));
    found
}

/// How many files went where: old directory → new directory → number.
type Votes<'p> = BTreeMap<&'p [u8], BTreeMap<&'p [u8], usize>>;

/// The directories gone from one side for which it is worth asking where they
/// went.
pub(super) struct Questions<'a> {
    asked: BTreeSet<&'a [u8]>,
    /// Those for which the files in subdirectories count as well.
    deep: BTreeSet<&'a [u8]>,
}

impl<'a> Questions<'a> {
    /// The questions that matter for the merge: about the directories `gone` from
    /// one side that are, or are in, a directory the other side put new files
    /// into (or the other way around).
    pub(super) fn new<V>(
        base: &BTreeMap<Vec<u8>, V>,
        sides: &'a [BTreeMap<Vec<u8>, V>; 2],
        gone: &BTreeSet<&'a [u8]>,
    ) -> Self {
        let deep = revived_by_either(base, sides);
        let asked = |dir: &&[u8]| deep.contains(dir) || parents(dir).any(|d| deep.contains(d));
        Questions {
            asked: gone.iter().copied().filter(asked).collect(),
            deep,
        }
    }

    /// The same questions, but about every directory in `gone`.
    pub(super) fn about_all(&self, gone: &BTreeSet<&'a [u8]>) -> Self {
        Questions {
            asked: gone.clone(),
            deep: self.deep.clone(),
        }
    }

    /// The directories a file at `path` says something about if it is renamed.
    fn about<'p>(&self, path: &'p [u8]) -> impl Iterator<Item = &'p [u8]> {
        parents(path).enumerate().filter_map(|(depth, dir)| {
            let counts = self.asked.contains(dir) && (depth == 0 || self.deep.contains(dir));
            counts.then_some(dir)
        })
    }

    /// Counts what `files` (old and new path) say.
    fn votes<'p>(&self, files: impl Iterator<Item = (&'p [u8], &'p [u8])>) -> Votes<'p> {
        let mut votes = Votes::new();
        for (path, new) in files {
            let about: Vec<&[u8]> = self.about(path).collect();
            let (mut old, mut new) = (parent(path), parent(new));
            // The root cannot be renamed.
            while !old.is_empty() && old != new {
                if about.contains(&old) {
                    *votes.entry(old).or_default().entry(new).or_default() += 1;
                }
                if new.is_empty() || name(old) != name(new) {
                    break;
                }
                (old, new) = (parent(old), parent(new));
            }
        }
        votes
    }

    /// Where the directories in question seem to have gone by `files` (old and new
    /// path). Unlike [`Renamed::conclude`] this is just a hint, so one of several
    /// equally likely ones will do.
    pub(super) fn guess<'p>(
        &self,
        files: impl Iterator<Item = (&'p [u8], &'p [u8])>,
    ) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let votes = self.votes(files).into_iter();
        let best = votes.filter_map(|(old, votes)| {
            let order = |new: &[u8]| core::cmp::Reverse(fnv1(new) % 64);
            let best = votes.into_iter().max_by_key(|(new, n)| (*n, order(new)))?;
            Some((old.to_vec(), best.0.to_vec()))
        });
        best.collect()
    }

    /// Those of the `unpaired` paths that can still make a difference, considering
    /// what `files` (old and new path) say already.
    ///
    /// They cannot once a place is so far ahead that even with all unpaired files
    /// of the directory, the next best would not catch up. And only directories
    /// that got new files matter: for others, no new votes are sought.
    pub(super) fn undecided<'p>(
        &self,
        unpaired: &[&'p [u8]],
        files: impl Iterator<Item = (&'p [u8], &'p [u8])>,
    ) -> BTreeSet<&'p [u8]> {
        let about = |path: &'p [u8]| self.about(path).filter(|dir| self.deep.contains(dir));
        let mut open: BTreeMap<&[u8], usize> = BTreeMap::new();
        for dir in unpaired.iter().flat_map(|path| about(path)) {
            *open.entry(dir).or_default() += 1;
        }
        let votes = self.votes(files);
        open.retain(|dir, missing| {
            let Some(votes) = votes.get(dir) else {
                return true;
            };
            let mut counts: Vec<usize> = votes.values().copied().collect();
            counts.sort_unstable_by(|a, b| b.cmp(a));
            counts[0] <= counts.get(1).unwrap_or(&0) + *missing
        });
        let unpaired = unpaired.iter().copied();
        unpaired
            .filter(|path| about(path).any(|dir| open.contains_key(dir)))
            .collect()
    }
}

/// The files of `base` missing in `side` that are worth looking for elsewhere:
/// those the `other` side changed or deleted, and those anywhere in one of the
/// directories `gone` from `side` that `other` put a new file into.
pub(super) fn sources<'b, V: PartialEq>(
    base: &'b BTreeMap<Vec<u8>, V>,
    side: &BTreeMap<Vec<u8>, V>,
    other: &BTreeMap<Vec<u8>, V>,
    gone: &BTreeSet<&[u8]>,
) -> BTreeSet<&'b [u8]> {
    let revived = revived(base, gone, other);
    base.iter()
        .filter(|(p, _)| !side.contains_key(*p))
        .filter(|(p, v)| other.get(*p) != Some(v) || parents(p).any(|dir| revived.contains(dir)))
        .map(|(p, _)| &p[..])
        .collect()
}

/// The directories of `base` that `side` does not have any more.
pub(super) fn vacated<'b, V>(
    base: &'b BTreeMap<Vec<u8>, V>,
    side: &BTreeMap<Vec<u8>, V>,
) -> BTreeSet<&'b [u8]> {
    let left = all(side.keys());
    let mut dirs = all(base.keys());
    dirs.retain(|dir| !left.contains(dir));
    dirs
}

/// The order in which files are considered when looking for renames on one side.
/// It decides which of several equally good targets a file was renamed to, so it
/// is git's, as observed: first what is in directories (or the root) that the
/// other side has changed too, by path. Then, one after the other, the
/// directories that only this side changed, again by path within each; these in
/// the order of a hash table with their paths as keys.
pub(super) struct SearchOrder {
    /// Paths the other side changed, and all directories around them.
    shared: BTreeSet<Vec<u8>>,
    /// Directories that are gone on one side while the other added files to them.
    /// They count as shared with everything below, new directories too.
    revived: BTreeSet<Vec<u8>>,
}

impl SearchOrder {
    /// The order for side `n` of `sides`.
    pub(super) fn new<V: PartialEq>(
        base: &BTreeMap<Vec<u8>, V>,
        sides: &[BTreeMap<Vec<u8>, V>; 2],
        n: usize,
    ) -> SearchOrder {
        let other = &sides[1 - n];
        let changed = base.iter().filter(|(p, v)| other.get(*p) != Some(v));
        let changed = changed.map(|(p, _)| p);
        let added = other.keys().filter(|p| !base.contains_key(*p));
        let changed: Vec<&Vec<u8>> = changed.chain(added).collect();
        let mut shared = all(changed.iter().copied());
        shared.extend(changed.iter().map(|p| &p[..]));

        let revived = revived_by_either(base, sides);
        SearchOrder {
            shared: shared.into_iter().map(<[u8]>::to_vec).collect(),
            revived: revived.into_iter().map(<[u8]>::to_vec).collect(),
        }
    }

    /// The outermost directory of `path` that only this side changed.
    pub(super) fn own_directory<'p>(&self, path: &'p [u8]) -> Option<&'p [u8]> {
        if parents(path).any(|dir| self.revived.contains(dir)) {
            return None;
        }
        parents(path)
            .take_while(|dir| !self.shared.contains(*dir))
            .last()
    }

    /// Sorts files, which are ordered by path, into search order.
    pub(super) fn sort<V>(&self, files: &mut [(Vec<u8>, V)]) {
        let dirs: BTreeSet<Vec<u8>> = files
            .iter()
            .filter_map(|(p, _)| self.own_directory(p))
            .map(<[u8]>::to_vec)
            .collect();
        // The table starts with 64 buckets and grows fourfold when it is more
        // than 80% full; a new entry goes to the front of its bucket.
        let mut buckets = 64;
        while dirs.len() > buckets * 4 / 5 {
            buckets *= 4;
        }
        let place = |path: &[u8]| {
            let dir = self.own_directory(path)?;
            let bucket = fnv1(dir) as usize % buckets;
            Some((bucket, core::cmp::Reverse(dir.to_vec())))
        };
        files.sort_by_cached_key(|(p, _)| place(p));
    }
}

/// Whether git merges in two rounds, given which of our and their side miss files
/// that matter (`searched`).
///
/// To find renames, it has to look into directories that only one side changed,
/// which could be taken as they are otherwise. If that made it look at three
/// times the entries or more, it starts over once it knows the renames that
/// matter, and forgets all others. In all but the smallest trees, that is the
/// normal case.
pub(super) fn two_rounds<V: PartialEq>(
    base: &BTreeMap<Vec<u8>, V>,
    sides: &[BTreeMap<Vec<u8>, V>; 2],
    orders: &[SearchOrder; 2],
    searched: [bool; 2],
) -> bool {
    let files = || sides.iter().flat_map(|side| side.keys()).chain(base.keys());
    let mut entries = all(files());
    entries.extend(files().map(|p| &p[..]));
    let (mut first, mut second) = (0usize, 0usize);
    for entry in entries {
        // What is the same everywhere is never looked into.
        let same = |dir: &[u8]| !orders.iter().any(|order| order.shared.contains(dir));
        if parents(entry).any(same) {
            continue;
        }
        let own = orders.each_ref().map(|o| o.own_directory(entry).is_some());
        first += usize::from(
            !own.iter()
                .zip(searched)
                .any(|(own, searched)| *own && !searched),
        );
        second += usize::from(!own.contains(&true));
    }
    searched.contains(&true) && first >= 3 * second
}

/// The directories git ends up taking as they are, without looking into them,
/// because only one side changed them. That is for the sides that are
/// `unexplored`: where there are no renames to be found, or in the second of
/// [`two_rounds`]. `renamed` are the renames of either side.
pub(super) fn taken_whole<V: PartialEq>(
    base: &BTreeMap<Vec<u8>, V>,
    sides: &[BTreeMap<Vec<u8>, V>; 2],
    orders: &[SearchOrder; 2],
    renamed: &[BTreeMap<Vec<u8>, Vec<u8>>; 2],
    unexplored: [bool; 2],
) -> BTreeSet<Vec<u8>> {
    let mut found = BTreeSet::new();
    for (n, side) in sides.iter().enumerate().filter(|(n, _)| unexplored[*n]) {
        let order = &orders[n];
        // Directories a renamed file went to are looked into after all.
        let targets = all(renamed[n].values());
        for path in base.keys().chain(side.keys()) {
            let Some(outermost) = order.own_directory(path) else {
                continue;
            };
            let dirs = parents(path).take_while(|dir| dir.len() >= outermost.len());
            let whole = dirs.take_while(|dir| !targets.contains(dir)).last();
            found.extend(whole.map(<[u8]>::to_vec));
        }
    }
    found
}

/// The 32-bit FNV-1 hash.
fn fnv1(data: &[u8]) -> u32 {
    data.iter().fold(0x811c_9dc5, |hash: u32, &b| {
        hash.wrapping_mul(0x0100_0193) ^ u32::from(b)
    })
}
