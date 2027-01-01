//! Align two patch series. Remove identical patches before allocating
//! the cost matrix. Only unmatched patches need pairwise comparisons.
use super::*;

// Count the lines in a unified diff without formatting every candidate.
// The normalized patches always end on a line boundary.
fn cost(left: &[&[u8]], right: &[&[u8]]) -> i64 {
    let opts = HunkOptions::default();
    let mut total = 0;
    let mut end = None;
    for edit in puregit::diff::edits(left, right, &opts) {
        let start = edit.old.start.saturating_sub(opts.context);
        let stop = left.len().min(edit.old.end + opts.context);
        total += edit.new.len()
            + match end {
                Some(previous) if previous >= start => stop - previous,
                _ => 1 + stop - start,
            };
        end = Some(stop);
    }
    total as i64
}

// Rectangular Hungarian algorithm. Rows are old patches and columns
// are new patches followed by one dummy column per possible deletion.
// Subtracting the cost of creating a new patch from its column makes
// leaving that column unused equivalent to adding the patch separately.
fn solve(rows: usize, cols: usize, costs: &[i64]) -> Vec<usize> {
    let n = rows + cols;
    let mut u = vec![0i64; rows + 1];
    let mut v = vec![0i64; n + 1];
    let mut matching = vec![0; n + 1];
    let mut previous = vec![0; n + 1];
    for i in 1..=rows {
        matching[0] = i;
        let mut seen = vec![false; n + 1];
        let mut slack = vec![i64::MAX; n + 1];
        let mut at = 0;
        loop {
            seen[at] = true;
            let row = matching[at];
            let mut delta = i64::MAX;
            let mut next = 0;
            for j in 1..=n {
                if seen[j] {
                    continue;
                }
                let value = if j <= cols {
                    costs[(row - 1) * cols + j - 1]
                } else {
                    0
                };
                let reduced = value - u[row] - v[j];
                if reduced < slack[j] {
                    slack[j] = reduced;
                    previous[j] = at;
                }
                // Prefer a free column on ties, avoiding long chains
                // through dummy columns for unrelated commits.
                if slack[j] < delta
                    || (slack[j] == delta && matching[next] != 0 && matching[j] == 0)
                {
                    delta = slack[j];
                    next = j;
                }
            }
            for j in 0..=n {
                if seen[j] {
                    u[matching[j]] += delta;
                    v[j] -= delta;
                } else {
                    slack[j] -= delta;
                }
            }
            at = next;
            if matching[at] == 0 {
                break;
            }
        }
        while at != 0 {
            let next = previous[at];
            matching[at] = matching[next];
            at = next;
        }
    }
    matching[1..=cols].to_vec()
}

fn quantity(n: u64) -> String {
    if n < 1024 {
        return format!("{n} byte{}", if n == 1 { "" } else { "s" });
    }
    let unit = if n < 1 << 20 {
        (1024, "KiB")
    } else if n < 1 << 30 {
        (1 << 20, "MiB")
    } else {
        (1 << 30, "GiB")
    };
    format!("{:.2} {}", n as f64 / unit.0 as f64, unit.1)
}

pub(super) fn pair(a: &[Patch], b: &[Patch], opts: &Options) -> Result<Vec<Option<usize>>, Fail> {
    let n = (a.len() + b.len()) as u64;
    let bytes = n.saturating_mul(n).saturating_mul(4);
    if bytes > opts.limit {
        return Err(format!("range-diff: unable to compute the range-diff, since it exceeds the maximum memory for the cost matrix: {} ({bytes} bytes) needed, limited to {} ({} bytes)",quantity(bytes),quantity(opts.limit),opts.limit).into());
    }
    let mut by_patch = std::collections::HashMap::<_, Vec<_>>::new();
    for (i, item) in a.iter().enumerate() {
        by_patch.entry(item.key()).or_default().push(i);
    }
    let mut used = vec![false; a.len()];
    let mut result = vec![None; b.len()];
    let mut right = Vec::new();
    for (j, item) in b.iter().enumerate() {
        if let Some(i) = by_patch.get_mut(item.key()).and_then(Vec::pop) {
            result[j] = Some(i);
            used[i] = true;
        } else {
            right.push(j);
        }
    }
    let left: Vec<_> = (0..a.len()).filter(|&i| !used[i]).collect();
    if left.is_empty() || right.is_empty() {
        return Ok(result);
    }
    let creation = |p: &Patch| (p.size as i64).saturating_mul(opts.factor as i64) / 100;
    let anchored = used.contains(&true);
    let duplicates: std::collections::HashSet<_> = a
        .iter()
        .zip(used)
        .filter(|(_, taken)| *taken)
        .map(|(patch, _)| patch.key())
        .collect();
    fn split<'a>(
        patches: &'a [Patch],
        which: &[usize],
        creation: impl Fn(&Patch) -> i64,
    ) -> Vec<(i64, Vec<&'a [u8]>)> {
        which
            .iter()
            .map(|&i| {
                (
                    creation(&patches[i]),
                    patches[i]
                        .diff()
                        .split_inclusive(|&b| b == b'\n')
                        .collect::<Vec<_>>(),
                )
            })
            .collect()
    }
    let mut costs = Vec::new();
    costs
        .try_reserve_exact(left.len().saturating_mul(right.len()))
        .map_err(|_| "range-diff: cannot allocate cost matrix")?;
    let old = split(a, &left, creation);
    let new = split(b, &right, creation);
    for (&i, (delete, x)) in left.iter().zip(&old) {
        for (&j, (add, y)) in right.iter().zip(&new) {
            if x.is_empty() || y.is_empty() {
                costs.push(1);
                continue;
            }
            let delta = cost(x, y) - (add + delete);
            // Once exact pairs anchor the series, resolve equal costs
            // in favour of distinct deletions and additions.
            costs.push(
                if delta == 0
                    && anchored
                    && !duplicates.contains(a[i].key())
                    && !duplicates.contains(b[j].key())
                {
                    1
                } else {
                    delta
                },
            );
        }
    }
    for (&j, row) in right.iter().zip(solve(left.len(), right.len(), &costs)) {
        if row > 0 {
            result[j] = Some(left[row - 1]);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pairing_finds_global_minimum_with_unmatched_patches() {
        assert_eq!(solve(3, 2, &[-4, -3, -8, 5, 10, 7]), vec![2, 1]);
        assert_eq!(solve(2, 3, &[-5, 1, 1, -4, 4, 4]), vec![1, 0, 0]);
    }
}
