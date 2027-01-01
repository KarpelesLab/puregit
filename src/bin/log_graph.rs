//! Topological ordering and ASCII graph output for revision walks.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Order {
    Topo,
    Date,
    Author,
}

pub(super) type Children = BTreeMap<ObjectId, Vec<ObjectId>>;

/// Parents cannot enter the ready queue until every child has been
/// processed. Topo order continues with the most recently opened branch.
/// Date order chooses the newest ready commit, preserving ties.
pub(super) fn ordered(
    walk: &mut LogWalk<'_>,
    order: Option<Order>,
    children: &mut Children,
) -> Result<Vec<(ObjectId, Commit)>, Fail> {
    ordered_with(walk, order, children, |_, _| {})
}

pub(super) fn ordered_with(
    walk: &mut LogWalk<'_>,
    order: Option<Order>,
    children: &mut Children,
    mut visit: impl FnMut(ObjectId, &Commit),
) -> Result<Vec<(ObjectId, Commit)>, Fail> {
    let mut commits = Vec::new();
    while let Some((id, c)) = walk.next()? {
        visit(id, &c);
        for p in c
            .parents
            .iter()
            .take(if walk.first_parent { 1 } else { usize::MAX })
        {
            children.entry(*p).or_default().push(id);
        }
        commits.push((id, c));
    }
    let Some(order) = order else {
        return Ok(commits);
    };
    let mut pending = BTreeMap::new();
    let mut ready = std::collections::BinaryHeap::new();
    let mut serial = 0i64;
    let mut push = |ready: &mut std::collections::BinaryHeap<_>, id: ObjectId, c: &Commit| {
        serial += 1;
        ready.push(match order {
            Order::Topo => (serial, 0, id),
            Order::Date => (c.committer.time, -serial, id),
            Order::Author => (c.author.time, -serial, id),
        });
    };
    if order == Order::Topo {
        commits.reverse();
    }
    for (id, c) in commits {
        let n = children.get(&id).map_or(0, Vec::len);
        if n == 0 {
            push(&mut ready, id, &c);
        }
        pending.insert(id, (n, c));
    }
    let mut ordered = Vec::with_capacity(pending.len());
    while let Some((_, _, id)) = ready.pop() {
        let (_, c) = pending.remove(&id).unwrap();
        for p in c
            .parents
            .iter()
            .take(if walk.first_parent { 1 } else { usize::MAX })
        {
            if let Some((n, parent)) = pending.get_mut(p) {
                *n -= 1;
                if *n == 0 {
                    push(&mut ready, *p, parent);
                }
            }
        }
        ordered.push((id, c));
    }
    if !pending.is_empty() {
        return Err("cycle in commit history".into());
    }
    Ok(ordered)
}

#[derive(Default)]
pub(super) struct Graph {
    // Each open column points to the next ancestor on that line of history.
    columns: Vec<ObjectId>,
    collapsing: Option<usize>,
}

impl Graph {
    pub(super) fn print(
        &mut self,
        out: &mut impl Write,
        id: ObjectId,
        parents: &[ObjectId],
        mut text: &[u8],
        mark: u8,
    ) -> CmdResult {
        let bars = |n: usize| b"| ".repeat(n);
        let col = self
            .columns
            .iter()
            .position(|v| *v == id)
            .unwrap_or_else(|| {
                self.columns.push(id);
                self.columns.len() - 1
            });
        let old = self.columns.len();
        let mut next = Vec::new();
        for (i, &other) in self.columns.iter().enumerate() {
            let targets = if i == col {
                parents
            } else {
                std::slice::from_ref(&other)
            };
            for &p in targets {
                if !next.contains(&p) {
                    next.push(p);
                }
            }
        }
        let width = old.max(next.len());
        if let Some(rest) = text.strip_prefix(b"\n") {
            let mut padding = bars(old);
            padding.resize(2 * width, b' ');
            out.write_all(&padding)?;
            writeln!(out)?;
            text = rest;
        }
        let mut first = bars(old);
        if let Some(at) = self.collapsing.take()
            && at < old
            && at > col
        {
            first[2 * at] = b'/';
        }
        first[2 * col] = mark;
        first.resize(2 * width, b' ');
        if parents.len() > 2 {
            let end = (2 * (col + parents.len() - 2)).min(first.len() - 1);
            first[2 * col + 1..end].fill(b'-');
            first[end] = b'.';
        }
        let mut continuation = bars(next.len());
        continuation.resize(2 * width, b' ');
        let mut transition = None;
        if parents.len() > 1 {
            let mut row = bars(col);
            row.extend(b"|\\");
            for _ in col + 1..old + parents.len() - 2 {
                row.extend(b" \\");
            }
            row.resize(2 * width, b' ');
            transition = Some(row);
        } else if next.len() < old && old > 1 {
            let mut row = bars(old);
            let join = parents
                .first()
                .and_then(|p| self.columns.iter().position(|v| v == p));
            let start = join.map_or(col, |other| other.max(col));
            if join.is_some() && start > 0 {
                self.collapsing = Some(start - 1);
            }
            for i in start..old {
                row[2 * i] = b' ';
                if i > 0 {
                    row[2 * i - 1] = b'/';
                }
            }
            transition = Some(row);
        }
        self.columns = next;
        let mut lines = text.split_inclusive(|b| *b == b'\n');
        out.write_all(&first)?;
        if let Some(line) = lines.next() {
            out.write_all(line)?;
        }
        for line in lines {
            out.write_all(transition.take().as_deref().unwrap_or(&continuation))?;
            out.write_all(line)?;
        }
        if let Some(row) = transition {
            out.write_all(&row)?;
            writeln!(out)?;
        }
        Ok(())
    }
}
