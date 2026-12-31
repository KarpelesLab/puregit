//! Rename detection: pairing deleted paths with added ones.
//!
//! git does not record renames. `git status`, `git diff -M` and friends work
//! them out afterwards, by comparing the paths a change *deleted* with those it
//! *added* and pairing the ones whose content is the same or similar enough
//! (gitdiffcore(7), "diffcore-rename"). [`detect`] is that step: it takes the
//! two candidate lists and a way to read their content, and returns the pairs.
//! It knows nothing about trees, the index or the work tree, so any comparison
//! that yields deletions and additions can use it.
//!
//! # How pairs are chosen
//!
//! Three passes, each only looking at what the previous ones left unpaired:
//!
//! 1. **Exact.** Every added path takes a deleted path with the same object id
//!    — one with the same file name if there is one, otherwise the first in
//!    path order. No content is read.
//! 2. **Same file name.** A file name that belongs to exactly one deleted and
//!    one added path (a file moved to another directory) is compared directly,
//!    and paired if the similarity reaches the midpoint between the threshold
//!    and 100% (75% by default). This settles most directory moves without the
//!    pairwise comparison.
//! 3. **Pairwise.** Every remaining deleted path is compared with every
//!    remaining added one, and pairs are made best similarity first, the same
//!    file name breaking a tie. This is quadratic, so it is skipped altogether
//!    when the change is too large ([`RenameOptions::limit`]).
//!
//! Only regular files are compared by content; symbolic links and submodules
//! are paired by the exact pass alone, and a regular file is never paired with
//! a link.
//!
//! # Similarity
//!
//! A file is cut into chunks, each ending after a line feed or after 64 bytes,
//! and its content is regarded as the *collection* of those chunks: their order
//! does not matter, how often each occurs does. The similarity is the number of
//! bytes in chunks both files have, divided by the size of the larger file.
//! In a text file (no NUL byte in the first 8000) the carriage return of a
//! CR LF line ending is left out of its chunk, so a change of line endings
//! alone still leaves two files alike.
//!
//! # Fidelity
//!
//! The rules above, down to tie-breaking and the small fixed number of
//! candidates remembered per added path, were established by observing git
//! (2.55), and pairs and percentages agree with it on randomized inputs. One
//! difference remains: git tells chunks apart by a short checksum and now and
//! then takes two different chunks for the same one, which this module does
//! not imitate. Its percentage can therefore come out slightly higher than the
//! one computed here, visibly so (a point or two) only for files of thousands
//! of distinct chunks or for binary data. The one systematic case, that git
//! ignores NUL bytes at the start of a chunk, is reproduced.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use crate::error::Result;
use crate::object::tree::FileMode;
use crate::oid::ObjectId;

/// How alike two files are, from 0 (nothing in common) to
/// [`Similarity::MAX`] (all content in common).
///
/// Kept at git's internal resolution, finer than a percentage, because pairs
/// are ranked by it; [`Similarity::percent`] is what git prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Similarity(u32);

impl Similarity {
    /// Nothing in common.
    pub const MIN: Similarity = Similarity(0);
    /// All content in common. This does not by itself mean *identical*:
    /// reordering a file's lines also scores 100%, in git too.
    pub const MAX: Similarity = Similarity(60_000);

    /// The similarity of `percent` out of 100 (larger values are capped).
    pub const fn from_percent(percent: u32) -> Self {
        let percent = if percent > 100 { 100 } else { percent };
        Similarity(percent * (Self::MAX.0 / 100))
    }

    /// The fraction `part / whole`, capped at 1; zero if `whole` is zero.
    pub const fn from_ratio(part: u64, whole: u64) -> Self {
        if whole == 0 {
            return Self::MIN;
        }
        let scaled = part as u128 * Self::MAX.0 as u128 / whole as u128;
        if scaled >= Self::MAX.0 as u128 {
            Self::MAX
        } else {
            Similarity(scaled as u32)
        }
    }

    /// The percentage git shows (`similarity index 87%`, `R087`), rounded
    /// down.
    pub const fn percent(self) -> u32 {
        self.0 / (Self::MAX.0 / 100)
    }
}

/// One side of a possible rename: a path that was deleted or added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Candidate<'a> {
    /// The path, `/`-separated raw bytes.
    pub path: &'a [u8],
    /// The file mode at that path.
    pub mode: FileMode,
    /// The id of the content (equal ids make an exact rename).
    pub id: ObjectId,
    /// Of an old path: whether it was not deleted, so that it can be copied
    /// but not renamed. Counts only with [`RenameOptions::copies`].
    pub kept: bool,
}

impl<'a> Candidate<'a> {
    /// A candidate from its three parts, not [`kept`](Self::kept).
    pub const fn new(path: &'a [u8], mode: FileMode, id: ObjectId) -> Self {
        Candidate {
            path,
            mode,
            id,
            kept: false,
        }
    }

    /// Sets [`kept`](Self::kept).
    pub const fn with_kept(mut self, kept: bool) -> Self {
        self.kept = kept;
        self
    }

    /// The last component of the path.
    fn file_name(&self) -> &'a [u8] {
        self.path.rsplit(|&b| b == b'/').next().unwrap_or(self.path)
    }

    /// Whether the content is comparable by similarity (a regular file).
    fn is_file(&self) -> bool {
        matches!(self.mode, FileMode::Regular | FileMode::Executable)
    }

    /// Whether both are the same type of entry (the executable bit aside).
    fn same_type(&self, other: &Self) -> bool {
        self.mode == other.mode || (self.is_file() && other.is_file())
    }
}

/// Which list a [`Candidate`] passed to the reader came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The older side: a deleted path.
    Deleted,
    /// The newer side: an added path.
    Added,
}

/// Settings for [`detect`]. `Default` is git's.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenameOptions {
    /// The least similarity that makes a rename (git's `-M<n>`; 50%).
    /// [`Similarity::MAX`] restricts detection to exact renames.
    pub min_similarity: Similarity,
    /// Bounds the pairwise pass (git's `diff.renameLimit`; 1000): it is
    /// skipped when there are more than `limit * limit` pairs to compare.
    /// Zero means no bound. Exact and same-file-name renames are found
    /// whatever the size of the change.
    pub limit: usize,
    /// Whether to look for copies as well (git's `-C`; off). An old path can
    /// then be in several pairs, and the `deleted` list may include paths that
    /// were not deleted at all ([`Candidate::kept`]): git adds those that were
    /// *modified*, with the old content, or with `--find-copies-harder` every
    /// path there was.
    pub copies: bool,
}

impl Default for RenameOptions {
    fn default() -> Self {
        RenameOptions {
            min_similarity: Similarity::from_percent(50),
            limit: 1000,
            copies: false,
        }
    }
}

impl RenameOptions {
    /// git's default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`min_similarity`](Self::min_similarity).
    pub fn with_min_similarity(mut self, min: Similarity) -> Self {
        self.min_similarity = min;
        self
    }

    /// Sets [`limit`](Self::limit).
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Sets [`copies`](Self::copies).
    pub fn with_copies(mut self, copies: bool) -> Self {
        self.copies = copies;
        self
    }
}

/// One detected rename, as positions in the lists given to [`detect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenamePair {
    /// Index of the old path in the `deleted` list.
    pub deleted: usize,
    /// Index of the new path in the `added` list.
    pub added: usize,
    /// How alike the two contents are.
    pub similarity: Similarity,
    /// Whether this is a copy: the old path is still there, or it is in several
    /// pairs and this is not the last one, which git regards as the rename.
    pub copy: bool,
}

/// What [`detect`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Renames {
    /// The renames, ordered by new path. Each deleted and each added path
    /// appears in at most one (a deleted one in any number, if
    /// [`RenameOptions::copies`] is set).
    pub pairs: Vec<RenamePair>,
    /// Set when the pairwise pass was skipped because of
    /// [`RenameOptions::limit`]: the limit that would have allowed it. (git's
    /// "you may want to set your diff.renameLimit variable to at least N".)
    pub limit_needed: Option<usize>,
}

/// How many deleted paths with the wanted id the exact pass looks at for one
/// with the same file name, before settling for the first.
const EXACT_CANDIDATES: usize = 100;

/// How many deleted paths the pairwise pass remembers for each added path. If
/// all of them go to better matches, the added path stays unpaired.
const PAIRWISE_CANDIDATES: usize = 4;

/// Finds the renames among `deleted` and `added` paths.
///
/// `read` returns the content of a candidate. It is called at most once for
/// each, and only for regular files the exact pass could not settle; its error
/// ends the detection. The lists may be in any order, which does not influence
/// the result: candidates are considered in path order.
///
/// With [`RenameOptions::copies`] an old path that has a new one already, or is
/// still there, is used if no other is left that is similar enough, and pass 2
/// (see the [module docs](self)) is skipped, as in git.
pub fn detect<F>(
    deleted: &[Candidate<'_>],
    added: &[Candidate<'_>],
    options: &RenameOptions,
    read: F,
) -> Result<Renames>
where
    F: FnMut(Side, &Candidate<'_>) -> Result<Vec<u8>>,
{
    let orders = [by_path(deleted), by_path(added)];
    detect_ordered(deleted, added, orders, options, Everything, read)
}

/// [`detect`] as merges need it. The candidates are considered in the order they
/// are given in, which decides between equally good pairs, and `focus` narrows
/// the search down to what matters.
#[cfg(feature = "std")] // like merges
pub(crate) fn detect_for_merge<S, F>(
    deleted: &[Candidate<'_>],
    added: &[Candidate<'_>],
    options: &RenameOptions,
    focus: S,
    read: F,
) -> Result<Renames>
where
    S: Focus,
    F: FnMut(Side, &Candidate<'_>) -> Result<Vec<u8>>,
{
    let orders = [(0..deleted.len()).collect(), (0..added.len()).collect()];
    detect_ordered(deleted, added, orders, options, focus, read)
}

/// Gets to see the pairs made so far between the passes of [`detect_for_merge`],
/// and can drop deleted paths from `left`, the positions of those not paired yet,
/// that are not worth reading files for.
pub(crate) trait Focus {
    /// After the first pass. Returns what the pairs say about where directories
    /// went; the second pass makes use of it where a file name is not unique.
    fn after_exact(&self, _pairs: &[RenamePair], _left: &mut Vec<usize>) -> Directories {
        Directories::new()
    }
    /// After the second pass.
    fn after_names(&self, _pairs: &[RenamePair], _left: &mut Vec<usize>) {}
}

/// Every path matters.
struct Everything;

impl Focus for Everything {}

/// Old directories and what they seem to have been renamed to.
pub(crate) type Directories = BTreeMap<Vec<u8>, Vec<u8>>;

/// Both of the above. `orders` lists the positions in either list in the order
/// to consider them in.
fn detect_ordered<S, F>(
    deleted: &[Candidate<'_>],
    added: &[Candidate<'_>],
    [old, new]: [Vec<usize>; 2],
    options: &RenameOptions,
    focus: S,
    mut read: F,
) -> Result<Renames>
where
    S: Focus,
    F: FnMut(Side, &Candidate<'_>) -> Result<Vec<u8>>,
{
    let mut result = Renames::default();
    if deleted.is_empty() || added.is_empty() {
        return Ok(result);
    }
    let mut state = Matcher {
        deleted,
        added,
        old,
        new,
        used: (0..deleted.len()).filter(|&d| deleted[d].kept).collect(),
        copies: options.copies,
        pairs: Vec::new(),
    };
    state.exact();
    // What `focus` drops still makes a file name ambiguous.
    let unpaired = state.old.clone();
    let directories = focus.after_exact(&state.pairs, &mut state.old);

    // Nothing can reach a threshold of 100% but the exact renames.
    if options.min_similarity < Similarity::MAX && !state.old.is_empty() && !state.new.is_empty() {
        let mut contents = Contents {
            read: &mut read,
            old: Vec::new(),
            new: Vec::new(),
        };
        contents.old.resize_with(deleted.len(), || None);
        contents.new.resize_with(added.len(), || None);

        if !options.copies {
            state.same_file_name(
                options.min_similarity,
                &unpaired,
                &directories,
                &mut contents,
            )?;
        }

        focus.after_names(&state.pairs, &mut state.old);

        let (n_old, n_new) = (state.old.len(), state.new.len());
        if options.limit != 0
            && n_old.saturating_mul(n_new) > options.limit.saturating_mul(options.limit)
        {
            result.limit_needed = Some(n_old.max(n_new));
        } else {
            state.pairwise(options.min_similarity, &mut contents)?;
        }
    }

    result.pairs = state.pairs;
    result
        .pairs
        .sort_by(|a, b| added[a.added].path.cmp(added[b.added].path));
    let mut renamed = BTreeSet::new();
    for pair in result.pairs.iter_mut().rev() {
        pair.copy = deleted[pair.deleted].kept || !renamed.insert(pair.deleted);
    }
    Ok(result)
}

/// How alike two buffers are, by the measure described in the [module
/// docs](self). Identical buffers, empty ones included, are at
/// [`Similarity::MAX`]; an empty buffer has nothing in common with any other.
pub fn similarity(old: &[u8], new: &[u8]) -> Similarity {
    if old == new {
        return Similarity::MAX;
    }
    Fingerprint::new(old).similarity(&Fingerprint::new(new))
}

/// The positions in `list`, ordered by path.
fn by_path(list: &[Candidate<'_>]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..list.len()).collect();
    order.sort_by(|&a, &b| list[a].path.cmp(list[b].path));
    order
}

/// The state of one [`detect`] run.
struct Matcher<'a> {
    deleted: &'a [Candidate<'a>],
    added: &'a [Candidate<'a>],
    /// Deleted paths that can still be paired (positions, in the order to
    /// consider them in):
    /// those that are not yet, or with `copies` all of them.
    old: Vec<usize>,
    /// Added paths not paired yet (positions, in the order to consider them in).
    new: Vec<usize>,
    /// Old paths that are in a pair already, or still there.
    used: BTreeSet<usize>,
    /// Whether deleted paths can be in more than one pair.
    copies: bool,
    /// The pairs made so far.
    pairs: Vec<RenamePair>,
}

/// A possible pair in the pairwise pass.
#[derive(Clone, Copy)]
struct Scored {
    /// Similarity first, then whether the file names agree.
    rank: (Similarity, bool),
    deleted: usize,
    added: usize,
}

impl Matcher<'_> {
    /// Records pairs and drops their members from the unpaired lists.
    fn accept(&mut self, pairs: Vec<RenamePair>) {
        self.used.extend(pairs.iter().map(|p| p.deleted));
        let new: BTreeSet<usize> = pairs.iter().map(|p| p.added).collect();
        if !self.copies {
            self.old.retain(|i| !self.used.contains(i));
        }
        self.new.retain(|i| !new.contains(i));
        self.pairs.extend(pairs);
    }

    /// Pass 1: equal ids.
    fn exact(&mut self) {
        // Per id, the unpaired deleted paths as ranks in path order. An
        // ordered set keeps both "the first few" and removal cheap even when
        // a change moves thousands of identical (say, empty) files.
        let mut same_id: BTreeMap<ObjectId, BTreeSet<usize>> = BTreeMap::new();
        for (rank, &d) in self.old.iter().enumerate() {
            same_id.entry(self.deleted[d].id).or_default().insert(rank);
        }
        let mut pairs = Vec::new();
        // The old paths used; only with `copies` do they stay eligible.
        let mut taken = self.used.clone();
        for &a in &self.new {
            let new = &self.added[a];
            let Some(ranks) = same_id.get_mut(&new.id) else {
                continue;
            };
            // The first of those with the most points: one for the same file
            // name, one for making a rename.
            let mut chosen: Option<(u8, usize)> = None;
            for &rank in ranks.iter().take(EXACT_CANDIDATES) {
                let old = &self.deleted[self.old[rank]];
                if !old.same_type(new) {
                    continue;
                }
                let points = u8::from(old.file_name() == new.file_name())
                    + u8::from(!taken.contains(&self.old[rank]));
                if chosen.is_none_or(|(most, _)| points > most) {
                    chosen = Some((points, rank));
                }
                if points == 2 {
                    break;
                }
            }
            if let Some((_, rank)) = chosen {
                if self.copies {
                    taken.insert(self.old[rank]);
                } else {
                    ranks.remove(&rank);
                }
                pairs.push(RenamePair {
                    deleted: self.old[rank],
                    added: a,
                    similarity: Similarity::MAX,
                    copy: false,
                });
            }
        }
        self.accept(pairs);
    }

    /// Pass 2: file names that occur once on either side.
    /// Unique among all `unpaired` deleted paths, that is, considered or not.
    /// Where a name is repeated, `directories` may tell which one to compare with.
    fn same_file_name<F>(
        &mut self,
        min: Similarity,
        unpaired: &[usize],
        directories: &Directories,
        contents: &mut Contents<'_, F>,
    ) -> Result<()>
    where
        F: FnMut(Side, &Candidate<'_>) -> Result<Vec<u8>>,
    {
        /// Maps each file name to its position, or `None` if it is repeated.
        fn unique<'a>(
            list: &[Candidate<'a>],
            positions: &[usize],
        ) -> BTreeMap<&'a [u8], Option<usize>> {
            let mut names = BTreeMap::new();
            for &i in positions {
                names
                    .entry(list[i].file_name())
                    .and_modify(|seen| *seen = None)
                    .or_insert(Some(i));
            }
            names
        }
        let old_names = unique(self.deleted, unpaired);
        let new_names = unique(self.added, &self.new);
        let wanted = Similarity((min.0 + Similarity::MAX.0) / 2);
        let mut pairs = Vec::new();
        let mut taken = BTreeSet::new();
        for &d in &self.old {
            let name = self.deleted[d].file_name();
            let a = match (old_names.get(name), new_names.get(name)) {
                (Some(Some(_)), Some(&Some(a))) => Some(a),
                (_, Some(_)) => self.in_new_directory(d, directories),
                _ => None,
            };
            let Some(a) = a.filter(|a| !taken.contains(a)) else {
                continue;
            };
            let similarity = contents.compare(self.deleted, d, self.added, a, min)?;
            if similarity >= wanted {
                taken.insert(a);
                pairs.push(RenamePair {
                    deleted: d,
                    added: a,
                    similarity,
                    copy: false,
                });
            }
        }
        self.accept(pairs);
        Ok(())
    }

    /// The unpaired added path where the deleted path `d` would be if it had moved
    /// along with its directory.
    fn in_new_directory(&self, d: usize, directories: &Directories) -> Option<usize> {
        let path = self.deleted[d].path;
        let name = self.deleted[d].file_name();
        let dir = path[..path.len() - name.len()].strip_suffix(b"/")?;
        // (Not for directories that dissolved into the root, says git.)
        let mut wanted = directories.get(dir).filter(|d| !d.is_empty())?.clone();
        wanted.push(b'/');
        wanted.extend_from_slice(name);
        self.new
            .iter()
            .copied()
            .find(|&a| self.added[a].path == wanted)
    }

    /// Pass 3: everything against everything.
    fn pairwise<F>(&mut self, min: Similarity, contents: &mut Contents<'_, F>) -> Result<()>
    where
        F: FnMut(Side, &Candidate<'_>) -> Result<Vec<u8>>,
    {
        let mut scored: Vec<Scored> = Vec::new();
        for &a in &self.new {
            // The best few deleted paths for this added one. Once the slots
            // are full a better candidate takes the place of the (first)
            // worst. The slot order decides ties below, so it matters that
            // hopeless candidates occupy slots as well, as they do in git.
            let mut best: Vec<Scored> = Vec::with_capacity(PAIRWISE_CANDIDATES);
            for &d in &self.old {
                let candidate = Scored {
                    rank: (
                        contents.compare(self.deleted, d, self.added, a, min)?,
                        self.deleted[d].file_name() == self.added[a].file_name(),
                    ),
                    deleted: d,
                    added: a,
                };
                if best.len() < PAIRWISE_CANDIDATES {
                    best.push(candidate);
                } else if let Some(worst) = best.iter_mut().min_by_key(|s| s.rank)
                    && candidate.rank > worst.rank
                {
                    *worst = candidate;
                }
            }
            contents.new[a] = None; // compared with everything: done with it
            scored.extend(
                best.into_iter()
                    .filter(|s| s.rank.0 >= min && s.rank.0 > Similarity::MIN),
            );
        }

        // Best first; the sort is stable, so ties go by added path, then slot.
        scored.sort_by_key(|s| core::cmp::Reverse(s.rank));
        let mut used_old = self.used.clone();
        let mut used_new = BTreeSet::new();
        let mut pairs = Vec::new();
        // Copies get what renames leave.
        for again in [false, true] {
            if again && !self.copies {
                break;
            }
            for s in &scored {
                if used_new.contains(&s.added) || (!again && used_old.contains(&s.deleted)) {
                    continue;
                }
                used_old.insert(s.deleted);
                used_new.insert(s.added);
                pairs.push(RenamePair {
                    deleted: s.deleted,
                    added: s.added,
                    similarity: s.rank.0,
                    copy: false,
                });
            }
        }
        self.accept(pairs);
        Ok(())
    }
}

/// The fingerprints of the candidates' contents, read on first use.
struct Contents<'r, F> {
    read: &'r mut F,
    old: Vec<Option<Fingerprint>>,
    new: Vec<Option<Fingerprint>>,
}

impl<F> Contents<'_, F>
where
    F: FnMut(Side, &Candidate<'_>) -> Result<Vec<u8>>,
{
    /// The similarity of `deleted[d]` and `added[a]`; zero when either is not
    /// a regular file, or when their sizes alone rule out reaching `min` (git
    /// does not compute those either, which shows in how ties are broken).
    fn compare(
        &mut self,
        deleted: &[Candidate<'_>],
        d: usize,
        added: &[Candidate<'_>],
        a: usize,
        min: Similarity,
    ) -> Result<Similarity> {
        if !deleted[d].is_file() || !added[a].is_file() {
            return Ok(Similarity::MIN);
        }
        let old = match &mut self.old[d] {
            Some(f) => f,
            slot => slot.insert(Fingerprint::new(&(self.read)(Side::Deleted, &deleted[d])?)),
        };
        let new = match &mut self.new[a] {
            Some(f) => f,
            slot => slot.insert(Fingerprint::new(&(self.read)(Side::Added, &added[a])?)),
        };
        let (small, large) = (old.size.min(new.size), old.size.max(new.size));
        if u128::from(small) * u128::from(Similarity::MAX.0) < u128::from(large) * u128::from(min.0)
        {
            return Ok(Similarity::MIN);
        }
        Ok(old.similarity(new))
    }
}

/// A file reduced to what similarity needs: its size, and how many bytes each
/// distinct chunk accounts for.
struct Fingerprint {
    size: u64,
    /// `(chunk hash, bytes in chunks with that hash)`, sorted by hash.
    chunks: Vec<(u64, u64)>,
}

/// The longest chunk; a longer line is cut into pieces of this size.
const CHUNK_MAX: usize = 64;

/// How far into a file a NUL byte makes it binary.
const BINARY_PROBE: usize = 8000;

impl Fingerprint {
    fn new(data: &[u8]) -> Self {
        // FNV-1a, 64 bits: plenty to keep a file's chunks apart.
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;

        let text = !data[..data.len().min(BINARY_PROBE)].contains(&0);
        let mut chunks: Vec<(u64, u64)> = Vec::new();
        let (mut hash, mut len) = (OFFSET, 0usize);
        for (i, &b) in data.iter().enumerate() {
            if text && b == b'\r' && data.get(i + 1) == Some(&b'\n') {
                continue;
            }
            len += 1;
            // Leading NULs count towards the length but not the identity.
            if b != 0 || hash != OFFSET {
                hash = (hash ^ u64::from(b)).wrapping_mul(PRIME);
            }
            if b == b'\n' || len == CHUNK_MAX {
                chunks.push((hash, len as u64));
                (hash, len) = (OFFSET, 0);
            }
        }
        if len > 0 {
            chunks.push((hash, len as u64));
        }
        chunks.sort_unstable();
        chunks.dedup_by(|next, kept| {
            let same = next.0 == kept.0;
            if same {
                kept.1 += next.1;
            }
            same
        });
        chunks.shrink_to_fit();
        Fingerprint {
            size: data.len() as u64,
            chunks,
        }
    }

    /// The bytes both have in common, relative to the larger size.
    fn similarity(&self, other: &Self) -> Similarity {
        let (mut a, mut b) = (
            self.chunks.iter().peekable(),
            other.chunks.iter().peekable(),
        );
        let mut common = 0u64;
        while let (Some(&&(ha, na)), Some(&&(hb, nb))) = (a.peek(), b.peek()) {
            if ha <= hb {
                a.next();
            }
            if hb <= ha {
                b.next();
            }
            if ha == hb {
                common += na.min(nb);
            }
        }
        Similarity::from_ratio(common, self.size.max(other.size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_object;
    use crate::object::ObjectType;
    use crate::oid::HashAlgo;
    use alloc::format;
    use alloc::string::String;
    use alloc::vec;

    /// `n` numbered lines starting at `from`.
    fn lines(from: usize, to: usize) -> Vec<u8> {
        (from..to)
            .map(|i| format!("line {i:05}\n"))
            .collect::<String>()
            .into_bytes()
    }

    type File<'a> = (&'a str, FileMode, Vec<u8>);

    /// Runs [`detect`] and returns `(old, new, percent)` triples and the
    /// needed limit, checking that nothing is read twice.
    fn run(
        old: &[File<'_>],
        new: &[File<'_>],
        options: &RenameOptions,
    ) -> (Vec<(String, String, u32)>, Option<usize>) {
        fn side<'a>(files: &'a [File<'a>]) -> Vec<Candidate<'a>> {
            files
                .iter()
                .map(|(p, m, c)| {
                    let id = hash_object(HashAlgo::Sha1, ObjectType::Blob, c);
                    Candidate::new(p.as_bytes(), *m, id)
                })
                .collect()
        }
        let (deleted, added) = (side(old), side(new));
        let mut seen = BTreeSet::new();
        let found = detect(&deleted, &added, options, |s, c| {
            let files = if s == Side::Deleted { old } else { new };
            assert!(seen.insert((s == Side::Deleted, c.path.to_vec())));
            let file = files.iter().find(|f| f.0.as_bytes() == c.path);
            Ok(file.unwrap().2.clone())
        })
        .unwrap();
        let name = |f: &File<'_>| String::from(f.0);
        let pairs = found
            .pairs
            .iter()
            .map(|p| {
                (
                    name(&old[p.deleted]),
                    name(&new[p.added]),
                    p.similarity.percent(),
                )
            })
            .collect();
        (pairs, found.limit_needed)
    }

    fn file<'a>(path: &'a str, content: &[u8]) -> File<'a> {
        (path, FileMode::Regular, content.to_vec())
    }

    fn pairs(old: &[File<'_>], new: &[File<'_>]) -> Vec<(String, String, u32)> {
        run(old, new, &RenameOptions::new()).0
    }

    fn triple(old: &str, new: &str, percent: u32) -> (String, String, u32) {
        (old.into(), new.into(), percent)
    }

    /// Each expected value is what `git diff-tree -M1%` (2.55) prints.
    #[test]
    fn similarity_matches_git() {
        let ten = lines(0, 10);
        let crlf = |b: &[u8]| {
            String::from_utf8(b.to_vec())
                .unwrap()
                .replace('\n', "\r\n")
                .into_bytes()
        };
        let pct = |a: &[u8], b: &[u8]| similarity(a, b).percent();
        assert_eq!(pct(&ten, &ten), 100);
        assert_eq!(pct(&ten, &lines(0, 5)), 50);
        assert_eq!(pct(&lines(0, 3), &lines(0, 2)), 66);
        // Order does not matter, multiplicity does.
        let mut reversed: Vec<&[u8]> = ten.split_inclusive(|&b| b == b'\n').collect();
        reversed.reverse();
        assert_eq!(pct(&ten, &reversed.concat()), 100);
        assert_eq!(pct(b"xxxxxxxxx\nl00000\n", &b"xxxxxxxxx\n".repeat(5)), 20);
        // CR LF against LF in a text file, and in a binary one.
        let seven: Vec<u8> = (0..10)
            .flat_map(|i| format!("l{i:05}\n").into_bytes())
            .collect();
        assert_eq!(pct(&seven, &crlf(&seven)), 87);
        assert_eq!(pct(&crlf(&seven), &crlf(&seven[..35])), 43);
        let bin = |b: &[u8]| [b, b"\0\n"].concat();
        assert_eq!(pct(&bin(&seven), &bin(&crlf(&seven))), 2);
        // The last, unterminated line differs from a terminated one.
        assert_eq!(pct(&seven[..28], &seven[..27]), 75);
        // NULs at the start of a chunk do not tell it apart.
        assert_eq!(
            pct(
                b"\0abcdefgh\nzzzz\nzzzz\nzzzz\n",
                b"abcdefgh\nzzzz\nzzzz\nzzzz\n"
            ),
            96
        );
        // Long lines are compared in pieces of 64 bytes.
        let long: Vec<u8> = (0..640u32).map(|i| b'a' + (i * i % 23) as u8).collect();
        assert_eq!(pct(&long, &[&long[..64], &long].concat()), 90);
        assert_eq!(pct(b"", b""), 100);
        assert_eq!(pct(b"x\n", b""), 0);
    }

    #[test]
    fn exact_renames_prefer_the_file_name_then_path_order() {
        let x = &lines(0, 20)[..];
        assert_eq!(
            pairs(&[file("b", x), file("a", x)], &[file("z", x)]),
            [triple("a", "z", 100)]
        );
        assert_eq!(
            pairs(&[file("a/f", x), file("b/z", x)], &[file("c/z", x)]),
            [triple("b/z", "c/z", 100)]
        );
        // Added paths choose in path order, so `e/a` takes `d/x` first.
        assert_eq!(
            pairs(
                &[file("d/x", x), file("d/z", x)],
                &[file("e/a", x), file("e/x", x)]
            ),
            [triple("d/x", "e/a", 100), triple("d/z", "e/x", 100)]
        );
        assert_eq!(
            pairs(&[file("a", b"")], &[file("b", b"")]),
            [triple("a", "b", 100)]
        );
    }

    #[test]
    fn types_do_not_mix_and_links_are_exact_only() {
        let (x, y) = (lines(0, 20), lines(0, 19));
        let link = |p, c: &[u8]| (p, FileMode::Symlink, c.to_vec());
        assert!(pairs(&[link("a", &x)], &[file("z", &x)]).is_empty());
        assert!(pairs(&[link("a", &x)], &[link("z", &y)]).is_empty());
        assert_eq!(
            pairs(&[link("a", &x)], &[link("z", &x)]),
            [triple("a", "z", 100)]
        );
        // The executable bit is not a type.
        assert_eq!(
            pairs(&[file("a", &x)], &[("z", FileMode::Executable, y)]),
            [triple("a", "z", 95)]
        );
    }

    #[test]
    fn threshold() {
        let s = lines(0, 100);
        assert!(pairs(&[file("a", &s)], &[file("b", &lines(0, 49))]).is_empty());
        assert_eq!(
            pairs(&[file("a", &s)], &[file("b", &lines(0, 50))]),
            [triple("a", "b", 50)]
        );
        // At 100% only exact renames are left.
        let exact = RenameOptions::new().with_min_similarity(Similarity::MAX);
        assert!(
            run(&[file("a", &s)], &[file("b", &lines(0, 99))], &exact)
                .0
                .is_empty()
        );
        assert_eq!(run(&[file("a", &s)], &[file("b", &s)], &exact).0.len(), 1);
    }

    /// A moved file that kept its name wins over a better match, but only
    /// from 75% on (gitdiffcore(7): "a bit higher threshold").
    #[test]
    fn same_file_name_comes_first() {
        let old = [file("d/f.txt", &lines(0, 100))];
        let new = |n| {
            [
                file("e/f.txt", &lines(0, n)),
                file("e/g.txt", &lines(0, 90)),
            ]
        };
        assert_eq!(pairs(&old, &new(75)), [triple("d/f.txt", "e/f.txt", 75)]);
        assert_eq!(pairs(&old, &new(74)), [triple("d/f.txt", "e/g.txt", 90)]);
        // A name that is not unique does not qualify.
        let twice = [old[0].clone(), file("k/f.txt", &lines(500, 600))];
        assert_eq!(pairs(&twice, &new(80)), [triple("d/f.txt", "e/g.txt", 90)]);
    }

    #[test]
    fn pairwise_ties_and_candidate_slots() {
        let s = lines(0, 100);
        assert_eq!(
            pairs(
                &[file("a", &s), file("b", &s)],
                &[file("y", &lines(0, 90)), file("z", &lines(5, 95))]
            ),
            [triple("a", "y", 90), triple("b", "z", 90)]
        );
        // `zz` resembles s0..s3 most, but all of those go to better matches;
        // the fifth-best, `t`, is no longer remembered.
        for (n, found) in [(3, true), (4, false)] {
            let names: Vec<(String, String)> =
                (0..n).map(|i| (format!("s{i}"), format!("d{i}"))).collect();
            let body = |i: usize| [lines(0, 100), lines(1000 + 100 * i, 1020 + 99 * i)].concat();
            let mut old: Vec<File<'_>> = Vec::new();
            let mut new: Vec<File<'_>> = Vec::new();
            for (i, (o, d)) in names.iter().enumerate() {
                old.push(file(o, &body(i)));
                new.push(file(d, &[&body(i)[..], b"x\n"].concat()));
            }
            old.push(file("t", &lines(0, 60)));
            new.push(file("zz", &lines(0, 100)));
            let got = pairs(&old, &new);
            assert_eq!(got.contains(&triple("t", "zz", 60)), found, "{n}: {got:?}");
        }
    }

    #[test]
    fn limit_skips_only_the_pairwise_pass() {
        let old: Vec<File<'_>> = ["d/a", "d/b", "d/c", "d/x"]
            .iter()
            .enumerate()
            .map(|(i, p)| file(p, &lines(100 * i, 100 * i + 50)))
            .collect();
        let new = vec![
            file("e/a", &lines(0, 45)),
            file("e/p", &lines(100, 145)),
            file("e/q", &lines(200, 245)),
            file("e/r", &lines(300, 350)),
        ];
        let limit = |n| run(&old, &new, &RenameOptions::new().with_limit(n));
        let certain = [triple("d/a", "e/a", 90), triple("d/x", "e/r", 100)];
        assert_eq!(limit(1), (certain.to_vec(), Some(2)));
        for n in [0, 2] {
            let (pairs, needed) = limit(n);
            assert_eq!((pairs.len(), needed), (4, None));
        }
    }

    /// Each expected value is what `git diff-tree -C` (2.55) shows.
    #[test]
    fn copies() {
        fn find<'a>(
            old: &[(&'a str, &[u8], bool)],
            new: &[(&'a str, &[u8])],
        ) -> Vec<(&'a str, &'a str, bool)> {
            let options = RenameOptions::new().with_copies(true);
            let id = |b: &[u8]| hash_object(HashAlgo::Sha1, ObjectType::Blob, b);
            let olds: Vec<_> = old
                .iter()
                .map(|(p, c, kept)| {
                    Candidate::new(p.as_bytes(), FileMode::Regular, id(c)).with_kept(*kept)
                })
                .collect();
            let news: Vec<_> = new
                .iter()
                .map(|(p, c)| Candidate::new(p.as_bytes(), FileMode::Regular, id(c)))
                .collect();
            let content = |side, c: &Candidate<'_>| {
                let found = if side == Side::Deleted {
                    old.iter().find(|f| f.0.as_bytes() == c.path).map(|f| f.1)
                } else {
                    new.iter().find(|f| f.0.as_bytes() == c.path).map(|f| f.1)
                };
                Ok(found.unwrap().to_vec())
            };
            detect(&olds, &news, &options, content)
                .unwrap()
                .pairs
                .iter()
                .map(|p| (old[p.deleted].0, new[p.added].0, p.copy))
                .collect()
        }
        let (x, y, z) = (&lines(0, 20)[..], &lines(0, 19)[..], &lines(1, 20)[..]);
        // A deleted path is renamed to the last of its new paths.
        assert_eq!(
            find(&[("a", x, false)], &[("b", x), ("c", y), ("d", x)]),
            [("a", "b", true), ("a", "c", true), ("a", "d", false)]
        );
        // One that is still there is only copied, and only if there is no
        // deleted one that will do.
        assert_eq!(
            find(&[("a", x, true)], &[("b", x), ("c", y)]),
            [("a", "b", true), ("a", "c", true)]
        );
        assert_eq!(
            find(&[("a", y, true), ("b", z, false)], &[("c", x)]),
            [("b", "c", false)]
        );
        assert_eq!(
            find(&[("a", x, true), ("b", x, false)], &[("c", x)]),
            [("b", "c", false)]
        );
    }

    #[test]
    fn read_errors_are_reported() {
        let id = |b: &[u8]| hash_object(HashAlgo::Sha1, ObjectType::Blob, b);
        let old = [Candidate::new(b"a", FileMode::Regular, id(b"1"))];
        let new = [Candidate::new(b"b", FileMode::Regular, id(b"2"))];
        let err = crate::Error::Io("gone".into());
        let got = detect(&old, &new, &RenameOptions::new(), |_, _| Err(err.clone()));
        assert_eq!(got, Err(err));
    }
}
