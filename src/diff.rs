//! Textual line diffs (unified format).
//!
//! Given two byte buffers, [`unified_bytes`] produces a `git diff`-style
//! unified diff: a set of deleted and inserted lines, grouped into `@@ … @@`
//! hunks with surrounding context. [`hunks`] is the same without the file
//! header and with more settings, and [`count_changes`] only counts. This is
//! the engine behind `git diff` for file contents; it is `no_std` (operates on
//! byte slices) and makes no assumption that the input is UTF-8: every line
//! comes out with exactly the bytes it went in with.
//!
//! [`combined`] compares one buffer with several older versions of it at once
//! and produces the `@@@ … @@@` hunks git shows for merge commits
//! (`git show`, `git diff --cc`).
//!
//! # Which diff
//!
//! Two files usually have many equally short diffs, and people (and scripts)
//! expect the one git shows. The comparison therefore goes through the same
//! stages as git's, each of which was matched to git (2.55) by observing its
//! output:
//!
//! 1. **Frequent lines.** Lines the other file does not have at all are
//!    certain to be changed and are set aside. So is a line that is very
//!    common in the other file (a lone `}`, say) when nearly everything around
//!    it is set aside: matching it would only cut a rewritten passage into
//!    confetti (`candidates`).
//! 2. **Search.** The rest is compared with the linear-space variant of
//!    E. W. Myers' algorithm ("An O(ND) Difference Algorithm and Its
//!    Variations", 1986): find a point in the middle of a shortest edit script
//!    by searching from both ends, then do the same on either side of it. It
//!    needs time proportional to the size of the files times that of the
//!    difference, and next to no memory beyond the lines themselves. When the
//!    ends do not meet within a set number of edits, the search settles for
//!    the point that got furthest, which keeps the time in check for large
//!    files with little in common (`split_point`).
//! 3. **Sliding.** A block of inserted or deleted lines can often be moved up
//!    or down without changing what the diff means (is it this `}` that is
//!    new, or the one before?). Blocks are moved to line up with a change on
//!    the other side if there is one, and otherwise to where the indentation
//!    suggests a natural boundary: git's "indent heuristic" (`slide`).
//!
//! With [`HunkOptions::minimal`] (`git diff --minimal`) the shortcuts of the
//! first two stages are off and the result is a shortest possible diff.
//!
//! The result agrees with git's on every pair tried, random or taken from real
//! histories, up to about 32,000 lines per file. In larger files git gives up
//! on parts of the search by rules that are not imitated here, so a hunk there
//! can differ now and then (still a correct diff, and usually a shorter one).

use alloc::borrow::Cow;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// One line-level edit operation in a diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// A line present in both sides (carried through).
    Equal,
    /// A line only in the old side.
    Delete,
    /// A line only in the new side.
    Insert,
}

/// Splits a buffer into lines, each *including* its trailing `\n` (the last line
/// has none if the input did not end in a newline).
fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' {
            lines.push(&data[start..=i]);
            start = i + 1;
        }
    }
    if start < data.len() {
        lines.push(&data[start..]);
    }
    lines
}

// ---------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------

mod patience;

/// How to align lines before grouping changes into hunks or merge regions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Algorithm {
    /// Linear-space Myers search with shortcuts for large differences.
    #[default]
    Myers,
    /// Myers without the shortcuts.
    Minimal,
    /// Prefer lines unique on both sides.
    Patience,
    /// Prefer runs containing uncommon lines.
    Histogram,
}

impl Algorithm {
    /// Parse a Git diff algorithm name.
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "myers" | "default" => Self::Myers,
            "minimal" => Self::Minimal,
            "histogram" => Self::Histogram,
            "patience" => Self::Patience,
            _ => return None,
        })
    }
}

/// Whitespace to disregard when aligning lines. The original bytes are
/// retained for output and indentation heuristics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Whitespace {
    /// Compare every byte.
    #[default]
    Exact,
    /// Ignore carriage returns at line endings.
    CrAtEol,
    /// Ignore trailing whitespace.
    AtEol,
    /// Treat runs of whitespace as a single space and ignore trailing space.
    Change,
    /// Disregard all whitespace.
    All,
}

impl Whitespace {
    fn key(self, line: &[u8]) -> Cow<'_, [u8]> {
        match self {
            Self::Exact => Cow::Borrowed(line),
            Self::CrAtEol => Cow::Borrowed(
                line.strip_suffix(b"\r\n")
                    .or_else(|| line.strip_suffix(b"\n"))
                    .unwrap_or(line),
            ),
            Self::AtEol => Cow::Borrowed(line.trim_ascii_end()),
            Self::Change | Self::All => {
                let line = line.trim_ascii_end();
                let Some(first) = line.iter().position(u8::is_ascii_whitespace) else {
                    return Cow::Borrowed(line);
                };
                let mut key = Vec::with_capacity(line.len());
                key.extend(&line[..first]);
                let mut space = false;
                for &c in &line[first..] {
                    if c.is_ascii_whitespace() {
                        space = self == Self::Change;
                    } else {
                        if space {
                            key.push(b' ');
                        }
                        key.push(c);
                        space = false;
                    }
                }
                Cow::Owned(key)
            }
        }
    }
}

/// How [`compare`] goes about it (see the [module docs](self)).
#[derive(Clone, Copy)]
struct Method {
    whitespace: Whitespace,
    algorithm: Algorithm,
    /// Whether to do without the shortcuts that can make a diff longer.
    minimal: bool,
    /// Whether to place blocks by indentation, rather than as low as possible.
    indent: bool,
}

/// Which lines differ: one flag per line of the old and of the new side. The
/// lines not flagged are the same on both sides, in the same order.
struct Changed {
    old: Vec<bool>,
    new: Vec<bool>,
}

/// A run of changed lines: `old_len` lines at `old` were replaced by `new_len`
/// lines at `new` (0-based). At least one of the lengths is not zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Change {
    old: usize,
    old_len: usize,
    new: usize,
    new_len: usize,
}

/// The runs of changed lines, in order, given the flags of both sides.
fn runs(old: &[bool], new: &[bool]) -> Vec<Change> {
    let run = |flags: &[bool], from: usize| {
        flags[from.min(flags.len())..]
            .iter()
            .take_while(|&&c| c)
            .count()
    };
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        let (old_len, new_len) = (run(old, i), run(new, j));
        if old_len + new_len > 0 {
            out.push(Change {
                old: i,
                old_len,
                new: j,
                new_len,
            });
        }
        // Past the run and the common line that ends it, if any.
        i += old_len + 1;
        j += new_len + 1;
    }
    out
}

/// Finds the lines that differ between `old` and `new`.
fn compare(old: &[&[u8]], new: &[&[u8]], method: Method) -> Changed {
    // From here on lines are numbers, equal for equal lines, which are cheap
    // to compare.
    let mut numbers = BTreeMap::new();
    let mut intern = |line| {
        let next = numbers.len() as u32;
        *numbers.entry(method.whitespace.key(line)).or_insert(next)
    };
    let a: Vec<u32> = old.iter().map(|&line| intern(line)).collect();
    // The same line at the same position is common, even for changed files.
    // Reuse its ID without normalizing or looking it up a second time.
    let b: Vec<u32> = new
        .iter()
        .enumerate()
        .map(|(i, &line)| {
            if old.get(i) == Some(&line) {
                a[i]
            } else {
                intern(line)
            }
        })
        .collect();
    let distinct = numbers.len();
    drop(numbers);

    let mut changed = Changed {
        old: vec![false; a.len()],
        new: vec![false; b.len()],
    };
    match method.algorithm {
        Algorithm::Patience => patience::mark_changes(&a, &b, &mut changed.old, &mut changed.new),
        Algorithm::Histogram => three_way::mark_changes(&a, &b, &mut changed.old, &mut changed.new),
        Algorithm::Myers | Algorithm::Minimal => {
            let start = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
            let end = (a[start..].iter().rev())
                .zip(b[start..].iter().rev())
                .take_while(|(x, y)| x == y)
                .count();
            let (a_mid, b_mid) = (start..a.len() - end, start..b.len() - end);
            if !a_mid.is_empty() && !b_mid.is_empty() {
                let count = |ids: &[u32]| {
                    let mut counts = vec![0usize; distinct];
                    ids.iter().for_each(|&id| counts[id as usize] += 1);
                    counts
                };
                let (in_a, in_b) = (count(&a), count(&b));
                let a_at = candidates(&a, a_mid, &in_b, method.minimal, &mut changed.old);
                let b_at = candidates(&b, b_mid, &in_a, method.minimal, &mut changed.new);
                let a_ids: Vec<u32> = a_at.iter().map(|&i| a[i]).collect();
                let b_ids: Vec<u32> = b_at.iter().map(|&i| b[i]).collect();
                let found = search(&a_ids, &b_ids, method.minimal);
                for (at, flag) in a_at.iter().zip(found.old) {
                    changed.old[*at] = flag;
                }
                for (at, flag) in b_at.iter().zip(found.new) {
                    changed.new[*at] = flag;
                }
            } else {
                changed.old[a_mid].fill(true);
                changed.new[b_mid].fill(true);
            }
        }
    }
    let text = |lines| method.indent.then_some(lines);
    slide(text(old), &a, &mut changed.old, &changed.new);
    slide(text(new), &b, &mut changed.new, &changed.old);
    changed
}

/// The least power of two whose square exceeds `n`.
fn root_above(n: usize) -> usize {
    1 << (n.checked_ilog2().map_or(0, |bits| bits / 2 + 1))
}

/// How many lines on either side [`candidates`] looks at to judge a frequent
/// line.
const NEIGHBOURS: usize = 100;

/// The positions in `range` of one side's lines that take part in the search;
/// the others are flagged in `changed`.
///
/// `ids` are all lines of this side, and `in_other` how often each distinct
/// line occurs in the whole other side. Left out are:
///
/// - lines the other side does not have, which cannot be matched;
/// - unless `minimal`, *frequent* lines among those. A line is frequent if the
///   other side has it at least about √n times (n being the number of lines on
///   this side; exactly, the power of two above that, but at most 1024). It is
///   left out if, among the lines around it up to the nearest one that is
///   neither frequent nor unmatched, there are unmatched lines both before and
///   after it, and more than three for every frequent one. The line itself
///   counts as one of the frequent lines before it, and after it.
///
/// The numbers were found by feeding git files made up for the purpose.
fn candidates(
    ids: &[u32],
    range: core::ops::Range<usize>,
    in_other: &[usize],
    minimal: bool,
    changed: &mut [bool],
) -> Vec<usize> {
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Matchable,
        Frequent,
        Unmatched,
    }
    let frequent = root_above(ids.len()).min(1024);
    let kinds: Vec<Kind> = ids[range.clone()]
        .iter()
        .map(|&id| match in_other[id as usize] {
            0 => Kind::Unmatched,
            n if !minimal && n >= frequent => Kind::Frequent,
            _ => Kind::Matchable,
        })
        .collect();
    /// Counts `(unmatched, frequent)` lines up to the first matchable one.
    fn around<'k>(kinds: impl Iterator<Item = &'k Kind>) -> (usize, usize) {
        let mut counts = (0, 0);
        for kind in kinds.take(NEIGHBOURS) {
            match kind {
                Kind::Matchable => break,
                Kind::Frequent => counts.1 += 1,
                Kind::Unmatched => counts.0 += 1,
            }
        }
        counts
    }
    let mut kept = Vec::new();
    for (i, kind) in kinds.iter().enumerate() {
        let leave_out = match kind {
            Kind::Matchable => false,
            Kind::Unmatched => true,
            Kind::Frequent => {
                let before = around(kinds[..i].iter().rev());
                let after = around(kinds[i + 1..].iter());
                before.0 > 0 && after.0 > 0 && before.0 + after.0 > 3 * (before.1 + 1 + after.1 + 1)
            }
        };
        if leave_out {
            changed[range.start + i] = true;
        } else {
            kept.push(range.start + i);
        }
    }
    kept
}

/// Finds the lines that differ, by splitting the problem in two at a point an
/// optimal edit script passes through until nothing is left to decide.
fn search(old: &[u32], new: &[u32], minimal: bool) -> Changed {
    let mut changed = Changed {
        old: vec![false; old.len()],
        new: vec![false; new.len()],
    };
    let total = old.len() + new.len();
    // The number of edits, from either end, after which to stop looking for
    // the best point. The smaller value is git's; for large files, where git
    // has further rules, a more patient search comes closer to its result.
    let limit = if minimal {
        usize::MAX
    } else if total < 1 << 16 {
        256
    } else {
        1024
    };
    let mut ends = (Frontier::default(), Frontier::default());
    // A stack instead of recursion: the parts can be very uneven.
    let mut todo = vec![(0..old.len(), 0..new.len())];
    while let Some((mut a, mut b)) = todo.pop() {
        while !a.is_empty() && !b.is_empty() && old[a.start] == new[b.start] {
            a.start += 1;
            b.start += 1;
        }
        while !a.is_empty() && !b.is_empty() && old[a.end - 1] == new[b.end - 1] {
            a.end -= 1;
            b.end -= 1;
        }
        if a.is_empty() || b.is_empty() {
            changed.old[a].fill(true);
            changed.new[b].fill(true);
            continue;
        }
        let (x, y) = split_point(&old[a.clone()], &new[b.clone()], limit, &mut ends);
        debug_assert!(x + y > 0 && x + y < a.len() + b.len());
        let (x, y) = (a.start + x, b.start + y);
        todo.push((a.start..x, b.start..y));
        todo.push((x..a.end, y..b.end));
    }
    changed
}

/// How far a search has come from one corner of the edit graph with a given
/// number of edits.
///
/// A point `(x, y)` of the graph means that `x` old and `y` new lines are dealt
/// with. All points with the same `x - y` form a *diagonal*; matching lines
/// move along it for free, an edit changes to a neighbouring one. So one `x`
/// per diagonal, the furthest reached, says it all.
#[derive(Default)]
struct Frontier {
    /// The furthest `x` on the diagonals from `first` on.
    reached: Vec<isize>,
    /// The diagonal `reached` starts with.
    first: isize,
    /// The outermost diagonals of the current round. A round covers every
    /// other diagonal between them: an edit always changes the diagonal.
    low: isize,
    high: isize,
    /// The `x` of a diagonal that was not reached.
    unreached: isize,
}

impl Frontier {
    /// Starts at `x` on `diagonal`, for a search of at most `edits` edits.
    fn start(&mut self, diagonal: isize, x: isize, edits: usize, unreached: isize) {
        self.first = diagonal - edits as isize - 1;
        // No need to clear it: `widen` prepares each diagonal it comes to.
        self.reached.resize(2 * edits + 3, 0);
        (self.low, self.high) = (diagonal, diagonal);
        self.unreached = unreached;
        self.set(diagonal, x);
    }

    fn get(&self, diagonal: isize) -> isize {
        self.reached[(diagonal - self.first) as usize]
    }

    fn set(&mut self, diagonal: isize, x: isize) {
        self.reached[(diagonal - self.first) as usize] = x;
    }

    /// Moves on to the diagonals of the next round. Those outside `min..=max`
    /// do not touch the graph and are left out.
    fn widen(&mut self, min: isize, max: isize) {
        if self.low > min {
            self.low -= 1;
            self.set(self.low - 1, self.unreached);
        } else {
            self.low += 1;
        }
        if self.high < max {
            self.high += 1;
            self.set(self.high + 1, self.unreached);
        } else {
            self.high -= 1;
        }
    }

    /// The diagonals of the current round. The order decides which of several
    /// equally good points is found, and is git's.
    fn round(&self) -> impl Iterator<Item = isize> + use<> {
        (self.low..=self.high).rev().step_by(2)
    }

    fn covers(&self, diagonal: isize) -> bool {
        (self.low..=self.high).contains(&diagonal)
    }
}

/// A point `(x, y)` that splits the comparison of `old` and `new` in two: some
/// shortest edit script turns the first `x` old lines into the first `y` new
/// ones, and the rest into the rest. The first lines must differ, and the last
/// ones too.
///
/// This is Myers' "middle snake": one search runs forwards from the start and
/// one backwards from the end, an edit at a time in turn, until they meet on
/// some diagonal. After `limit` edits each without meeting, the result is
/// instead the point where one of them has dealt with the most lines.
fn split_point(
    old: &[u32],
    new: &[u32],
    limit: usize,
    (forward, backward): &mut (Frontier, Frontier),
) -> (usize, usize) {
    let (n, m) = (old.len() as isize, new.len() as isize);
    let limit = limit.min((old.len() + new.len()).div_ceil(2));
    // The diagonals of the two corners. An edit script's length has the parity
    // of their distance, which says whose step makes the searches meet.
    let (start, end) = (0, n - m);
    let odd = end % 2 != 0;
    forward.start(start, 0, limit, -1);
    backward.start(end, n, limit, isize::MAX);
    for edits in 1.. {
        forward.widen(-m, n);
        for k in forward.round() {
            // Delete an old line from the diagonal below, or insert a new one
            // from the one above, whichever is further.
            let mut x = (forward.get(k - 1) + 1).max(forward.get(k + 1));
            while x < n && x - k < m && old[x as usize] == new[(x - k) as usize] {
                x += 1;
            }
            forward.set(k, x);
            if odd && backward.covers(k) && backward.get(k) <= x {
                return (x as usize, (x - k) as usize);
            }
        }
        backward.widen(-m, n);
        for k in backward.round() {
            let mut x = backward.get(k - 1).min(backward.get(k + 1) - 1);
            while x > 0 && x > k && old[x as usize - 1] == new[(x - k) as usize - 1] {
                x -= 1;
            }
            backward.set(k, x);
            if !odd && forward.covers(k) && x <= forward.get(k) {
                return (x as usize, (x - k) as usize);
            }
        }
        if edits >= limit {
            break;
        }
    }

    // Out of patience. A frontier can have run past the edge of the graph;
    // what counts is the last point of the diagonal inside it.
    let mut best_ahead = (0, 0, 0);
    for k in forward.round() {
        let x = forward.get(k).min(n).min(m + k);
        if x >= 0 && x >= k && 2 * x - k > best_ahead.0 {
            best_ahead = (2 * x - k, x, x - k);
        }
    }
    let mut best_behind = (0, n, m);
    for k in backward.round() {
        let x = backward.get(k).max(0).max(k);
        let done = n + m - (2 * x - k);
        if x <= n && x - k <= m && done > best_behind.0 {
            best_behind = (done, x, x - k);
        }
    }
    let (_, x, y) = if best_ahead.0 > best_behind.0 {
        best_ahead
    } else {
        best_behind
    };
    (x as usize, y as usize)
}

// ---------------------------------------------------------------------------
// Sliding
// ---------------------------------------------------------------------------

/// Moves each block of changed lines of one side to the best of its equivalent
/// places.
///
/// A block can move up by one line if the line above it equals its last line,
/// and down if the line below it equals its first: the diff then means the
/// same. A block that runs into another becomes one with it. Once a block has
/// grown as much as it can, its place is
///
/// - the lowest one next to a change on the other side, so that lines that
///   were replaced are shown with their replacement;
/// - failing that, given the `lines`, the one [`best_place`] picks;
/// - or else the lowest.
///
/// `ids` are the numbers of the lines, `changed` this side's flags and `other`
/// the other side's.
fn slide(lines: Option<&[&[u8]]>, ids: &[u32], changed: &mut [bool], other: &[bool]) {
    // Whether the other side has a change after its first `c` common lines.
    // The common lines are the same on both sides, and moving a block replaces
    // one with an equal one, so this holds whatever moves.
    let mut other_change = vec![false];
    for &c in other {
        match other_change.last_mut() {
            Some(last) if c => *last = true,
            _ => other_change.push(false),
        }
    }
    let n = ids.len();
    // The block, and the number of common lines before it.
    let (mut start, mut common) = (0, 0);
    while start < n {
        if !changed[start] {
            start += 1;
            common += 1;
            continue;
        }
        let run_end = |changed: &[bool], from: usize| {
            from + changed[from..].iter().take_while(|&&c| c).count()
        };
        let mut end = run_end(changed, start);
        let top = loop {
            let len = end - start;
            while start > 0 && ids[start - 1] == ids[end - 1] {
                start -= 1;
                end -= 1;
                common -= 1;
                changed[start] = true;
                changed[end] = false;
                start -= changed[..start].iter().rev().take_while(|&&c| c).count();
            }
            let top = start;
            while end < n && ids[start] == ids[end] {
                changed[start] = false;
                changed[end] = true;
                start += 1;
                common += 1;
                end = run_end(changed, end);
            }
            if end - start == len {
                break top;
            }
        };
        // It is now at the lowest place, and `top` is the highest.
        let highest = common - (start - top);
        let place = match (highest..=common).rev().find(|&c| other_change[c]) {
            _ if top == start => start,
            Some(c) => top + (c - highest),
            None => lines.map_or(start, |lines| best_place(lines, top, start, end - start)),
        };
        // Everything between the places equals the line a block length away,
        // so the flags are all there is to move.
        changed[start..end].fill(false);
        changed[place..place + (end - start)].fill(true);
        start = end;
    }
}

/// A line's indentation in columns, or `None` if it is blank. Tabs go to the
/// next multiple of eight. Deeper than 200 columns is all the same.
fn indentation(line: &[u8]) -> Option<usize> {
    let mut columns = 0;
    for &b in line {
        match b {
            b' ' => columns += 1,
            b'\t' => columns += 8 - columns % 8,
            b'\r' | b'\n' => {}
            _ => return Some(columns),
        }
        if columns >= 200 {
            return Some(200);
        }
    }
    None
}

/// How unnatural it is to have a block of changed lines begin or end at a
/// boundary between two lines. Less is better.
#[derive(Clone, Copy)]
struct Awkwardness {
    /// The indentation after the boundary: the less of it, the more likely
    /// something new begins there. It is compared as such, by which is less
    /// and not by how much.
    indent: isize,
    /// Everything else, in points.
    points: isize,
}

impl Awkwardness {
    /// Judges the boundary before line `at` (after the last line, if that is
    /// the number of lines).
    ///
    /// Neither git's documentation nor anything else says how the indent
    /// heuristic weighs its evidence. The points are the solution of a system
    /// of some seven thousand inequalities, each stating that git (2.55)
    /// preferred one place over another in a random file; up to a constant per
    /// boundary, no other values satisfy all of them.
    fn of(lines: &[&[u8]], at: usize) -> Self {
        /// Counts blank lines, up to 20, and tells the indentation of the
        /// first line that is not blank: 0 if it was not found within those,
        /// `None` if there is none.
        fn past_blanks<'l>(lines: impl Iterator<Item = &'l &'l [u8]>) -> (isize, Option<isize>) {
            let mut blanks = 0;
            for line in lines {
                if let Some(columns) = indentation(line) {
                    return (blanks, Some(columns as isize));
                }
                blanks += 1;
                if blanks == 20 {
                    return (blanks, Some(0));
                }
            }
            (blanks, None)
        }
        let (blanks_before, before) = past_blanks(lines[..at].iter().rev());
        let own = lines.get(at).and_then(|l| indentation(l));
        let (following, next) = past_blanks(lines[lines.len().min(at + 1)..].iter());
        let (blanks_after, after) = match own {
            Some(columns) => (0, Some(columns as isize)),
            None if at < lines.len() => (following + 1, next),
            None => (0, None),
        };

        let blank = blanks_before + blanks_after > 0;
        // Is this the start of something, judging by the change of indentation?
        let shape = match (before, after) {
            _ if at == lines.len() => {
                if blank {
                    -4
                } else {
                    -3
                }
            }
            (Some(before), Some(after)) if after > before => {
                if blank {
                    10
                } else {
                    -4
                }
            }
            (Some(before), Some(after)) if after < before => {
                if blank {
                    17
                } else if next > Some(after) {
                    24
                } else {
                    23
                }
            }
            (None, _) if !blank => 1,
            _ => 0,
        };
        Awkwardness {
            indent: after.unwrap_or(-1),
            points: shape - 30 * blanks_before - 24 * blanks_after,
        }
    }
}

/// Picks the place of a block of `len` changed lines that may start anywhere
/// in `top..=bottom`: the one whose two boundaries look the most natural by
/// indentation and blank lines (git's indent heuristic).
///
/// Places are compared in order, each with the best so far, and an equally
/// good later one wins. The order matters: "better" is not transitive here. At
/// most 100 places are considered, and no more than bring the block just past
/// where it started.
fn best_place(lines: &[&[u8]], top: usize, bottom: usize, len: usize) -> usize {
    let judge = |place: usize| {
        let (first, last) = (
            Awkwardness::of(lines, place),
            Awkwardness::of(lines, place + len),
        );
        Awkwardness {
            indent: first.indent + last.indent,
            points: first.points + last.points,
        }
    };
    let top = top.max(bottom.saturating_sub(100.min(len + 1)));
    let mut best = (top, judge(top));
    for place in top + 1..=bottom {
        let found = judge(place);
        let indent = (found.indent - best.1.indent).signum();
        if 60 * indent + found.points <= best.1.points {
            best = (place, found);
        }
    }
    best.0
}

/// Computes the line-level edit script between `old` and `new`: `(op, line)`
/// pairs in output order, where lines are changed the deleted ones first.
fn line_ops<'a>(old: &[&'a [u8]], new: &[&'a [u8]]) -> Vec<(Op, &'a [u8])> {
    let changed = compare(old, new, HunkOptions::new().method());
    let mut ops = Vec::with_capacity(old.len().max(new.len()));
    let mut done = 0;
    let end = Change {
        old: old.len(),
        old_len: 0,
        new: new.len(),
        new_len: 0,
    };
    for c in runs(&changed.old, &changed.new).into_iter().chain([end]) {
        ops.extend(old[done..c.old].iter().map(|&l| (Op::Equal, l)));
        done = c.old + c.old_len;
        ops.extend(old[c.old..done].iter().map(|&l| (Op::Delete, l)));
        let inserted = &new[c.new..c.new + c.new_len];
        ops.extend(inserted.iter().map(|&l| (Op::Insert, l)));
    }
    ops
}

// ---------------------------------------------------------------------------
// Unified format
// ---------------------------------------------------------------------------

/// Settings for [`hunks`]. `Default` is what `git diff` does.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HunkOptions {
    /// How whitespace affects line equality.
    pub whitespace: Whitespace,
    /// Omit changes consisting entirely of empty lines outside other hunks.
    pub ignore_blank_lines: bool,
    /// Additional unchanged lines allowed between hunks before separating them.
    pub inter_hunk_context: usize,
    /// Line alignment algorithm.
    pub algorithm: Algorithm,
    /// The number of unchanged lines shown around a change (git's `-U<n>`; 3).
    pub context: usize,
    /// Whether to put a section heading after the second `@@` of a hunk
    /// header: the nearest line above the hunk that starts with a letter, `_`
    /// or `$`, cut to 80 bytes (on).
    pub headings: bool,
    /// Whether to use indentation to choose among equivalent places for a
    /// block of changed lines (git's `--indent-heuristic`; on).
    pub indent_heuristic: bool,
    /// Whether to spend extra time to find a shortest possible diff (git's
    /// `--minimal`; off).
    pub minimal: bool,
}

impl Default for HunkOptions {
    fn default() -> Self {
        HunkOptions {
            whitespace: Whitespace::Exact,
            ignore_blank_lines: false,
            inter_hunk_context: 0,
            algorithm: Algorithm::Myers,
            context: 3,
            headings: true,
            indent_heuristic: true,
            minimal: false,
        }
    }
}

impl HunkOptions {
    /// git's default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the line alignment algorithm.
    pub fn with_algorithm(mut self, algorithm: Algorithm) -> Self {
        self.algorithm = algorithm;
        self
    }

    /// Sets [`context`](Self::context).
    pub fn with_context(mut self, context: usize) -> Self {
        self.context = context;
        self
    }

    /// Sets [`headings`](Self::headings).
    pub fn with_headings(mut self, headings: bool) -> Self {
        self.headings = headings;
        self
    }

    /// Sets [`indent_heuristic`](Self::indent_heuristic).
    pub fn with_indent_heuristic(mut self, on: bool) -> Self {
        self.indent_heuristic = on;
        self
    }

    /// Sets [`minimal`](Self::minimal).
    pub fn with_minimal(mut self, minimal: bool) -> Self {
        self.minimal = minimal;
        self
    }

    fn method(&self) -> Method {
        Method {
            whitespace: self.whitespace,
            algorithm: self.algorithm,
            minimal: self.minimal || self.algorithm == Algorithm::Minimal,
            indent: self.indent_heuristic,
        }
    }
}

/// A contiguous replacement. Both ranges are zero-based and half-open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    /// Removed elements in the old input.
    pub old: core::ops::Range<usize>,
    /// Added elements in the new input.
    pub new: core::ops::Range<usize>,
}

/// Compare arbitrary sequences of lines or tokens, returning the complete
/// edit script before hunk grouping and blank-line suppression.
pub fn edits(old: &[&[u8]], new: &[&[u8]], options: &HunkOptions) -> Vec<Edit> {
    let changed = compare(old, new, options.method());
    runs(&changed.old, &changed.new)
        .into_iter()
        .map(|c| Edit {
            old: c.old..c.old + c.old_len,
            new: c.new..c.new + c.new_len,
        })
        .collect()
}

/// Include an otherwise ignored change if it lies inside the context of
/// another change. Keep the original line numbers even across omitted runs.
fn visible_changes(left: &[&[u8]], right: &[&[u8]], options: &HunkOptions) -> Vec<Change> {
    let changed = compare(left, right, options.method());
    let changes = runs(&changed.old, &changed.new);
    if !options.ignore_blank_lines {
        return changes;
    }
    let blank = |line: &&[u8]| {
        let key = options.whitespace.key(line);
        key.strip_suffix(b"\n").unwrap_or(&key).is_empty()
    };
    let mut result = Vec::new();
    let mut prior: Option<usize> = None;
    let mut start = 0;
    for (i, c) in changes.iter().enumerate() {
        let ignored = left[c.old..c.old + c.old_len]
            .iter()
            .chain(&right[c.new..c.new + c.new_len])
            .all(blank);
        if ignored && !prior.is_some_and(|end| c.old - end < options.context) {
            continue;
        }
        let adjacent = prior.is_some_and(|end| {
            c.old - end
                <= options
                    .context
                    .saturating_mul(2)
                    .saturating_add(options.inter_hunk_context)
        });
        if !adjacent {
            while start < i
                && c.old - (changes[start].old + changes[start].old_len) >= options.context
            {
                start += 1;
            }
        }
        result.extend_from_slice(&changes[start..=i]);
        start = i + 1;
        if !ignored {
            prior = Some(c.old + c.old_len);
        }
    }
    result
}

/// Test only lines that were added or removed, without formatting a patch.
/// Lines include a final newline if present in the source.
pub fn any_changed_line(
    old: &[u8],
    new: &[u8],
    options: &HunkOptions,
    mut predicate: impl FnMut(&[u8]) -> bool,
) -> bool {
    if old == new {
        return false;
    }
    let left = split_lines(old);
    let right = split_lines(new);
    visible_changes(&left, &right, options)
        .into_iter()
        .any(|c| {
            left[c.old..c.old + c.old_len]
                .iter()
                .chain(&right[c.new..c.new + c.new_len])
                .any(|line| predicate(line))
        })
}

/// The hunks of a unified diff of `old` vs `new`, without a file header; empty
/// when the inputs are identical.
///
/// Lines are copied byte for byte. One that does not end in a newline is
/// followed by git's `\ No newline at end of file`.
pub fn hunks(old: &[u8], new: &[u8], options: &HunkOptions) -> Vec<u8> {
    hunks_with_heading(old, new, options, |line| {
        matches!(line.first(),Some(c) if c.is_ascii_alphabetic() || b"_$".contains(c))
            .then_some(line)
    })
}

/// As [`hunks`], with a path-specific rule to identify function headings.
/// Return the part of a candidate line to display or `None` to keep searching.
pub fn hunks_with_heading(
    old: &[u8],
    new: &[u8],
    options: &HunkOptions,
    heading: impl Fn(&[u8]) -> Option<&[u8]>,
) -> Vec<u8> {
    let mut out = Vec::new();
    if old == new {
        return out;
    }
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let changes = visible_changes(&old_lines, &new_lines, options);
    let context = options.context;
    let mut rest = &changes[..];
    while let Some(first) = rest.first() {
        // Changes whose context would touch or overlap share a hunk.
        let gap = |pair: &[Change]| pair[1].old - (pair[0].old + pair[0].old_len);
        let joined = rest
            .windows(2)
            .take_while(|pair| {
                gap(pair)
                    <= context
                        .saturating_mul(2)
                        .saturating_add(options.inter_hunk_context)
            })
            .count();
        let (hunk, after) = rest.split_at(joined + 1);
        rest = after;
        let last = hunk[joined];
        let lead = context.min(first.old).min(first.new);
        let (old_start, new_start) = (first.old - lead, first.new - lead);
        let changed_to = (last.old + last.old_len, last.new + last.new_len);
        let trail = context
            .min(old_lines.len() - changed_to.0)
            .min(new_lines.len() - changed_to.1);
        let (old_end, new_end) = (changed_to.0 + trail, changed_to.1 + trail);

        out.extend_from_slice(
            format!(
                "@@ -{} +{} @@",
                hunk_range(old_start + 1, old_end - old_start),
                hunk_range(new_start + 1, new_end - new_start)
            )
            .as_bytes(),
        );
        if options.headings
            && let Some(heading) = old_lines[..old_start].iter().rev().find_map(|l| heading(l))
        {
            out.push(b' ');
            let line = heading[..heading.len().min(80)].trim_ascii_end();
            let valid = core::str::from_utf8(line).map_or_else(|e| e.valid_up_to(), str::len);
            out.extend_from_slice(&line[..valid]);
        }
        out.push(b'\n');
        let mut put = |prefix: u8, lines: &[&[u8]]| {
            for line in lines {
                out.push(prefix);
                out.extend_from_slice(line);
                if !line.ends_with(b"\n") {
                    out.extend_from_slice(b"\n\\ No newline at end of file\n");
                }
            }
        };
        let mut done = new_start;
        for c in hunk {
            put(b' ', &new_lines[done..c.new]);
            done = c.new + c.new_len;
            put(b'-', &old_lines[c.old..c.old + c.old_len]);
            put(b'+', &new_lines[c.new..done]);
        }
        put(b' ', &new_lines[done..new_end]);
    }
    out
}

/// Produces a unified diff of `old` vs `new` with `context` lines of context,
/// labeled `--- old_name` / `+++ new_name`. Returns an empty buffer when the
/// inputs are identical.
///
/// The hunks have no section headings; see [`hunks`] for those and for more
/// settings.
pub fn unified_bytes(
    old: &[u8],
    new: &[u8],
    old_name: &[u8],
    new_name: &[u8],
    context: usize,
) -> Vec<u8> {
    if old == new {
        return Vec::new();
    }
    let options = HunkOptions::new()
        .with_context(context)
        .with_headings(false);
    let mut out = [b"--- ", old_name, b"\n+++ ", new_name, b"\n"].concat();
    out.extend_from_slice(&hunks(old, new, &options));
    out
}

/// [`unified_bytes`] as text, for display.
///
/// A string has to be UTF-8, so bytes that are not come out as U+FFFD: a patch
/// of a file in another encoding does not apply. Use [`unified_bytes`] or
/// [`hunks`] for anything that will be read by a program.
pub fn unified(old: &[u8], new: &[u8], old_name: &str, new_name: &str, context: usize) -> String {
    let diff = unified_bytes(old, new, old_name.as_bytes(), new_name.as_bytes(), context);
    match String::from_utf8(diff) {
        Ok(text) => text,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// The number of lines `new` adds to and removes from `old`, in this order: the
/// numbers of a diffstat (`git diff --numstat`).
pub fn count_changes(old: &[u8], new: &[u8]) -> (usize, usize) {
    count_changes_with(old, new, &HunkOptions::new())
}

/// [`count_changes`] with the same comparison settings as [`hunks`].
pub fn count_changes_with(old: &[u8], new: &[u8], options: &HunkOptions) -> (usize, usize) {
    if old == new {
        return (0, 0);
    }
    let (left, right) = (split_lines(old), split_lines(new));
    if options.ignore_blank_lines {
        return visible_changes(&left, &right, options)
            .iter()
            .fold((0, 0), |(ins, del), c| (ins + c.new_len, del + c.old_len));
    }
    let changed = compare(&left, &right, options.method());
    let count = |flags: &[bool]| flags.iter().filter(|&&c| c).count();
    (count(&changed.new), count(&changed.old))
}

/// Whether git takes `data` for binary: it has a NUL among its first 8000
/// bytes. git shows no hunks for such a file, only that it differs.
pub fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(8000)].contains(&0)
}

/// Formats one side of a `@@` hunk header the way git (GNU diff) does: the
/// count is omitted when it is 1, and an empty range names the line *before*
/// the hunk (so an empty file is `0,0`).
fn hunk_range(start: usize, count: usize) -> String {
    match count {
        0 => format!("{},0", start - 1),
        1 => format!("{start}"),
        n => format!("{start},{n}"),
    }
}

/// Lines that some parents of a combined diff had and the result does not,
/// at one gap between result lines.
struct Lost<'a> {
    /// The text of the line, without its newline: whether a file's last line
    /// ends in one is not shown, so it must not keep two lines apart either.
    line: &'a [u8],
    /// Which parents had it (one flag per parent).
    from: Vec<bool>,
}

/// The most cells [`align`] fills in; beyond, it takes [`line_ops`]' word.
const ALIGN_CELLS: usize = 1 << 22;

/// Aligns two short lists of lines by their longest common subsequence, in the
/// textbook way: from a table of the common length of every pair of tails.
/// Where both choices are as good, `old` lines go first. The table is quadratic
/// in size, but picks the alignment git has in combined diffs.
fn align<'a>(old: &[&'a [u8]], new: &[&'a [u8]]) -> Vec<(Op, &'a [u8])> {
    let (n, m) = (old.len(), new.len());
    if n.saturating_mul(m) > ALIGN_CELLS {
        return line_ops(old, new);
    }
    let width = m + 1;
    // The cell `i * width + j` is for the lines from `old[i]` and `new[j]` on.
    let mut common = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            let at = i * width + j;
            common[at] = if old[i] == new[j] {
                common[at + width + 1] + 1
            } else {
                common[at + width].max(common[at + 1])
            };
        }
    }
    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        let at = i * width + j;
        if old[i] == new[j] {
            ops.push((Op::Equal, old[i]));
            i += 1;
            j += 1;
        } else if common[at + width] >= common[at + 1] {
            ops.push((Op::Delete, old[i]));
            i += 1;
        } else {
            ops.push((Op::Insert, new[j]));
            j += 1;
        }
    }
    ops.extend(old[i..].iter().map(|&l| (Op::Delete, l)));
    ops.extend(new[j..].iter().map(|&l| (Op::Insert, l)));
    ops
}

/// Merges the lines `parent` lost at one gap into those already recorded
/// there for earlier parents. A line several parents lost at the same place is
/// recorded once, flagged for each of them; aligning the two lists by LCS
/// keeps both parents' line orders intact.
///
/// The lists are aligned from their ends, so that of several equally good
/// alignments the one matching the latest lines is taken, and earlier parents'
/// lines come before this one's where nothing matches (as git orders them).
fn add_lost<'a>(lost: &mut Vec<Lost<'a>>, new: &[&'a [u8]], parent: usize, parents: usize) {
    if new.is_empty() {
        return;
    }
    let known: Vec<&[u8]> = lost.iter().rev().map(|l| l.line).collect();
    let new: Vec<&[u8]> = new.iter().rev().copied().collect();
    let mut old = core::mem::take(lost).into_iter().rev();
    for (op, line) in align(&new, &known) {
        // `Delete` is a line only this parent lost, `Insert` one it did not.
        let recorded = if op == Op::Delete { None } else { old.next() };
        let mut entry = recorded.unwrap_or_else(|| Lost {
            line,
            from: vec![false; parents],
        });
        entry.from[parent] |= op != Op::Insert;
        lost.push(entry);
    }
    lost.reverse();
}

/// The hunks of a combined diff: how `result` differs from each of `parents`
/// at once, in the format git uses for merge commits (documented in
/// git-diff(1) under "Combined diff format"). The caller writes the file
/// header; an empty return value means there is no hunk to show.
///
/// Each output line starts with one column per parent: `+` when the line is in
/// the result but not in that parent, `-` when that parent had the line and
/// the result does not, and a space otherwise. A hunk header has one more `@`
/// than there are parents, and a range for each parent before the result's.
///
/// `context` is the number of unchanged lines shown around a change. With
/// `dense` (git's `--cc`), a hunk is dropped when the parents offer only two
/// versions of it and the result simply takes one of them, that is, when every
/// change in it is against the same proper subset of the parents. Without it
/// (git's `-c`), every hunk is shown.
///
/// As in git, a missing newline at the end of a file is not marked. With a
/// `context` of 0 or 1, git judges some hunks of a dense diff by other rules,
/// so what is dropped can differ there.
pub fn combined(parents: &[&[u8]], result: &[u8], context: usize, dense: bool) -> Vec<u8> {
    let count = parents.len();
    let lines = split_lines(result);
    let n = lines.len();

    // Position `i < n` is result line `i` together with the lines lost just
    // before it; position `n` holds the lines lost at the end of the file.
    let mut in_parent: Vec<Vec<bool>> = vec![vec![false; count]; n];
    let mut lost: Vec<Vec<Lost<'_>>> = (0..=n).map(|_| Vec::new()).collect();
    for (p, old) in parents.iter().enumerate() {
        let old_lines = split_lines(old);
        // Lines this parent lost since the last common line. They belong
        // before the first line added in the same run of changes.
        let mut run: Vec<&[u8]> = Vec::new();
        let (mut at, mut run_at) = (0usize, 0usize);
        for (op, line) in line_ops(&old_lines, &lines) {
            match op {
                Op::Equal => {
                    add_lost(&mut lost[run_at], &run, p, count);
                    run.clear();
                    in_parent[at][p] = true;
                    at += 1;
                    run_at = at;
                }
                Op::Delete => run.push(line.strip_suffix(b"\n").unwrap_or(line)),
                Op::Insert => at += 1,
            }
        }
        add_lost(&mut lost[run_at], &run, p, count);
    }

    let added = |i: usize| i < n && in_parent[i].contains(&false);
    let mut changed: Vec<bool> = (0..=n).map(|i| added(i) || !lost[i].is_empty()).collect();

    if dense {
        // Judge each group of changes (those within `context` lines of one
        // another) as a whole, and forget the uninteresting ones.
        for (start, end) in change_groups(&changed, context.saturating_sub(1), &added) {
            let mut against: Option<Vec<bool>> = None;
            let mut uniform = true;
            for i in (start..end).filter(|&i| changed[i]) {
                let line = added(i).then(|| in_parent[i].iter().map(|&b| !b).collect::<Vec<_>>());
                for set in line
                    .into_iter()
                    .chain(lost[i].iter().map(|l| l.from.clone()))
                {
                    match &against {
                        None => against = Some(set),
                        Some(first) => uniform &= *first == set,
                    }
                }
            }
            if uniform && against.is_some_and(|set| set.contains(&false)) {
                changed[start..end].fill(false);
            }
        }
    }

    let mut out = Vec::new();
    // Where the previous hunk stopped.
    let mut done = 0;
    for (start, end) in change_groups(&changed, 2 * context, &added) {
        done = write_combined_hunk(
            &mut out,
            &CombinedLines {
                lines: &lines,
                in_parent: &in_parent,
                lost: &lost,
                changed: &changed,
            },
            (start, end),
            done,
            context,
            count,
        );
    }
    out
}

/// Groups the changed positions of a combined diff into `(start, end)` ranges:
/// two changes separated by at most `gap` common lines share a range. Only
/// lost lines (and not the line they precede) are changed at a position where
/// `added` is false, so that line counts as common.
fn change_groups(
    changed: &[bool],
    gap: usize,
    added: &dyn Fn(usize) -> bool,
) -> Vec<(usize, usize)> {
    let mut groups: Vec<(usize, usize)> = Vec::new();
    // The first common line after the last change seen.
    let mut common_from = 0;
    for i in (0..changed.len()).filter(|&i| changed[i]) {
        match groups.last_mut() {
            Some(last) if i - common_from <= gap => last.1 = i + 1,
            _ => groups.push((i, i + 1)),
        }
        common_from = if added(i) { i + 1 } else { i };
    }
    groups
}

/// The per-line state of a combined diff that a hunk is printed from.
struct CombinedLines<'a> {
    /// The result's lines.
    lines: &'a [&'a [u8]],
    /// For each result line, which parents have it.
    in_parent: &'a [Vec<bool>],
    /// For each position, the lines lost there.
    lost: &'a [Vec<Lost<'a>>],
    /// Which positions hold a change worth showing.
    changed: &'a [bool],
}

/// The section heading after a combined hunk's header: the nearest of the
/// lines `before` it that starts with a letter, `_` or `$`, preceded by a
/// space.
///
/// Observed of git, and matched here: only lines no earlier hunk has shown
/// qualify (the caller passes just those), only the first 40 bytes of the line are
/// considered, and the last non-blank byte among those is dropped as well. A
/// one-character line therefore yields no heading at all.
fn combined_heading(before: &[&[u8]]) -> Vec<u8> {
    let starts_section =
        |l: &&&[u8]| matches!(l.first(), Some(c) if c.is_ascii_alphabetic() || b"_$".contains(c));
    let Some(line) = before.iter().rev().find(starts_section) else {
        return Vec::new();
    };
    // C's `isspace`, which unlike `is_ascii_whitespace` includes \v.
    let blank = |b: &u8| b.is_ascii_whitespace() || *b == 0x0b;
    let line = &line[..line.len().min(40)];
    match line.iter().rposition(|b| !blank(b)) {
        None | Some(0) => Vec::new(),
        Some(last) => [b" ", &line[..last]].concat(),
    }
}

/// Writes the hunk covering the changed positions `start..end` with `context`
/// lines around them, given that the hunk before it stopped at line `done`.
/// Returns the line this one stops at.
fn write_combined_hunk(
    out: &mut Vec<u8>,
    c: &CombinedLines<'_>,
    (start, end): (usize, usize),
    done: usize,
    context: usize,
    parents: usize,
) -> usize {
    let n = c.lines.len();
    let first = start.saturating_sub(context);
    // The last change may be only lines lost before a line that is itself
    // common; that line is then the first line of trailing context.
    let last = end - 1;
    let after = if last < n && c.in_parent[last].contains(&false) {
        end
    } else {
        last
    };
    let stop = (after + context).min(n);

    // Lines lost at a position that is only context here belong to a change
    // that was judged uninteresting: they are not shown.
    let shown = |i: usize| -> &[Lost<'_>] { if c.changed[i] { &c.lost[i] } else { &[] } };

    let columns = parents + 1;
    let mark = |out: &mut Vec<u8>| out.extend(core::iter::repeat_n(b'@', columns));
    mark(out);
    for p in 0..parents {
        let begin = c.in_parent[..first].iter().filter(|l| l[p]).count()
            + c.lost[..first]
                .iter()
                .flatten()
                .filter(|l| l.from[p])
                .count();
        // git counts the lost lines it leaves out, too, except those past the
        // hunk's last line.
        let len = c.in_parent[first..stop].iter().filter(|l| l[p]).count()
            + c.lost[first..=stop]
                .iter()
                .enumerate()
                .filter(|(i, _)| first + i < stop || c.changed[stop])
                .flat_map(|(_, l)| l)
                .filter(|l| l.from[p])
                .count();
        out.extend_from_slice(format!(" -{},{len}", begin + 1).as_bytes());
    }
    out.extend_from_slice(format!(" +{},{} ", first + 1, stop - first).as_bytes());
    mark(out);
    out.extend_from_slice(&combined_heading(&c.lines[done..first]));
    out.push(b'\n');

    let mut put = |columns: &mut dyn Iterator<Item = u8>, line: &[u8]| {
        out.extend(columns);
        out.extend_from_slice(line);
        if !line.ends_with(b"\n") {
            out.push(b'\n');
        }
    };
    for i in first..=stop {
        for l in shown(i) {
            let mut cols = l.from.iter().map(|&had| if had { b'-' } else { b' ' });
            put(&mut cols, l.line);
        }
        if i < stop {
            let mut cols = c.in_parent[i]
                .iter()
                .map(|&has| if has { b' ' } else { b'+' });
            put(&mut cols, c.lines[i]);
        }
    }
    stop
}

mod three_way;

pub use three_way::{ConflictStyle, Favor, Merge3, Merge3Options, merge3, merge3_with};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_is_empty() {
        assert_eq!(unified(b"a\nb\n", b"a\nb\n", "x", "x", 3), "");
    }

    #[test]
    fn simple_change() {
        let old = b"one\ntwo\nthree\n";
        let new = b"one\nTWO\nthree\n";
        let d = unified(old, new, "a", "b", 3);
        assert!(d.contains("--- a\n+++ b\n"));
        assert!(d.contains("-two\n"));
        assert!(d.contains("+TWO\n"));
        assert!(d.contains(" one\n")); // context
        assert!(d.contains(" three\n"));
    }

    #[test]
    fn pure_insertion_and_deletion() {
        let d = unified(b"a\nc\n", b"a\nb\nc\n", "a", "b", 1);
        assert!(d.contains("+b\n"));
        let d2 = unified(b"a\nb\nc\n", b"a\nc\n", "a", "b", 1);
        assert!(d2.contains("-b\n"));
    }

    #[test]
    fn hunk_headers_use_git_range_format() {
        // A count of 1 is omitted; an empty side names the line before it.
        assert!(unified(b"a\n", b"b\n", "a", "b", 3).contains("@@ -1 +1 @@\n"));
        assert!(unified(b"", b"x\n", "a", "b", 3).contains("@@ -0,0 +1 @@\n"));
        assert!(unified(b"x\ny\n", b"", "a", "b", 3).contains("@@ -1,2 +0,0 @@\n"));
    }

    #[test]
    fn no_trailing_newline_marker() {
        let d = unified(b"a\n", b"a\nb", "a", "b", 3);
        assert!(d.contains("\\ No newline at end of file"));
    }

    #[test]
    fn bytes_are_kept_as_they_are() {
        let d = unified_bytes(b"caf\xe9\n", b"caf\xe8\n", b"a/\xff", b"b/\xff", 3);
        assert_eq!(
            d,
            b"--- a/\xff\n+++ b/\xff\n@@ -1 +1 @@\n-caf\xe9\n+caf\xe8\n"
        );
        assert!(unified(b"\xe9", b"", "a", "b", 3).contains("-\u{fffd}\n"));
        // A heading ends where its line stops being text.
        let old: Vec<u8> = [&b"ab \xe9\n"[..], &b" \n".repeat(5), b"x"].concat();
        let hunk = hunks(&old, &old[..old.len() - 1], &HunkOptions::new());
        assert!(hunk.starts_with(b"@@ -4,4 +4,3 @@ ab \n"));
    }

    #[test]
    fn binary_is_a_nul_near_the_start() {
        let mut data = vec![b'a'; 8001];
        data[8000] = 0;
        assert!(!is_binary(&data));
        assert!(is_binary(&data[1..]));
        assert!(!is_binary(b""));
    }

    /// The hunks without context or headings, each as `old new` ranges.
    fn ranges(old: &str, new: &str, options: HunkOptions) -> Vec<String> {
        let options = options.with_context(0).with_headings(false);
        String::from_utf8(hunks(old.as_bytes(), new.as_bytes(), &options))
            .unwrap()
            .lines()
            .filter_map(|l| l.strip_prefix("@@ ")?.strip_suffix(" @@"))
            .map(String::from)
            .collect()
    }

    /// Each expected value is what git 2.55 prints.
    #[test]
    fn blocks_are_placed_as_git_places_them() {
        let on = HunkOptions::new();
        let off = HunkOptions::new().with_indent_heuristic(false);
        // A comment belongs to the function below it.
        let f = |n| format!("/**\n */\nfn {n}\n\n");
        let (old, new) = (f("a") + &f("c"), f("a") + &f("b") + &f("c"));
        assert_eq!(ranges(&old, &new, on.clone()), ["-4,0 +5,4"]);
        assert_eq!(ranges(&old, &new, off.clone()), ["-6,0 +7,4"]);
        // Next to a change on the other side, in either case.
        let (old, new) = ("x\na\na\ny\n", "z\na\na\na\ny\n");
        assert_eq!(ranges(old, new, on.clone()), ["-1 +1,2"]);
        assert_eq!(ranges(old, new, off), ["-1 +1,2"]);
        // Nothing to go by: the lowest place.
        assert_eq!(ranges("a\na\nb\n", "a\na\na\nb\n", on), ["-2,0 +3"]);
    }

    /// Lines that are common in the other file do not break up a rewritten
    /// passage, unless a minimal diff is asked for.
    #[test]
    fn frequent_lines_do_not_split_a_rewrite() {
        let unique = |t: &str, n| (0..n).map(|i| format!("{t}{i}\n")).collect::<String>();
        let old = format!("{}}}\n{}", unique("a", 4), unique("b", 4));
        let new = |n| format!("{}{}{}", unique("c", 4), "}\n".repeat(n), unique("d", 4));
        let normal = HunkOptions::new();
        assert_eq!(ranges(&old, &new(3), normal.clone()).len(), 2);
        assert_eq!(ranges(&old, &new(4), normal), ["-1,9 +1,12"]);
        let minimal = HunkOptions::new().with_minimal(true);
        assert_eq!(ranges(&old, &new(4), minimal).len(), 2);
    }

    /// Rebuilds the new file from the old one and the hunks between them.
    fn apply(old: &[u8], patch: &[u8]) -> Vec<u8> {
        let old = split_lines(old);
        let mut out: Vec<u8> = Vec::new();
        let mut at = 0;
        let mut last = b' ';
        for line in split_lines(patch) {
            let before = core::mem::replace(&mut last, line[0]);
            match line[0] {
                b'@' => {
                    let text = core::str::from_utf8(line).unwrap();
                    let range = text[4..].split(' ').next().unwrap();
                    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
                    let start = start.parse::<usize>().unwrap() - usize::from(count != "0");
                    out.extend(old[at..start].concat());
                    at = start;
                }
                b'\\' => {
                    if before != b'-' {
                        out.pop();
                    }
                }
                mark => {
                    if mark != b'+' {
                        assert_eq!(old[at].trim_ascii_end(), line[1..].trim_ascii_end());
                        at += 1;
                    }
                    if mark != b'-' {
                        out.extend(&line[1..]);
                    }
                }
            }
        }
        out.extend(old[at..].concat());
        out
    }

    /// Whatever the shortcuts do, the result is a diff of the two inputs.
    #[test]
    fn hunks_turn_old_into_new() {
        let mut state = 1u32;
        let mut random = |n: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) % n
        };
        for round in 0..300 {
            // The last few are far enough apart to run into the search limit.
            let (len, kinds) = if round < 295 { (60, 6) } else { (3000, 40) };
            let mut file = || -> Vec<u8> {
                let n = random(len) + len / 2;
                (0..n)
                    .flat_map(|_| {
                        format!("{}{}\n", " ".repeat(random(3) as usize), random(kinds))
                            .into_bytes()
                    })
                    .collect()
            };
            let (mut old, mut new) = (file(), file());
            if round % 3 == 0 {
                old.pop();
            }
            if round % 5 == 0 {
                new.pop();
            }
            for algorithm in [
                Algorithm::Myers,
                Algorithm::Minimal,
                Algorithm::Histogram,
                Algorithm::Patience,
            ] {
                let options = HunkOptions::new()
                    .with_algorithm(algorithm)
                    .with_context(round as usize % 4);
                let patch = hunks(&old, &new, &options);
                assert!(apply(&old, &patch) == new, "round {round}");
                let marks = |mark| split_lines(&patch).iter().filter(|l| l[0] == mark).count();
                assert_eq!(
                    count_changes_with(&old, &new, &options),
                    (marks(b'+'), marks(b'-'))
                );
            }
        }
    }

    fn cc(parents: &[&[u8]], result: &[u8], dense: bool) -> String {
        String::from_utf8(combined(parents, result, 3, dense)).unwrap()
    }

    #[test]
    fn combined_shows_lines_from_neither_parent() {
        assert_eq!(
            cc(&[b"x\n1\ny\n", b"x\n2\ny\n"], b"x\n3\ny\n", true),
            "@@@ -1,3 -1,3 +1,3 @@@\n  x\n- 1\n -2\n++3\n  y\n"
        );
        // Added relative to every parent, and deleted from every parent.
        assert_eq!(
            cc(&[b"", b""], b"n\n", true),
            "@@@ -1,0 -1,0 +1,1 @@@\n++n\n"
        );
        assert_eq!(
            cc(&[b"o\n", b"o\n"], b"", true),
            "@@@ -1,1 -1,1 +1,0 @@@\n--o\n"
        );
    }

    #[test]
    fn combined_dense_drops_hunks_taken_from_one_side() {
        let (a, b): (&[u8], &[u8]) = (b"1\nx\n", b"2\nx\n");
        assert_eq!(cc(&[a, b], a, true), "");
        assert_eq!(
            cc(&[a, b], a, false),
            "@@@ -1,2 -1,2 +1,2 @@@\n -2\n +1\n  x\n"
        );
        // Three parents, still only two versions; then three versions.
        assert_eq!(cc(&[a, b, b], a, true), "");
        assert!(cc(&[a, b, b"3\nx\n"], a, true).starts_with("@@@@ -1,2 -1,2 -1,2 +1,2 @@@@\n"));
    }

    #[test]
    fn merge_non_overlapping_changes() {
        // ours changes line 1, theirs changes line 3 — clean merge.
        let base = b"one\ntwo\nthree\n";
        let ours = b"ONE\ntwo\nthree\n";
        let theirs = b"one\ntwo\nTHREE\n";
        let m = merge3(base, ours, theirs);
        assert!(!m.conflicted);
        assert_eq!(m.merged, b"ONE\ntwo\nTHREE\n");
    }

    #[test]
    fn merge_same_change_both_sides() {
        let base = b"a\nb\n";
        let ours = b"a\nB\n";
        let theirs = b"a\nB\n";
        let m = merge3(base, ours, theirs);
        assert!(!m.conflicted);
        assert_eq!(m.merged, b"a\nB\n");
    }

    #[test]
    fn merge_conflict_both_change_same_line() {
        let base = b"a\nb\nc\n";
        let ours = b"a\nOURS\nc\n";
        let theirs = b"a\nTHEIRS\nc\n";
        let m = merge3(base, ours, theirs);
        assert!(m.conflicted);
        let s = String::from_utf8_lossy(&m.merged);
        assert!(s.contains("<<<<<<< ours\nOURS\n=======\nTHEIRS\n>>>>>>> theirs\n"));
        assert!(s.starts_with("a\n"));
        assert!(s.ends_with("c\n"));
    }
}
