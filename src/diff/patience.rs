//! Patience diff. A longest increasing subsequence of lines unique on
//! both sides supplies anchors. Repeat in each gap, falling back to Myers
//! where there are no unique lines.

use super::{BTreeMap, Vec, search};
use alloc::vec;

pub(super) fn mark_changes(old: &[u32], new: &[u32], gone: &mut [bool], added: &mut [bool]) {
    let mut work = vec![(0..old.len(), 0..new.len())];
    while let Some((a, b)) = work.pop() {
        if a.is_empty() || b.is_empty() {
            gone[a].fill(true);
            added[b].fill(true);
            continue;
        }
        // usize::MAX marks duplicates. Keep positions in the original
        // buffers to avoid copying the lines for every subproblem.
        let mut positions = BTreeMap::new();
        for i in a.clone() {
            positions
                .entry(old[i])
                .and_modify(|p: &mut (usize, Option<usize>)| p.0 = usize::MAX)
                .or_insert((i, None));
        }
        let mut shared = false;
        for j in b.clone() {
            if let Some((_, at)) = positions.get_mut(&new[j]) {
                shared = true;
                *at = Some(if at.is_some() { usize::MAX } else { j });
            }
        }
        if !shared {
            gone[a].fill(true);
            added[b].fill(true);
            continue;
        }
        // Each tail is the smallest possible final position on the right
        // for a sequence of the corresponding length on the left.
        let mut tails: Vec<usize> = Vec::new();
        let mut nodes: Vec<(usize, usize, Option<usize>)> = Vec::new();
        for i in a.clone() {
            let (pos, Some(j)) = positions[&old[i]] else {
                continue;
            };
            if pos != i || j == usize::MAX {
                continue;
            }
            let n = tails.partition_point(|&k| nodes[k].1 < j);
            let prev = n.checked_sub(1).map(|k| tails[k]);
            let next = nodes.len();
            nodes.push((i, j, prev));
            if n == tails.len() {
                tails.push(next);
            } else {
                tails[n] = next;
            }
        }
        let Some(mut k) = tails.last().copied() else {
            let changed = search(&old[a.clone()], &new[b.clone()], false);
            gone[a].copy_from_slice(&changed.old);
            added[b].copy_from_slice(&changed.new);
            continue;
        };
        let mut anchors = Vec::with_capacity(tails.len() + 1);
        anchors.push((a.end, b.end));
        loop {
            let (i, j, prev) = nodes[k];
            anchors.push((i, j));
            let Some(prev) = prev else {
                break;
            };
            k = prev;
        }
        let (mut x, mut y) = (a.start, b.start);
        for (mut i, mut j) in anchors.into_iter().rev() {
            let next = (i + 1, j + 1);
            while i > x && j > y && old[i - 1] == new[j - 1] {
                i -= 1;
                j -= 1;
            }
            while x < i && y < j && old[x] == new[y] {
                x += 1;
                y += 1;
            }
            if x < i || y < j {
                work.push((x..i, y..j));
            }
            (x, y) = next;
        }
    }
}
