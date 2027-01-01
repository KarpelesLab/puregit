//! Find moved lines in the previous file, then look for copies in other
//! files. Score a contiguous match by the number of alphanumeric bytes.
use super::*;
use std::ops::Range;

#[derive(Default)]
pub(super) struct Detection {
    pub within: Option<usize>,
    pub copies: usize,
    pub across: usize,
}

impl Detection {
    pub fn parse(&mut self, arg: &str) {
        let score = arg[2..].parse().ok().filter(|&n| n > 0);
        if arg.starts_with("-M") {
            self.within = Some(score.unwrap_or(20));
        } else {
            self.within.get_or_insert(20);
            self.copies += 1;
            self.across = score.unwrap_or(40);
        }
    }
}

struct Hit {
    score: usize,
    file: usize,
    range: Range<usize>,
    old: usize,
}

fn score(lines: &[&[u8]]) -> usize {
    lines
        .iter()
        .map(|l| l.iter().filter(|b| b.is_ascii_alphanumeric()).count())
        .sum()
}

// After choosing the strongest match in each range, search the unmatched
// pieces again. A single diff cannot align two blocks that traded places.
fn search(
    pending: &mut Vec<Line>,
    data: &[&[u8]],
    minimum: usize,
    opts: &HunkOptions,
    count: usize,
    mut load: impl FnMut(usize) -> Result<Rc<Vec<u8>>, Fail>,
) -> Result<BTreeMap<usize, Vec<Line>>, Fail> {
    let mut found = BTreeMap::<usize, Vec<Line>>::new();
    while !pending.is_empty() {
        let mut fragments = Vec::new();
        let mut base = 0;
        for group in
            pending.chunk_by(|a, b| a.source + 1 == b.source && a.final_line + 1 == b.final_line)
        {
            let start = group[0].source;
            let fragment = &data[start..start + group.len()];
            if score(fragment) >= minimum {
                fragments.push((base, fragment, None::<Hit>));
            }
            base += group.len();
        }
        if fragments.is_empty() {
            break;
        }
        // With many candidate files most share no useful lines. Avoid
        // computing a full diff unless a scoring line could align.
        let keys = (count > 1 && opts.whitespace == Whitespace::Exact).then(|| {
            fragments
                .iter()
                .flat_map(|(_, lines, _)| lines.iter().copied())
                .filter(|l| l.iter().any(u8::is_ascii_alphanumeric))
                .collect::<std::collections::HashSet<_>>()
        });
        for file in 0..count {
            let bytes = load(file)?;
            if bytes.len() < minimum {
                continue;
            }
            let old = lines_from_bytes(&bytes);
            if let Some(keys) = &keys
                && !old.iter().any(|l| keys.contains(l))
            {
                continue;
            }
            for (base, fragment, best) in &mut fragments {
                let edits = puregit::diff::edits(&old, fragment, opts);
                let (mut before, mut after) = (0, 0);
                let mut consider = |first, last, old| {
                    let score = score(&fragment[first..last]);
                    if score >= minimum && best.as_ref().is_none_or(|h| score >= h.score) {
                        *best = Some(Hit {
                            score,
                            file,
                            range: *base + first..*base + last,
                            old,
                        });
                    }
                };
                for edit in edits {
                    consider(after, edit.new.start, before);
                    (before, after) = (edit.old.end, edit.new.end);
                }
                consider(after, fragment.len(), before);
            }
        }
        let mut hits = fragments
            .into_iter()
            .filter_map(|(_, _, best)| best)
            .peekable();
        if hits.peek().is_none() {
            break;
        }
        let mut index = 0;
        pending.retain(|line| {
            let pos = index;
            index += 1;
            if let Some(hit) = hits.peek()
                && hit.range.contains(&pos)
            {
                found.entry(hit.file).or_default().push(Line {
                    source: hit.old + (pos - hit.range.start),
                    ..*line
                });
                if pos + 1 == hit.range.end {
                    hits.next();
                }
                return false;
            }
            true
        });
    }
    Ok(found)
}

pub(super) fn within(
    pending: &mut Vec<Line>,
    parent: &mut Task,
    data: &[&[u8]],
    opts: &Options,
) -> CmdResult {
    if let Some(minimum) = opts.movement.within {
        for moved in search(pending, data, minimum, &opts.diff, 1, |_| {
            Ok(parent.bytes.clone())
        })?
        .into_values()
        {
            parent.lines.extend(moved);
            parent.lines.sort_by_key(|l| l.source);
        }
    }
    Ok(())
}

pub(super) struct Parent {
    pub id: ObjectId,
    pub tree: ObjectId,
    pub path: Option<Vec<u8>>,
}

pub(super) fn across(
    repo: &Repository,
    opts: &Options,
    source: &Source,
    parents: &[Parent],
    pending: &mut Vec<Line>,
    data: &[&[u8]],
    todo: &mut Vec<Task>,
) -> CmdResult {
    let minimum = opts.movement.across;
    for parent in parents {
        if !pending
            .chunk_by(|a, b| a.source + 1 == b.source && a.final_line + 1 == b.final_line)
            .any(|group| {
                let start = group[0].source;
                score(&data[start..start + group.len()]) >= minimum
            })
        {
            break;
        }
        let all = opts.movement.copies >= 3
            || (opts.movement.copies >= 2 && parent.path.as_ref() != Some(&source.path));
        let candidates: Vec<_> = tree_changes(
            repo,
            Some(parent.tree),
            (!all).then_some(source.commit.tree),
            &Pathspec::default(),
            Depth::Files,
        )?
        .into_iter()
        .filter_map(|change| {
            let (mode, blob) = change.old?;
            if mode == 0o160000 || Some(&change.path) == parent.path.as_ref() {
                return None;
            }
            Some((change.path, blob))
        })
        .collect();
        repo.prefetch_objects(candidates.iter().map(|(_, id)| *id))?;
        let hits = search(pending, data, minimum, &opts.diff, candidates.len(), |i| {
            blob(repo, &candidates[i].1)
        })?;
        for (index, mut lines) in hits {
            let (path, oid) = &candidates[index];
            lines.sort_by_key(|l| l.source);
            todo.push(Task {
                source: Source {
                    id: parent.id,
                    commit: read_commit(repo, &parent.id)?,
                    path: path.clone(),
                    blob: *oid,
                },
                bytes: blob(repo, oid)?,
                lines,
            });
        }
    }
    Ok(())
}
