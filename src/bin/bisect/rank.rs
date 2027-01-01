//! Count the testable ancestors of each candidate. Linear chains reuse
//! their parent's weight. At merges count shared history only once.
use super::*;

struct Node {
    parents: Vec<ObjectId>,
    relevant: bool,
    time: i64,
    weight: usize,
}

pub(super) struct Rank {
    pub id: ObjectId,
    pub weight: usize,
    pub distance: usize,
}

pub(super) fn steps(count: usize) -> usize {
    if count < 3 {
        return 0;
    }
    let bits = count.ilog2() as usize;
    let base = 1usize << bits;
    bits - usize::from(count - base <= base / 3)
}

pub(super) fn candidates(
    repo: &Repository,
    tips: &[ObjectId],
    exclude: &[ObjectId],
    spec: &Pathspec,
    first: bool,
) -> Result<Vec<Rank>, Fail> {
    let graph = repo.commit_graph().ok().flatten();
    let shallow: BTreeSet<_> = repo.shallow()?.into_iter().collect();
    let lookup = |id: &ObjectId| -> Result<(ObjectId, Vec<ObjectId>, i64), Fail> {
        if let Some(graph) = &graph
            && let Some(pos) = graph.position_of(id)
            && let Some(tree) = graph.tree_at(pos)
        {
            return Ok((
                tree,
                graph.parents_at(pos),
                graph.commit_time_at(pos) as i64,
            ));
        }
        let c = read_commit(repo, id)?;
        Ok((
            c.tree,
            if shallow.contains(id) {
                vec![]
            } else {
                c.parents
            },
            c.committer.time,
        ))
    };
    let mut blocked = BTreeSet::new();
    let mut pending = exclude.to_vec();
    while let Some(id) = pending.pop() {
        if blocked.insert(id) {
            pending.extend(lookup(&id)?.1);
        }
    }
    let mut nodes = BTreeMap::<ObjectId, Node>::new();
    let mut stack: Vec<_> = tips.iter().map(|&id| (id, false)).collect();
    let mut ranks = Vec::new();
    let mut postorder = Vec::new();
    while let Some((id, finish)) = stack.pop() {
        if blocked.contains(&id) {
            continue;
        }
        if !finish {
            if nodes.contains_key(&id) {
                continue;
            }
            let (tree, mut parents, time) = lookup(&id)?;
            if first {
                parents.truncate(1);
            }
            let mut relevant = true;
            if !spec.is_empty() {
                if parents.is_empty() {
                    relevant =
                        !tree_changes(repo, None, Some(tree), spec, Depth::First)?.is_empty();
                } else {
                    for &p in &parents {
                        if tree_changes(repo, Some(lookup(&p)?.0), Some(tree), spec, Depth::First)?
                            .is_empty()
                        {
                            relevant = false;
                            parents = vec![p];
                            break;
                        }
                    }
                }
            }
            parents.retain(|p| !blocked.contains(p));
            stack.push((id, true));
            stack.extend(parents.iter().rev().map(|&p| (p, false)));
            nodes.insert(
                id,
                Node {
                    parents,
                    relevant,
                    time,
                    weight: 0,
                },
            );
            continue;
        }
        postorder.push(id);
        let node = &nodes[&id];
        let weight = usize::from(node.relevant)
            + match &node.parents[..] {
                [] => 0,
                [p] => nodes[p].weight,
                parents => {
                    let mut visited = BTreeSet::new();
                    let mut todo = parents.to_vec();
                    let mut n = 0;
                    while let Some(p) = todo.pop() {
                        if visited.insert(p) {
                            let parent = &nodes[&p];
                            n += usize::from(parent.relevant);
                            todo.extend_from_slice(&parent.parents);
                        }
                    }
                    n
                }
            };
        if node.relevant {
            ranks.push(Rank {
                id,
                weight,
                distance: 0,
            });
        }
        nodes.get_mut(&id).unwrap().weight = weight;
    }
    let n = ranks.len();
    for rank in &mut ranks {
        rank.distance = rank.weight.min(n.saturating_sub(rank.weight));
    }
    if nodes.values().any(|v| v.parents.len() > 1) {
        order_ties(&nodes, tips, &postorder, &mut ranks);
    }
    Ok(ranks)
}

// Git scans the date walk backwards, computing merges first, then
// propagating weights along chains whose parents are already known.
// Derive the pass number in topological order instead of rescanning the
// entire list when parent and child timestamps are out of order.
fn order_ties(
    nodes: &BTreeMap<ObjectId, Node>,
    tips: &[ObjectId],
    postorder: &[ObjectId],
    ranks: &mut [Rank],
) {
    use std::cmp::Reverse;
    let mut queue = std::collections::BinaryHeap::new();
    let mut seen = BTreeSet::new();
    let mut order = BTreeMap::new();
    let mut push = |id: ObjectId, queue: &mut std::collections::BinaryHeap<_>| {
        if let Some(node) = nodes.get(&id)
            && seen.insert(id)
        {
            queue.push((node.time, Reverse(seen.len()), id));
        }
    };
    for &id in tips {
        push(id, &mut queue);
    }
    while let Some((_, _, id)) = queue.pop() {
        order.insert(id, nodes.len() - order.len());
        for &p in &nodes[&id].parents {
            push(p, &mut queue);
        }
    }
    let mut passes = BTreeMap::new();
    for id in postorder {
        let pass = match &nodes[id].parents[..] {
            [parent] => match passes.get(parent).copied() {
                Some(previous) if previous > 0 => previous + usize::from(order[parent] > order[id]),
                _ => 1,
            },
            _ => 0,
        };
        passes.insert(*id, pass);
    }
    ranks.sort_by_cached_key(|r| (passes[&r.id], order[&r.id]));
}

fn sort(ranks: &mut [Rank]) {
    ranks.sort_unstable_by_key(|r| (std::cmp::Reverse(r.distance), r.id));
}

pub(super) fn best(ranks: &[Rank]) -> Option<&Rank> {
    // Git checks computed midpoints before falling back to the first
    // maximum-distance entry. A leaf has its weight initialized to one.
    ranks
        .iter()
        .find(|r| r.weight > 1 && r.distance * 2 >= ranks.len() - 1)
        .or_else(|| ranks.iter().rev().max_by_key(|r| r.distance))
}

pub(super) fn unskipped(
    ranks: &mut [Rank],
    skip: &BTreeSet<ObjectId>,
    bad: ObjectId,
) -> Option<ObjectId> {
    if skip.is_empty() {
        return best(ranks).map(|r| r.id);
    }
    sort(ranks);
    let first = ranks.first()?;
    if !skip.contains(&first.id) {
        return Some(first.id);
    }
    let choices: Vec<_> = ranks.iter().filter(|r| !skip.contains(&r.id)).collect();
    if choices.is_empty() {
        return None;
    }
    // Git's deterministic skip-away bias towards the best candidates.
    let count = choices.len();
    let prn = ((count as u32).wrapping_mul(1103515245).wrapping_add(12345) >> 16) as usize % 32768;
    let index = (count * prn / 32768) * prn.isqrt() / 32768usize.isqrt();
    let selected = choices[index].id;
    Some(if selected == bad && index > 0 {
        choices[index - 1].id
    } else {
        selected
    })
}

pub(crate) fn rev_list(
    repo: &Repository,
    tips: &[ObjectId],
    exclude: &[ObjectId],
    spec: &Pathspec,
    first: bool,
    mode: &str,
) -> CmdResult {
    let mut ranks = candidates(repo, tips, exclude, spec, first)?;
    let count = ranks.len();
    if mode == "--bisect-all" {
        sort(&mut ranks);
        let decor = Decorations::load(repo, false);
        for r in ranks {
            let prefix = decor
                .get(&r.id)
                .map(|s| format!("{s}, "))
                .unwrap_or_default();
            println!("{} ({prefix}dist={})", r.id, r.distance);
        }
        return Ok(());
    }
    let Some(r) = best(&ranks) else {
        return Err(Fail::Code(1, String::new()));
    };
    if mode == "--bisect-vars" {
        let good = count as i64 - r.weight as i64 - 1;
        let bad = r.weight as i64 - 1;
        println!(
            "bisect_rev='{}'\nbisect_nr={}\nbisect_good={good}\nbisect_bad={bad}\nbisect_all={count}\nbisect_steps={}",
            r.id,
            good.max(bad),
            steps(count)
        );
    } else {
        println!("{}", r.id);
    }
    Ok(())
}
