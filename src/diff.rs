//! Textual line diffs (unified format).
//!
//! Given two byte buffers, [`unified`] produces a `git diff`-style unified diff:
//! the lines are compared by an LCS (longest-common-subsequence) so the result
//! is a minimal-ish set of insertions and deletions, grouped into `@@ … @@`
//! hunks with surrounding context. This is the engine behind `git diff` for
//! file contents; it is `no_std` (operates on byte slices) and makes no
//! assumption that the input is UTF-8.
//!
//! [`combined`] compares one buffer with several older versions of it at once
//! and produces the `@@@ … @@@` hunks git shows for merge commits
//! (`git show`, `git diff --cc`).
//!
//! The LCS is computed with the classic O(n·m) dynamic-programming table, which
//! is simple and exact; switching to Myers' O(nd) algorithm for very large
//! inputs is a possible later optimization.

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

/// Computes the line-level edit script between `old` and `new` via LCS.
/// Returns `(op, line)` pairs in output order.
fn line_ops<'a>(old: &[&'a [u8]], new: &[&'a [u8]]) -> Vec<(Op, &'a [u8])> {
    let (n, m) = (old.len(), new.len());
    // lcs[i][j] = length of the LCS of old[i..] and new[j..].
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if old[i] == new[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }

    let mut ops = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            ops.push((Op::Equal, old[i]));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            ops.push((Op::Delete, old[i]));
            i += 1;
        } else {
            ops.push((Op::Insert, new[j]));
            j += 1;
        }
    }
    while i < n {
        ops.push((Op::Delete, old[i]));
        i += 1;
    }
    while j < m {
        ops.push((Op::Insert, new[j]));
        j += 1;
    }
    ops
}

/// Produces a unified diff of `old` vs `new` with `context` lines of context,
/// labeled `--- old_name` / `+++ new_name`. Returns an empty string when the
/// inputs are identical.
pub fn unified(old: &[u8], new: &[u8], old_name: &str, new_name: &str, context: usize) -> String {
    if old == new {
        return String::new();
    }
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = line_ops(&old_lines, &new_lines);

    // Group the ops into hunks: runs of changes plus `context` equal lines
    // around them, merging hunks whose context windows overlap.
    let mut hunks: Vec<(usize, usize)> = Vec::new(); // (start, end) indices into ops
    let mut idx = 0;
    while idx < ops.len() {
        if ops[idx].0 == Op::Equal {
            idx += 1;
            continue;
        }
        // A change run begins; extend it to include changes separated by <=
        // 2*context equal lines.
        let mut start = idx;
        let mut equal_run = 0;
        let mut end = idx;
        let mut k = idx;
        while k < ops.len() {
            if ops[k].0 == Op::Equal {
                equal_run += 1;
                if equal_run > 2 * context {
                    break;
                }
            } else {
                equal_run = 0;
                end = k;
            }
            k += 1;
        }
        // Trim leading/trailing context to `context`.
        start = start.saturating_sub(context);
        let trail = (end + context + 1).min(ops.len());
        // Skip leading equals beyond context already handled by start clamp.
        let _ = &mut start;
        hunks.push((start, trail));
        idx = trail;
    }

    let mut out = String::new();
    out.push_str(&format!("--- {old_name}\n+++ {new_name}\n"));

    for (start, end) in hunks {
        // Compute the 1-based old/new line numbers at `start`.
        let (mut old_no, mut new_no) = (1usize, 1usize);
        for (op, _) in &ops[..start] {
            match op {
                Op::Equal => {
                    old_no += 1;
                    new_no += 1;
                }
                Op::Delete => old_no += 1,
                Op::Insert => new_no += 1,
            }
        }
        let (mut old_count, mut new_count) = (0usize, 0usize);
        for (op, _) in &ops[start..end] {
            match op {
                Op::Equal => {
                    old_count += 1;
                    new_count += 1;
                }
                Op::Delete => old_count += 1,
                Op::Insert => new_count += 1,
            }
        }
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            hunk_range(old_no, old_count),
            hunk_range(new_no, new_count)
        ));
        for (op, line) in &ops[start..end] {
            let prefix = match op {
                Op::Equal => ' ',
                Op::Delete => '-',
                Op::Insert => '+',
            };
            out.push(prefix);
            out.push_str(&String::from_utf8_lossy(line));
            if !line.ends_with(b"\n") {
                out.push('\n');
                out.push_str("\\ No newline at end of file\n");
            }
        }
    }
    out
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
    for (op, line) in line_ops(&new, &known) {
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
/// As in git, a missing newline at the end of a file is not marked.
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

/// The matched line-index pairs `(base_idx, other_idx)` of the LCS of `base`
/// and `other` — the lines that are unchanged between them, in order.
fn matches<'a>(base: &[&'a [u8]], other: &[&'a [u8]]) -> Vec<(usize, usize)> {
    let ops = line_ops(base, other);
    let mut pairs = Vec::new();
    let (mut bi, mut oi) = (0usize, 0usize);
    for (op, _) in ops {
        match op {
            Op::Equal => {
                pairs.push((bi, oi));
                bi += 1;
                oi += 1;
            }
            Op::Delete => bi += 1, // in base only
            Op::Insert => oi += 1, // in other only
        }
    }
    pairs
}

/// The result of a three-way line merge.
pub struct Merge3 {
    /// The merged bytes (with conflict markers where `conflicted` is true).
    pub merged: Vec<u8>,
    /// Whether any region conflicted (both sides changed the same base region
    /// differently).
    pub conflicted: bool,
}

/// Performs a three-way line merge of `ours` and `theirs` against their common
/// `base` (the diff3 algorithm). Regions changed on only one side are taken from
/// that side; regions changed identically on both are taken once; regions
/// changed differently on both are emitted as a conflict bracketed by
/// `<<<<<<< ours` / `=======` / `>>>>>>> theirs` markers.
pub fn merge3(base: &[u8], ours: &[u8], theirs: &[u8]) -> Merge3 {
    let base_l = split_lines(base);
    let ours_l = split_lines(ours);
    let theirs_l = split_lines(theirs);

    // base line index → matched index on each side (unchanged lines).
    let ours_of: alloc::collections::BTreeMap<usize, usize> =
        matches(&base_l, &ours_l).into_iter().collect();
    let theirs_of: alloc::collections::BTreeMap<usize, usize> =
        matches(&base_l, &theirs_l).into_iter().collect();

    // Anchors: base lines unchanged on BOTH sides, in order, plus a terminal
    // sentinel at the ends of all three sequences.
    let mut anchors: Vec<(usize, usize, usize)> = Vec::new();
    for (&bi, &oi) in &ours_of {
        if let Some(&ti) = theirs_of.get(&bi) {
            anchors.push((bi, oi, ti));
        }
    }
    anchors.push((base_l.len(), ours_l.len(), theirs_l.len()));

    let mut merged = Vec::new();
    let mut conflicted = false;
    let (mut pb, mut po, mut pt) = (0usize, 0usize, 0usize);

    for (bi, oi, ti) in anchors {
        let base_region = &base_l[pb..bi];
        let ours_region = &ours_l[po..oi];
        let theirs_region = &theirs_l[pt..ti];

        if ours_region == theirs_region {
            append_lines(&mut merged, ours_region);
        } else if ours_region == base_region {
            append_lines(&mut merged, theirs_region); // only theirs changed
        } else if theirs_region == base_region {
            append_lines(&mut merged, ours_region); // only ours changed
        } else {
            conflicted = true;
            merged.extend_from_slice(b"<<<<<<< ours\n");
            append_lines(&mut merged, ours_region);
            merged.extend_from_slice(b"=======\n");
            append_lines(&mut merged, theirs_region);
            merged.extend_from_slice(b">>>>>>> theirs\n");
        }

        // Emit the anchor line itself (skip the terminal sentinel).
        if bi < base_l.len() {
            merged.extend_from_slice(base_l[bi]);
        }
        pb = bi + 1;
        po = oi + 1;
        pt = ti + 1;
    }

    Merge3 { merged, conflicted }
}

fn append_lines(out: &mut Vec<u8>, lines: &[&[u8]]) {
    for l in lines {
        out.extend_from_slice(l);
    }
}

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
