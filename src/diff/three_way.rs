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
//! very frequent falls back to the search [`crate::diff`] uses throughout
//! (Myers' linear-space algorithm). Each group of changed lines that could be moved up
//! or down without changing the meaning (an added blank line next to another)
//! is then moved down as far as it goes, or to where the other file has a change
//! as well.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use super::{Algorithm, runs, search, slide, split_lines};

/// The result of a three-way line merge.
pub struct Merge3 {
    /// The merged bytes (with conflict markers where `conflicted` is true).
    pub merged: Vec<u8>,
    /// Whether any region conflicted (both sides changed the same base region
    /// differently).
    pub conflicted: bool,
    /// Number of unresolved regions in the output.
    pub conflicts: usize,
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

/// Which side wins a content conflict. Clean edits on either side survive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Favor {
    /// Prefer our side in a conflicting region.
    Ours,
    /// Prefer their side in a conflicting region.
    Theirs,
}

/// Settings for [`merge3_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Merge3Options<'a> {
    /// Algorithm to compare each side with the ancestor.
    pub algorithm: Algorithm,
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
    /// Resolve conflicting regions in favor of one side.
    pub favor: Option<Favor>,
}

impl Default for Merge3Options<'_> {
    fn default() -> Self {
        Merge3Options {
            algorithm: Algorithm::Histogram,
            style: ConflictStyle::default(),
            labels: [b"ours", b"base", b"theirs"],
            marker_size: 7,
            union: false,
            favor: None,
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

    /// Sets [`favor`](Self::favor).
    pub fn with_favor(mut self, favor: Option<Favor>) -> Self {
        self.favor = favor;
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

    let mut regions = regions(&lines, options.algorithm);
    match options.style {
        ConflictStyle::Merge => regions = refine(&lines, regions, options.algorithm),
        ConflictStyle::Diff3 => {}
        ConflictStyle::ZDiff3 => {
            for r in &mut regions {
                trim_common_ends(&lines, r);
            }
        }
    }

    let mut out = Vec::with_capacity(ours.len().max(theirs.len()));
    let mut conflicts = 0;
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
            Take::Both if options.favor == Some(Favor::Ours) => {
                append(&mut out, &text[1][r.ours.clone()])
            }
            Take::Both if options.favor == Some(Favor::Theirs) => {
                append(&mut out, &text[2][r.theirs.clone()])
            }
            Take::Both => {
                conflicts += 1;
                write_conflict(&mut out, &text, r, options);
            }
        }
    }
    append(&mut out, &text[1][done..]);
    Merge3 {
        merged: out,
        conflicted: conflicts != 0,
        conflicts,
    }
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
fn regions(lines: &[Vec<u32>; 3], algorithm: Algorithm) -> Vec<Region> {
    let [base, ours, theirs] = lines;
    let a = edits(base, ours, algorithm);
    let b = edits(base, theirs, algorithm);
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
fn refine(lines: &[Vec<u32>; 3], regions: Vec<Region>, algorithm: Algorithm) -> Vec<Region> {
    let mut split = Vec::with_capacity(regions.len());
    for r in regions {
        if r.take != Take::Both || r.ours.is_empty() || r.theirs.is_empty() {
            split.push(r);
            continue;
        }
        let inner = edits(
            &lines[1][r.ours.clone()],
            &lines[2][r.theirs.clone()],
            algorithm,
        );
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
fn edits(old: &[u32], new: &[u32], algorithm: Algorithm) -> Vec<Edit> {
    let mut gone = vec![false; old.len()];
    let mut added = vec![false; new.len()];
    match algorithm {
        Algorithm::Histogram => mark_changes(old, new, &mut gone, &mut added),
        Algorithm::Patience => super::patience::mark_changes(old, new, &mut gone, &mut added),
        Algorithm::Myers | Algorithm::Minimal => {
            let changed = search(old, new, algorithm == Algorithm::Minimal);
            (gone, added) = (changed.old, changed.new);
        }
    }
    slide(None, old, &mut gone, &added);
    slide(None, new, &mut added, &gone);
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
    (runs(gone, added).into_iter())
        .map(|c| Edit {
            old: c.old..c.old + c.old_len,
            new: c.new..c.new + c.new_len,
        })
        .collect()
}

/// A line that occurs more often than this in a region is never what the
/// region is split at.
const MAX_OCCURRENCES: usize = 64;

/// Marks the lines of `old` and `new` that are not common to both, by the
/// histogram method (see the [module docs](self)).
pub(super) fn mark_changes(old: &[u32], new: &[u32], gone: &mut [bool], added: &mut [bool]) {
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

/// Marks a smallest set of changed lines between two regions (or nearly, if
/// that takes too long), by the search of [`crate::diff`].
///
/// The sides change places for it. That finds a script of the same length, but
/// where there are several, the one git's merge uses.
fn shortest_edit(
    old: &[u32],
    new: &[u32],
    a: Range<usize>,
    b: Range<usize>,
    gone: &mut [bool],
    added: &mut [bool],
) {
    let changed = search(&new[b.clone()], &old[a.clone()], false);
    gone[a].copy_from_slice(&changed.new);
    added[b].copy_from_slice(&changed.old);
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
            for e in edits(&a, &b, Algorithm::Histogram) {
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
