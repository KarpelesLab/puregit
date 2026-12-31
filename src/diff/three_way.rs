//! The three-way line merge behind `git merge` and `git merge-file`.
//!
//! [`merge3`] compares *ours* and *theirs* with their common ancestor, takes
//! every change only one side made, and turns the places both changed
//! differently into conflicts:
//!
//! - Two changes conflict when they overlap or touch: at least one line that
//!   neither side changed must separate them.
//! - Inside a conflict, lines both sides end up with are taken out of it, which
//!   may split it into several smaller ones; conflicts left with no more than
//!   three lines between them are joined again, being easier to read as one.
//!   How far that goes depends on the [`ConflictStyle`].
//!
//! # Which lines changed
//!
//! Where a file repeats lines, there are many ways to describe the same change,
//! and which one is picked decides what overlaps. git's merge uses the
//! *histogram* method, and so does this module: it finds the longest run of
//! common lines containing the rarest line, keeps that fixed, and continues
//! with what lies before and after it. A region whose common lines are all
//! very frequent falls back to a longest-common-subsequence search (Myers'
//! linear-space algorithm). Each group of changed lines that could be moved up
//! or down without changing the meaning (an added blank line next to another)
//! is then moved down as far as it goes, or to where the other file has a change
//! as well.
//!
//! Memory use is linear in the size of the input, unlike that of the table the
//! rest of [`crate::diff`] uses.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use super::split_lines;

/// The result of a three-way line merge.
pub struct Merge3 {
    /// The merged bytes (with conflict markers where `conflicted` is true).
    pub merged: Vec<u8>,
    /// Whether any region conflicted (both sides changed the same base region
    /// differently).
    pub conflicted: bool,
}

/// What a conflict shows (git's `merge.conflictStyle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ConflictStyle {
    /// Our lines and theirs, with the lines they have in common taken out of
    /// the conflict.
    #[default]
    Merge,
    /// Also the ancestor's lines, between `|||||||` and `=======`. The
    /// conflict is then kept whole, so that all three versions line up.
    Diff3,
    /// Like [`Diff3`](Self::Diff3), but lines both sides have at the start or
    /// end of the conflict are taken out of it.
    ZDiff3,
}

/// Settings for [`merge3_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Merge3Options<'a> {
    /// What a conflict shows.
    pub style: ConflictStyle,
    /// The text after the `<<<<<<<`, `|||||||` and `>>>>>>>` markers: our
    /// side's, the ancestor's and their side's. An empty one is left out.
    pub labels: [&'a [u8]; 3],
    /// How often a marker character is repeated (7).
    pub marker_size: usize,
    /// Resolve conflicts by keeping the lines of both sides, ours first,
    /// without markers (the `union` merge driver of gitattributes(5)).
    pub union: bool,
}

impl Default for Merge3Options<'_> {
    fn default() -> Self {
        Merge3Options {
            style: ConflictStyle::default(),
            labels: [b"ours", b"base", b"theirs"],
            marker_size: 7,
            union: false,
        }
    }
}

impl<'a> Merge3Options<'a> {
    /// The default settings: [`ConflictStyle::Merge`], labels `ours`, `base`
    /// and `theirs`, markers of seven characters.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`style`](Self::style).
    pub fn with_style(mut self, style: ConflictStyle) -> Self {
        self.style = style;
        self
    }

    /// Sets the [`labels`](Self::labels) of our side, the ancestor, and their
    /// side.
    pub fn with_labels(mut self, ours: &'a [u8], base: &'a [u8], theirs: &'a [u8]) -> Self {
        self.labels = [ours, base, theirs];
        self
    }

    /// Sets [`marker_size`](Self::marker_size).
    pub fn with_marker_size(mut self, size: usize) -> Self {
        self.marker_size = size;
        self
    }

    /// Sets [`union`](Self::union).
    pub fn with_union(mut self, union: bool) -> Self {
        self.union = union;
        self
    }
}

/// Performs a three-way line merge of `ours` and `theirs` against their common
/// `base`. Regions changed on only one side are taken from
/// that side; regions changed identically on both are taken once; regions
/// changed differently on both are emitted as a conflict bracketed by
/// `<<<<<<< ours` / `=======` / `>>>>>>> theirs` markers.
pub fn merge3(base: &[u8], ours: &[u8], theirs: &[u8]) -> Merge3 {
    merge3_with(base, ours, theirs, &Merge3Options::default())
}

/// [`merge3`] with settings: the conflict style, the labels and size of the
/// markers, or no conflicts at all.
pub fn merge3_with(base: &[u8], ours: &[u8], theirs: &[u8], options: &Merge3Options<'_>) -> Merge3 {
    let text = [split_lines(base), split_lines(ours), split_lines(theirs)];
    let mut ids = BTreeMap::new();
    let lines = [
        intern(&mut ids, &text[0]),
        intern(&mut ids, &text[1]),
        intern(&mut ids, &text[2]),
    ];

    let mut regions = regions(&lines);
    match options.style {
        ConflictStyle::Merge => regions = refine(&lines, regions),
        ConflictStyle::Diff3 => {}
        ConflictStyle::ZDiff3 => {
            for r in &mut regions {
                trim_common_ends(&lines, r);
            }
        }
    }

    let mut out = Vec::with_capacity(ours.len().max(theirs.len()));
    let mut conflicted = false;
    let mut done = 0;
    for r in &regions {
        append(&mut out, &text[1][done..r.ours.start]);
        done = r.ours.end;
        match r.take {
            Take::Ours => append(&mut out, &text[1][r.ours.clone()]),
            Take::Theirs => append(&mut out, &text[2][r.theirs.clone()]),
            Take::Both if options.union => {
                let cr = uses_crlf(&text, r);
                append_closed(&mut out, &text[1][r.ours.clone()], cr);
                append(&mut out, &text[2][r.theirs.clone()]);
            }
            Take::Both => {
                conflicted = true;
                write_conflict(&mut out, &text, r, options);
            }
        }
    }
    append(&mut out, &text[1][done..]);
    Merge3 {
        merged: out,
        conflicted,
    }
}

/// How many lines have to be added and removed to turn `old` into `new`: the
/// numbers of a diffstat. They are the smallest possible, except for large
/// files with little in common, where finding that takes too long.
pub fn count_changes(old: &[u8], new: &[u8]) -> (usize, usize) {
    let mut ids = BTreeMap::new();
    let old = intern(&mut ids, &split_lines(old));
    let new = intern(&mut ids, &split_lines(new));
    let mut gone = vec![false; old.len()];
    let mut added = vec![false; new.len()];
    shortest_edit(
        &old,
        &new,
        0..old.len(),
        0..new.len(),
        &mut gone,
        &mut added,
    );
    let count = |marks: Vec<bool>| marks.into_iter().filter(|m| *m).count();
    (count(added), count(gone))
}

/// Replaces each line by a number, equal lines by the same one.
fn intern<'a>(ids: &mut BTreeMap<&'a [u8], u32>, lines: &[&'a [u8]]) -> Vec<u32> {
    let mut number = |line| {
        let next = ids.len() as u32;
        *ids.entry(line).or_insert(next)
    };
    lines.iter().map(|l| number(*l)).collect()
}

/// Which version of a region goes into the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Take {
    Ours,
    Theirs,
    /// A conflict.
    Both,
}

/// A region at least one side changed: its lines in the three versions.
/// Between regions, our version and theirs are the same.
#[derive(Debug, Clone)]
struct Region {
    base: Range<usize>,
    ours: Range<usize>,
    theirs: Range<usize>,
    take: Take,
}

/// A run of lines `old` replaced by the lines `new`; one may be empty.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Edit {
    old: Range<usize>,
    new: Range<usize>,
}

/// Lines up the changes of both sides along the ancestor.
fn regions(lines: &[Vec<u32>; 3]) -> Vec<Region> {
    let [base, ours, theirs] = lines;
    let a = edits(base, ours);
    let b = edits(base, theirs);
    let (mut i, mut j) = (0, 0);
    // Where a line of the ancestor is in a side's version is its number plus
    // this, as long as the side does not change it.
    let shift = |e: Option<&Edit>| e.map_or(0, |e| e.new.end as isize - e.old.end as isize);
    let before = |list: &[Edit], at: usize| shift(at.checked_sub(1).map(|k| &list[k]));
    let place = |r: &Range<usize>, from: isize, to: isize| {
        (r.start as isize + from) as usize..(r.end as isize + to) as usize
    };

    let mut out: Vec<Region> = Vec::new();
    while i < a.len() || j < b.len() {
        let a_first = i < a.len() && b.get(j).is_none_or(|e| a[i].old.end < e.old.start);
        let b_first = j < b.len() && a.get(i).is_none_or(|e| b[j].old.end < e.old.start);
        if a_first {
            let shift = before(&b, j);
            out.push(Region {
                base: a[i].old.clone(),
                ours: a[i].new.clone(),
                theirs: place(&a[i].old, shift, shift),
                take: Take::Ours,
            });
            i += 1;
            continue;
        }
        if b_first {
            let shift = before(&a, i);
            out.push(Region {
                base: b[j].old.clone(),
                ours: place(&b[j].old, shift, shift),
                theirs: b[j].new.clone(),
                take: Take::Theirs,
            });
            j += 1;
            continue;
        }
        // They meet. Collect every further change that overlaps or touches
        // what has been collected.
        let (from_a, from_b) = (before(&a, i), before(&b, j));
        let (first_a, first_b) = (i, j);
        let mut span = a[i].old.start.min(b[j].old.start)..a[i].old.end.max(b[j].old.end);
        i += 1;
        j += 1;
        loop {
            if a.get(i).is_some_and(|e| e.old.start <= span.end) {
                span.end = span.end.max(a[i].old.end);
                i += 1;
            } else if b.get(j).is_some_and(|e| e.old.start <= span.end) {
                span.end = span.end.max(b[j].old.end);
                j += 1;
            } else {
                break;
            }
        }
        let same = i - first_a == 1
            && j - first_b == 1
            && a[first_a].old == b[first_b].old
            && ours[a[first_a].new.clone()] == theirs[b[first_b].new.clone()];
        // Where both made the same change they agree already.
        if !same {
            out.push(Region {
                ours: place(&span, from_a, before(&a, i)),
                theirs: place(&span, from_b, before(&b, j)),
                base: span,
                take: Take::Both,
            });
        }
    }
    out
}

/// Narrows every conflict down to the lines that differ between the two sides,
/// then joins conflicts hardly separated from each other. The ancestor's lines
/// are no longer attributable to the parts, and are not shown in this style.
fn refine(lines: &[Vec<u32>; 3], regions: Vec<Region>) -> Vec<Region> {
    let mut split = Vec::with_capacity(regions.len());
    for r in regions {
        if r.take != Take::Both || r.ours.is_empty() || r.theirs.is_empty() {
            split.push(r);
            continue;
        }
        let inner = edits(&lines[1][r.ours.clone()], &lines[2][r.theirs.clone()]);
        if inner.is_empty() {
            split.push(Region {
                take: Take::Ours,
                ..r
            });
            continue;
        }
        for e in inner {
            split.push(Region {
                base: r.base.clone(),
                ours: r.ours.start + e.old.start..r.ours.start + e.old.end,
                theirs: r.theirs.start + e.new.start..r.theirs.start + e.new.end,
                take: Take::Both,
            });
        }
    }
    let mut out: Vec<Region> = Vec::with_capacity(split.len());
    for r in split {
        match out.last_mut() {
            Some(last)
                if last.take == Take::Both
                    && r.take == Take::Both
                    && r.ours.start - last.ours.end <= 3 =>
            {
                last.base.end = r.base.end;
                last.ours.end = r.ours.end;
                last.theirs.end = r.theirs.end;
            }
            _ => out.push(r),
        }
    }
    out
}

/// Takes the lines both sides have at the start and at the end of a conflict
/// out of it.
fn trim_common_ends(lines: &[Vec<u32>; 3], r: &mut Region) {
    if r.take == Take::Both {
        trim_equal_ends(&lines[1], &lines[2], &mut r.ours, &mut r.theirs);
        if r.ours.is_empty() && r.theirs.is_empty() {
            r.take = Take::Ours;
        }
    }
}

/// Shortens two ranges, of `x` and `y`, by the lines they have in common at the
/// start, then at the end.
fn trim_equal_ends(x: &[u32], y: &[u32], a: &mut Range<usize>, b: &mut Range<usize>) {
    while a.start < a.end && b.start < b.end && x[a.start] == y[b.start] {
        a.start += 1;
        b.start += 1;
    }
    while a.start < a.end && b.start < b.end && x[a.end - 1] == y[b.end - 1] {
        a.end -= 1;
        b.end -= 1;
    }
}

fn append(out: &mut Vec<u8>, lines: &[&[u8]]) {
    for l in lines {
        out.extend_from_slice(l);
    }
}

/// [`append`], ending an incomplete last line so that something can follow.
fn append_closed(out: &mut Vec<u8>, lines: &[&[u8]], crlf: bool) {
    append(out, lines);
    if lines.last().is_some_and(|l| !l.ends_with(b"\n")) {
        out.extend_from_slice(if crlf { b"\r\n" } else { b"\n" });
    }
}

fn write_conflict(
    out: &mut Vec<u8>,
    text: &[Vec<&[u8]>; 3],
    r: &Region,
    options: &Merge3Options<'_>,
) {
    let crlf = uses_crlf(text, r);
    let marker = |out: &mut Vec<u8>, mark: u8, label: &[u8]| {
        out.resize(out.len() + options.marker_size, mark);
        if !label.is_empty() {
            out.push(b' ');
            out.extend_from_slice(label);
        }
        out.extend_from_slice(if crlf { b"\r\n" } else { b"\n" });
    };
    let [ours, base, theirs] = options.labels;
    marker(out, b'<', ours);
    append_closed(out, &text[1][r.ours.clone()], crlf);
    if options.style != ConflictStyle::Merge {
        marker(out, b'|', base);
        append_closed(out, &text[0][r.base.clone()], crlf);
    }
    marker(out, b'=', b"");
    append_closed(out, &text[2][r.theirs.clone()], crlf);
    marker(out, b'>', theirs);
}

/// Whether the markers of a conflict should end in CR LF: when the lines around
/// it do in the ancestor, and in the other versions if they have any.
fn uses_crlf(text: &[Vec<&[u8]>; 3], r: &Region) -> bool {
    let crlf = |lines: &[&[u8]], at: usize| -> Option<bool> {
        let at = at.saturating_sub(1);
        let line = lines.get(at)?;
        // An incomplete last line says nothing; the one before it might.
        let line = match line.ends_with(b"\n") {
            true => line,
            false => lines.get(at.checked_sub(1)?)?,
        };
        Some(line.ends_with(b"\r\n"))
    };
    crlf(&text[1], r.ours.start) != Some(false)
        && crlf(&text[2], r.theirs.start) != Some(false)
        && crlf(&text[0], r.base.start) == Some(true)
}

/// The changes that turn `old` into `new`, in order.
fn edits(old: &[u32], new: &[u32]) -> Vec<Edit> {
    let mut gone = vec![false; old.len()];
    let mut added = vec![false; new.len()];
    mark_changes(old, new, &mut gone, &mut added);
    settle(old, &mut gone, &gaps(&added));
    settle(new, &mut added, &gaps(&gone));
    // Moving a group next to a change of the other file can bring together lines
    // that are the same: those did not change after all.
    for e in collect(&gone, &added) {
        let (mut a, mut b) = (e.old.clone(), e.new.clone());
        let new_lines: BTreeSet<u32> = new[b.clone()].iter().copied().collect();
        let in_new = |l: &u32| new_lines.contains(l);
        if !old[a.clone()].iter().any(in_new) {
            continue;
        }
        gone[a.clone()].fill(false);
        added[b.clone()].fill(false);
        trim_equal_ends(old, new, &mut a, &mut b);
        // Lines the other side does not have cannot be kept, so they are left
        // out of the search.
        let old_lines: BTreeSet<u32> = old[e.old].iter().copied().collect();
        let in_old = |l: &u32| old_lines.contains(l);
        let from: Vec<usize> = a.clone().filter(|&i| in_new(&old[i])).collect();
        let to: Vec<usize> = b.clone().filter(|&j| in_old(&new[j])).collect();
        let pick = |lines: &[u32], at: &[usize]| at.iter().map(|&i| lines[i]).collect::<Vec<_>>();
        let (x, y) = (pick(old, &from), pick(new, &to));
        let (mut x_gone, mut y_added) = (vec![false; x.len()], vec![false; y.len()]);
        shortest_edit(&x, &y, 0..x.len(), 0..y.len(), &mut x_gone, &mut y_added);
        gone[a].fill(true);
        added[b].fill(true);
        for (&i, g) in from.iter().zip(x_gone) {
            gone[i] = g;
        }
        for (&j, g) in to.iter().zip(y_added) {
            added[j] = g;
        }
    }
    collect(&gone, &added)
}

/// Turns the marks on both files into a list of changes.
fn collect(gone: &[bool], added: &[bool]) -> Vec<Edit> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < gone.len() || j < added.len() {
        let (from_i, from_j) = (i, j);
        while i < gone.len() && gone[i] {
            i += 1;
        }
        while j < added.len() && added[j] {
            j += 1;
        }
        if i == from_i && j == from_j {
            i += 1;
            j += 1;
        } else {
            out.push(Edit {
                old: from_i..i,
                new: from_j..j,
            });
        }
    }
    out
}

/// For each place between two consecutive unchanged lines (and before the first
/// and after the last), whether there are changed lines. Both files have the
/// same number of unchanged lines, so these places correspond.
fn gaps(changed: &[bool]) -> Vec<bool> {
    let mut out = vec![false];
    for &c in changed {
        match c {
            true => *out.last_mut().expect("never empty") = true,
            false => out.push(false),
        }
    }
    out
}

/// Moves each group of changed lines that can be moved: a group followed by a
/// line equal to its own first line describes the same change when shifted down
/// by one (and likewise upwards). Groups that meet on the way become one. The
/// final position is the lowest, or the lowest one at which the other file has
/// changed lines too, if there is any, so that a replacement is one change.
fn settle(lines: &[u32], changed: &mut [bool], other: &[bool]) {
    let n = lines.len();
    // The group under consideration, and how many unchanged lines precede it.
    let (mut start, mut gap) = (0, 0);
    loop {
        let mut end = start;
        while end < n && changed[end] {
            end += 1;
        }
        if end > start {
            let mut top;
            let mut matched;
            loop {
                let size = end - start;
                while start > 0 && lines[start - 1] == lines[end - 1] {
                    start -= 1;
                    end -= 1;
                    changed[start] = true;
                    changed[end] = false;
                    gap -= 1;
                    while start > 0 && changed[start - 1] {
                        start -= 1;
                    }
                }
                top = end;
                matched = other[gap];
                while end < n && lines[start] == lines[end] {
                    changed[start] = false;
                    changed[end] = true;
                    start += 1;
                    end += 1;
                    gap += 1;
                    while end < n && changed[end] {
                        end += 1;
                    }
                    matched |= other[gap];
                }
                // Having absorbed another group, it may move further.
                if end - start == size {
                    break;
                }
            }
            if end != top && matched {
                while !other[gap] {
                    start -= 1;
                    end -= 1;
                    changed[start] = true;
                    changed[end] = false;
                    gap -= 1;
                }
            }
        }
        if end >= n {
            return;
        }
        start = end + 1;
        gap += 1;
    }
}

/// A line that occurs more often than this in a region is never what the
/// region is split at.
const MAX_OCCURRENCES: usize = 64;

/// Marks the lines of `old` and `new` that are not common to both, by the
/// histogram method (see the [module docs](self)).
fn mark_changes(old: &[u32], new: &[u32], gone: &mut [bool], added: &mut [bool]) {
    // The regions still to be compared. A list rather than recursion: the depth
    // is up to the input.
    let mut todo = vec![(0..old.len(), 0..new.len())];
    while let Some((a, b)) = todo.pop() {
        if a.is_empty() || b.is_empty() {
            gone[a].fill(true);
            added[b].fill(true);
            continue;
        }
        match split_point(old, new, &a, &b) {
            Split::At(x, y) => {
                todo.push((x.end..a.end, y.end..b.end));
                todo.push((a.start..x.start, b.start..y.start));
            }
            Split::NothingCommon => {
                gone[a].fill(true);
                added[b].fill(true);
            }
            Split::OnlyFrequent => {
                shortest_edit(old, new, a, b, gone, added);
            }
        }
    }
}

/// How [`mark_changes`] continues with a region.
enum Split {
    /// These equal runs of lines stay as they are.
    At(Range<usize>, Range<usize>),
    NothingCommon,
    /// All common lines occur more than [`MAX_OCCURRENCES`] times.
    OnlyFrequent,
}

/// The run of common lines a region is split at: of all that contain the
/// line occurring least often in `old`, the longest, and of these the first.
fn split_point(old: &[u32], new: &[u32], a: &Range<usize>, b: &Range<usize>) -> Split {
    let mut places: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for i in a.clone() {
        places.entry(old[i]).or_default().push(i);
    }
    // How often each line of the region occurs, by position.
    let mut count = vec![0; a.len()];
    for at in places.values() {
        for &i in at {
            count[i - a.start] = at.len();
        }
    }
    let mut best: Option<(Range<usize>, Range<usize>)> = None;
    let mut rarest = MAX_OCCURRENCES + 1;
    let mut any_common = false;
    let mut j = b.start;
    while j < b.end {
        let mut next = j + 1;
        let Some(at) = places.get(&new[j]) else {
            j = next;
            continue;
        };
        any_common = true;
        if at.len() > rarest {
            j = next;
            continue;
        }
        // Occurrences inside the last run looked at would give it again.
        let mut covered = a.start;
        for &i in at {
            if i < covered {
                continue;
            }
            let (mut from, mut from_new) = (i, j);
            let mut count_here = at.len();
            while from > a.start && from_new > b.start && old[from - 1] == new[from_new - 1] {
                from -= 1;
                from_new -= 1;
                count_here = count_here.min(count[from - a.start]);
            }
            let (mut to, mut to_new) = (i + 1, j + 1);
            while to < a.end && to_new < b.end && old[to] == new[to_new] {
                count_here = count_here.min(count[to - a.start]);
                to += 1;
                to_new += 1;
            }
            next = next.max(to_new);
            covered = to;
            let longer = best.as_ref().is_none_or(|(x, _)| to - from > x.len());
            if longer || count_here < rarest {
                best = Some((from..to, from_new..to_new));
                rarest = count_here;
            }
        }
        j = next;
    }
    match best {
        Some((x, y)) => Split::At(x, y),
        None if any_common => Split::OnlyFrequent,
        None => Split::NothingCommon,
    }
}

/// Marks a smallest set of changed lines between two regions, by Myers'
/// O(ND) algorithm in its linear-space form: find where a shortest edit path
/// passes the middle by searching from both ends at once, then do the same on
/// either side of it.
fn shortest_edit(
    old: &[u32],
    new: &[u32],
    a: Range<usize>,
    b: Range<usize>,
    gone: &mut [bool],
    added: &mut [bool],
) {
    let mut todo = vec![(a, b)];
    while let Some((mut a, mut b)) = todo.pop() {
        trim_equal_ends(old, new, &mut a, &mut b);
        if a.is_empty() || b.is_empty() {
            gone[a].fill(true);
            added[b].fill(true);
            continue;
        }
        let (x, y) = middle(&old[a.clone()], &new[b.clone()]);
        let (x, y) = (a.start + x, b.start + y);
        todo.push((x..a.end, y..b.end));
        todo.push((a.start..x, b.start..y));
    }
}

/// How many edits [`middle`] looks ahead from either end.
const MAX_SEARCH: isize = 1024;

/// A point on a shortest edit path between `a` and `b`, neither of which is
/// empty and which share neither their first nor their last line. When
/// the shortest path is too expensive to find, a point on some path. It is never
/// a corner, which would leave the whole problem to be solved again.
fn middle(a: &[u32], b: &[u32]) -> (usize, usize) {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let delta = n - m;
    // Searching on would find a shorter path, but not in a reasonable time.
    let limit = ((n + m + 1) / 2).min(MAX_SEARCH);
    let at = |k: isize| (k + limit + 1) as usize;
    let size = (2 * limit + 3) as usize;
    // Furthest reaching x per diagonal, from the start and (as a distance)
    // from the end.
    let mut forward = vec![0isize; size];
    let mut backward = vec![0isize; size];
    for d in 0..=limit {
        for k in (-d..=d).step_by(2) {
            let down = k == -d || (k != d && forward[at(k - 1)] < forward[at(k + 1)]);
            let mut x = match down {
                true => forward[at(k + 1)],
                false => forward[at(k - 1)] + 1,
            };
            let mut y = x - k;
            while x < n && y < m && x >= 0 && y >= 0 && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            forward[at(k)] = x;
            let mirrored = delta - k;
            if delta % 2 != 0
                && mirrored.abs() < d
                && x <= n
                && y <= m
                && x + backward[at(mirrored)] >= n
            {
                return (x as usize, y as usize);
            }
        }
        for k in (-d..=d).rev().step_by(2) {
            let down = k == -d || (k != d && backward[at(k - 1)] < backward[at(k + 1)]);
            let mut x = match down {
                true => backward[at(k + 1)],
                false => backward[at(k - 1)] + 1,
            };
            let mut y = x - k;
            while x < n
                && y < m
                && x >= 0
                && y >= 0
                && a[(n - 1 - x) as usize] == b[(m - 1 - y) as usize]
            {
                x += 1;
                y += 1;
            }
            backward[at(k)] = x;
            let mirrored = delta - k;
            if delta % 2 == 0
                && mirrored.abs() <= d
                && x <= n
                && y <= m
                && x + forward[at(mirrored)] >= n
            {
                return ((n - x) as usize, (m - y) as usize);
            }
        }
    }
    // Given up: continue from the point closest to the end.
    let reached = (-limit..=limit)
        .step_by(2)
        .map(|k| (forward[at(k)], forward[at(k)] - k))
        .filter(|&(x, y)| x <= n && (0..=m).contains(&y) && x + y < n + m)
        .max_by_key(|(x, y)| x + y);
    reached.map_or((a.len(), 0), |(x, y)| (x as usize, y as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::String;

    fn merge(base: &str, ours: &str, theirs: &str, options: &Merge3Options<'_>) -> (String, bool) {
        let m = merge3_with(base.as_bytes(), ours.as_bytes(), theirs.as_bytes(), options);
        (String::from_utf8(m.merged).unwrap(), m.conflicted)
    }

    /// One line per character.
    fn text(s: &str) -> String {
        s.chars().flat_map(|c| [c, '\n']).collect()
    }

    /// A small deterministic generator (xorshift).
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    #[test]
    fn touching_changes_conflict() {
        let o = Merge3Options::new();
        assert!(merge(&text("ab"), &text("Ab"), &text("aB"), &o).1);
        assert_eq!(
            merge(&text("axb"), &text("Axb"), &text("axB"), &o),
            (text("AxB"), false)
        );
    }

    #[test]
    fn styles() {
        let (b, a, c) = (text("123"), text("stAuvwx"), text("stBuvwx"));
        let o = Merge3Options::new().with_labels(b"HEAD", b"", b"side");
        let conflict = "<<<<<<< HEAD\nA\n=======\nB\n>>>>>>> side\n";
        assert_eq!(
            merge(&b, &a, &c, &o).0,
            format!("s\nt\n{conflict}u\nv\nw\nx\n")
        );
        let z = o.with_style(ConflictStyle::ZDiff3);
        assert_eq!(
            merge(&b, &a, &c, &z).0,
            "s\nt\n<<<<<<< HEAD\nA\n|||||||\n1\n2\n3\n=======\nB\n>>>>>>> side\nu\nv\nw\nx\n"
        );
        let d = o.with_style(ConflictStyle::Diff3).with_marker_size(3);
        assert_eq!(
            merge("1\n", "2", "3", &d).0,
            "<<< HEAD\n2\n|||\n1\n===\n3\n>>> side\n"
        );
        assert_eq!(
            merge("1\n", "2", "3", &o.with_union(true)),
            ("2\n3".into(), false)
        );
    }

    #[test]
    fn markers_follow_the_line_endings() {
        let o = Merge3Options::new();
        let (m, _) = merge("a\r\nx\r\n", "a\r\nb\r\n", "a\r\nc\r\n", &o);
        assert_eq!(
            m,
            "a\r\n<<<<<<< ours\r\nb\r\n=======\r\nc\r\n>>>>>>> theirs\r\n"
        );
    }

    #[test]
    fn edits_reproduce_the_new_version() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for round in 0..2000 {
            let letters = [2, 4, 40][round % 3];
            let mut make = |max| -> Vec<u32> {
                let n = rng.below(max);
                (0..n).map(|_| rng.below(letters) as u32).collect()
            };
            // The long ones are repetitive enough for the fallback, and the
            // longest too much so for an exact answer.
            let max = match round {
                0..3 => 12_000,
                _ if round % 10 == 0 => 400,
                _ => 20,
            };
            let (a, b) = (make(max), make(max));
            let mut rebuilt = Vec::new();
            let mut at = 0;
            for e in edits(&a, &b) {
                rebuilt.extend_from_slice(&a[at..e.old.start]);
                rebuilt.extend_from_slice(&b[e.new]);
                at = e.old.end;
            }
            rebuilt.extend_from_slice(&a[at..]);
            assert_eq!(rebuilt, b, "{a:?}");
        }
    }

    #[test]
    fn the_fallback_is_minimal() {
        let mut rng = Rng(42);
        for _ in 0..500 {
            let mut make = || -> Vec<u32> {
                let n = rng.below(12);
                (0..n).map(|_| rng.below(3) as u32).collect()
            };
            let (a, b) = (make(), make());
            let mut gone = vec![false; a.len()];
            let mut added = vec![false; b.len()];
            shortest_edit(&a, &b, 0..a.len(), 0..b.len(), &mut gone, &mut added);
            let mut lcs = vec![vec![0; b.len() + 1]; a.len() + 1];
            for i in (0..a.len()).rev() {
                for j in (0..b.len()).rev() {
                    lcs[i][j] = match a[i] == b[j] {
                        true => lcs[i + 1][j + 1] + 1,
                        false => lcs[i + 1][j].max(lcs[i][j + 1]),
                    };
                }
            }
            let kept = gone.iter().filter(|g| !**g).count();
            assert_eq!(kept, lcs[0][0], "{a:?} {b:?}");
        }
    }
}
