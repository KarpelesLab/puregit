//! Recover the origin of lines touched by an ignored revision. First
//! compare nearby lines in the replaced hunk, then search the whole
//! parent for strong matches such as a moved and reformatted statement.
use super::*;
use puregit::diff::Edit;

pub(super) fn load(
    repo: &Repository,
    files: &[&str],
    revs: &[&str],
) -> Result<BTreeSet<ObjectId>, Fail> {
    let mut ids = BTreeSet::new();
    for &file in files {
        if file.is_empty() {
            ids.clear();
            continue;
        }
        let mut data = Vec::new();
        bundle::input(Path::new(file))
            .map_err(|_| format!("could not open object name list: {file}"))?
            .read_to_end(&mut data)?;
        for line in data.split(|&b| b == b'\n') {
            let raw = line
                .split(|&b| b == b'#')
                .next()
                .unwrap_or_default()
                .trim_ascii();
            if raw.is_empty() {
                continue;
            }
            let name = lossy(raw);
            let id = ObjectId::from_hex(repo.algo(), &name)
                .map_err(|_| format!("invalid object name: {name}"))?;
            // The same list may be shared by repositories missing some objects.
            ids.insert(peel_to(repo, id, ObjectType::Commit).unwrap_or(id));
        }
    }
    for &rev in revs {
        ids.insert(
            resolve_commit(repo, rev)
                .map_err(|_| format!("cannot find revision {rev} to ignore"))?,
        );
    }
    Ok(ids)
}

// A multiset of adjacent characters. Collapse whitespace and retain
// word boundaries, including those at the beginning and end of a line.
fn pairs(line: &[u8]) -> Vec<u16> {
    let mut prev = b' ';
    let mut out = Vec::with_capacity(line.len() + 1);
    for b in line.iter().copied().chain(std::iter::once(b' ')) {
        let c = if b.is_ascii_whitespace() {
            b' '
        } else {
            b.to_ascii_lowercase()
        };
        if prev != b' ' || c != b' ' {
            out.push(u16::from_be_bytes([prev, c]));
        }
        prev = c;
    }
    out.sort_unstable();
    out
}

fn common(a: &[u16], b: &[u16]) -> usize {
    let (mut i, mut j, mut score) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                score += 1;
                i += 1;
                j += 1;
            }
        }
    }
    score
}

struct Search {
    postings: BTreeMap<u16, Vec<(usize, usize)>>,
    scores: Vec<usize>,
}

impl Search {
    fn new(old: &[Vec<u16>]) -> Self {
        let mut postings = BTreeMap::<_, Vec<_>>::new();
        for (i, line) in old.iter().enumerate() {
            if line.len() >= 10 {
                for group in line.chunk_by(|a, b| a == b) {
                    postings.entry(group[0]).or_default().push((i, group.len()));
                }
            }
        }
        Self {
            postings,
            scores: vec![0; old.len()],
        }
    }

    fn find(&mut self, line: &[u16], pos: usize) -> Option<usize> {
        let mut touched = Vec::new();
        for group in line.chunk_by(|a, b| a == b) {
            if let Some(hits) = self.postings.get(&group[0]) {
                for &(i, count) in hits {
                    if self.scores[i] == 0 {
                        touched.push(i);
                    }
                    self.scores[i] += count.min(group.len());
                }
            }
        }
        touched
            .into_iter()
            .map(|i| {
                let score = std::mem::take(&mut self.scores[i]);
                (score, std::cmp::Reverse(i.abs_diff(pos)), i)
            })
            .filter(|v| v.0 >= 10)
            .max()
            .map(|v| v.2)
    }
}

pub(super) fn reassign(pending: &mut Vec<Line>, parent: &mut Task, data: &[&[u8]], edits: &[Edit]) {
    let mut old: Vec<_> = lines_from_bytes(&parent.bytes)
        .into_iter()
        .map(pairs)
        .collect();
    let mut local = BTreeMap::new();
    let mut at = 0;
    for edit in edits {
        if edit.new.is_empty() {
            continue;
        }
        let start = at;
        while at < pending.len() && pending[at].source < edit.new.end {
            at += 1;
        }
        if start == at {
            continue;
        }

        // Resolve the strongest matches first. Within a replacement lines
        // can split or join, but cannot cross an already matched pair.
        let mut choices = Vec::new();
        let mut matched = BTreeMap::new();
        for pos in edit.new.clone() {
            let center = edit.old.start + (pos - edit.new.start) * edit.old.len() / edit.new.len();
            let key = pairs(data[pos]);
            let range =
                center.saturating_sub(10).max(edit.old.start)..(center + 11).min(edit.old.end);
            for i in range {
                let score = common(&key, &old[i]);
                if score > 0 {
                    choices.push((std::cmp::Reverse(score), center.abs_diff(i), pos, i));
                }
            }
        }
        choices.sort_unstable();
        for (_, _, pos, i) in choices {
            if !matched.contains_key(&pos)
                && matched
                    .range(..pos)
                    .next_back()
                    .is_none_or(|(_, &n)| n <= i)
                && matched.range(pos..).next().is_none_or(|(_, &n)| n >= i)
            {
                // A line may have split. Leave the unmatched pairs for
                // other fragments, without counting any pair twice.
                let key = pairs(data[pos]);
                let mut cursor = 0;
                let before = old[i].len();
                old[i].retain(|&pair| {
                    while cursor < key.len() && key[cursor] < pair {
                        cursor += 1;
                    }
                    if key.get(cursor) == Some(&pair) {
                        cursor += 1;
                        return false;
                    }
                    true
                });
                if old[i].len() != before {
                    matched.insert(pos, i);
                }
            }
        }
        local.extend(matched);
    }
    let mut search = None;
    pending.retain(|line| {
        let pos = line.source;
        let found = local.get(&pos).copied().or_else(|| {
            let key = pairs(data[pos]);
            if key.len() < 10 {
                return None;
            }
            search
                .get_or_insert_with(|| Search::new(&old))
                .find(&key, pos)
        });
        if let Some(source) = found {
            parent.lines.push(Line {
                source,
                ignored: true,
                ..*line
            });
            return false;
        }
        true
    });
    parent.lines.sort_by_key(|l| l.source);
}
