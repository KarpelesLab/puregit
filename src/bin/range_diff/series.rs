//! Convert each commit to the comparison text used by range-diff. Line
//! numbers, blob IDs and timestamps must not affect patch pairing.
use super::*;
use puregit::notes::Notes;

fn indent(out: &mut Vec<u8>, bytes: &[u8]) {
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if line != b"\n" {
            out.extend(b"    ");
        }
        out.extend(line);
    }
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
}

fn file(
    out: &mut Vec<u8>,
    differ: &Differ<'_>,
    change: &Change,
    messages: &[Vec<u8>],
) -> CmdResult {
    out.extend(b"\n ## ");
    if let Some(from) = &change.from {
        out.extend(&from.path);
        out.extend(b" => ");
    }
    out.extend(&change.path);
    match (change.old, change.new) {
        (None, Some(_)) => out.extend(b" (new)"),
        (Some(_), None) => out.extend(b" (deleted)"),
        (Some((a, _)), Some((b, _))) if a != b => write!(out, " (mode change {a:o} => {b:o})")?,
        _ => (),
    }
    out.extend(b" ##\n");
    for msg in messages {
        out.extend(b" remerge ");
        out.extend(msg);
        out.push(b'\n');
    }
    let mut hunks = false;
    for line in differ.patch(change)?.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b"@@ ") {
            hunks = true;
            if let Some(at) = line[3..].windows(2).position(|s| s == b"@@") {
                out.extend(b"@@");
                let heading = line[5 + at..].trim_ascii();
                if !heading.is_empty() {
                    out.push(b' ');
                    out.extend(&change.path);
                    out.extend(b": ");
                    out.extend(heading);
                }
                out.push(b'\n');
            }
        } else if hunks || line.starts_with(b"Binary files ") {
            out.extend(line);
        } else if !messages.is_empty() && !line.starts_with(b"diff --git ") {
            out.push(b' ');
            out.extend(line);
        }
    }
    Ok(())
}

pub(super) fn collect(
    repo: &Repository,
    range: (ObjectId, ObjectId),
    opts: &Options,
    spec: &Pathspec,
    notes: &[Notes<'_>],
) -> Result<Vec<Patch>, Fail> {
    let mut settings = DiffOpts::porcelain(repo)?;
    settings.renames = opts.diff.renames;
    settings.hunks = HunkOptions::default();
    settings.presentation = word_diff::Presentation::default();
    settings.prefixes = Default::default();
    settings.full_index = opts.merges != Merges::Remerge;
    let differ = Differ::new(repo, settings);
    let mut result = Vec::new();
    let mailmap = mailmap::load(repo)?;
    let mut walk = LogWalk::new(repo, &[range.1], spec)?;
    let excluded = log::ancestors(repo, &[range.0])?;
    walk.pending.retain(|id, _| !excluded.contains(id));
    walk.seen.extend(excluded);
    let mut commits = Vec::new();
    let mut trees = BTreeMap::new();
    while let Some((id, c)) = walk.next()? {
        trees.insert(id, c.tree);
        commits.push((id, c));
    }
    for (id, c) in commits.into_iter().rev() {
        let merge = c.parents.len() > 1;
        if merge && opts.merges == Merges::Skip {
            continue;
        }
        let tree = |p: &ObjectId| -> Result<ObjectId, Fail> {
            if let Some(t) = trees.get(p) {
                Ok(*t)
            } else {
                Ok(read_commit(repo, p)?.tree)
            }
        };
        let mut messages = BTreeMap::<_, Vec<_>>::new();
        let parents = match (&c.parents[..], opts.merges) {
            ([], _) => vec![None],
            ([p], _) | ([p, ..], Merges::First) => vec![Some(tree(p)?)],
            ([a, b], Merges::Remerge) => {
                let label = |id: &ObjectId| -> Result<String, Fail> {
                    Ok(format!(
                        "{} ({})",
                        abbrev(repo, id),
                        subject_of(&read_commit(repo, id)?.message)
                    ))
                };
                let (ours, theirs) = (label(a)?, label(b)?);
                let mut config = puregit::merge::MergeOptions::new(theirs.as_bytes());
                config.our_name = ours.as_bytes();
                let bases = puregit::walk::merge_bases(repo.history(), a, b)?;
                let merged = repo.merge_histories(&bases, &tree(a)?, &tree(b)?, &config)?;
                for (path, msg) in merged.message_paths.into_iter().zip(merged.messages) {
                    if msg.starts_with(b"CONFLICT") {
                        messages.entry(path).or_default().push(msg);
                    }
                }
                vec![Some(merged.tree)]
            }
            (parents, Merges::Separate) => parents
                .iter()
                .map(|p| tree(p).map(Some))
                .collect::<Result<_, _>>()?,
            _ => vec![Some(c.tree)],
        };
        let (name, email) = mailmap.resolve(&c.author.name, &c.author.email);
        let mut text = b" ## Metadata ##\nAuthor: ".to_vec();
        text.extend(name);
        text.extend(b" <");
        text.extend(email);
        text.extend(b">\n\n ## Commit message ##\n");
        indent(&mut text, &c.message);
        for note in notes {
            if let Some(bytes) = note.read(&id)? {
                text.extend(b"\n\n ## Notes");
                if note.name() != "refs/notes/commits" {
                    write!(text, " ({})", note.name().trim_start_matches("refs/notes/"))?;
                }
                text.extend(b" ##\n");
                indent(&mut text, &bytes);
            }
        }
        let start = text.len();
        let mut parents = parents.into_iter().peekable();
        while let Some(parent) = parents.next() {
            for change in differ.trees(parent, Some(c.tree), spec)? {
                let msgs = messages
                    .get(&change.path)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                file(&mut text, &differ, &change, msgs)?;
            }
            let offset = (start + 1).min(text.len());
            let size = text[offset..].iter().filter(|&&b| b == b'\n').count();
            let header = if parents.peek().is_some() {
                text[..start].to_vec()
            } else {
                Vec::new()
            };
            result.push(Patch {
                id,
                text: std::mem::replace(&mut text, header),
                offset,
                size,
                subject: subject_of(&c.message),
            });
        }
    }
    Ok(result)
}
