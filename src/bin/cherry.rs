//! Compare changes across two histories without depending on commit metadata.
use super::*;

const SYN: &str = "[-v] [<upstream> [<head> [<limit>]]]";

pub(super) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut verbose = false;
    let mut width = 0;
    let mut names = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "-v" | "--verbose" => verbose = true,
            "--no-verbose" => verbose = false,
            "--abbrev" => width = 7,
            "--no-abbrev" => width = 0,
            s if s.starts_with("--abbrev=") => {
                width = s[9..].parse().map_err(|_| usage("cherry", SYN))?
            }
            "--" => {
                names.extend(args);
                break;
            }
            s if s.starts_with('-') => return Err(unknown_option("cherry", arg, SYN)),
            _ => names.push(arg),
        }
    }
    if names.len() > 3 {
        return Err(usage("cherry", SYN));
    }
    let tracked;
    if names.is_empty() {
        tracked = head_branch(&repo).and_then(|branch|upstream_ref(&repo,&branch)).ok_or_else(||Fail::Code(129, format!("Could not find a tracked remote branch, please specify <upstream> manually.\nusage: git cherry {SYN}")))?;
        names.push(&tracked);
    }
    let commit = |name: &str| {
        resolve_commit(&repo, name).map_err(|_| Fail::Fatal(format!("unknown commit {name}")))
    };
    let base = commit(names[0])?;
    let head = commit(names.get(1).copied().unwrap_or("HEAD"))?;
    if head == base {
        return Ok(());
    }
    let mut exclude = vec![base];
    if let Some(limit) = names.get(2) {
        exclude.push(commit(limit)?);
    }
    let commits = log::range_commits(&repo, head, &exclude)?;
    let same = upstream_matches(&repo, base, head, &commits)?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for (id, c) in commits {
        if c.parents.len() > 1 {
            continue;
        }
        let mark = if same.contains(&id) { '-' } else { '+' };
        let name = if width == 0 {
            id.to_hex()
        } else {
            abbrev_len(&repo, &id, width)
        };
        write!(out, "{mark} {name}")?;
        if verbose {
            write!(out, " ")?;
            out.write_all(&subject_bytes(&c.message))?;
        }
        writeln!(out)?;
    }
    out.flush()?;
    Ok(())
}

pub(super) fn upstream_matches(
    repo: &Repository,
    base: ObjectId,
    head: ObjectId,
    commits: &[(ObjectId, Commit)],
) -> Result<BTreeSet<ObjectId>, Fail> {
    if commits.is_empty() || commits.iter().any(|(_, c)| c.parents.contains(&base)) {
        return Ok(BTreeSet::new());
    }
    let upstream = log::range_commits(repo, base, &[head])?;
    if upstream.is_empty() {
        return Ok(BTreeSet::new());
    }
    equivalent(
        repo,
        upstream
            .iter()
            .map(|(id, c)| (true, *id, c))
            .chain(commits.iter().map(|(id, c)| (false, *id, c))),
    )
}

/// Compare file names and mode changes first. Most commits have no possible
/// match on the other side, so we never read their blobs or compute hunks.
pub(super) fn equivalent<'a>(
    repo: &Repository,
    commits: impl Iterator<Item = (bool, ObjectId, &'a Commit)>,
) -> Result<BTreeSet<ObjectId>, Fail> {
    let mut groups = BTreeMap::<Vec<u8>, [Vec<(ObjectId, Vec<Change>)>; 2]>::new();
    for (left, id, c) in commits {
        if c.parents.len() > 1 {
            continue;
        }
        let parent = c
            .parents
            .first()
            .map(|p| read_commit(repo, p).map(|pc| pc.tree))
            .transpose()?;
        let changes = tree_changes(
            repo,
            parent,
            Some(c.tree),
            &Pathspec::default(),
            Depth::Files,
        )?;
        let mut key = Vec::new();
        for change in &changes {
            key.extend_from_slice(&change.path);
            key.push(0);
            let (old, new) = change.modes();
            if old != new {
                key.extend_from_slice(&old.unwrap_or_default().to_be_bytes());
                key.extend_from_slice(&new.unwrap_or_default().to_be_bytes());
            } else {
                key.extend_from_slice(&[0; 8]);
            }
        }
        groups.entry(key).or_default()[usize::from(left)].push((id, changes));
    }
    let differ = Differ::new(repo, DiffOpts::plumbing(repo)?);
    let mut same = BTreeSet::new();
    for [mut a, mut b] in groups.into_values() {
        if a.is_empty() || b.is_empty() {
            continue;
        }
        if a.len() > b.len() {
            std::mem::swap(&mut a, &mut b);
        }
        let mut keys = BTreeMap::<Vec<u8>, Vec<ObjectId>>::new();
        for (id, changes) in a {
            keys.entry(patch_key(&differ, &changes)?)
                .or_default()
                .push(id);
        }
        for (id, changes) in b {
            if let Some(ids) = keys.get_mut(&patch_key(&differ, &changes)?) {
                same.insert(id);
                same.extend(ids.drain(..));
            }
        }
    }
    Ok(same)
}

/// Git ignores whitespace, line numbers and function headings. Include
/// unchanged context, and compare both full object ids for binary changes.
fn patch_key(differ: &Differ<'_>, changes: &[Change]) -> Result<Vec<u8>, Fail> {
    let mut key = Vec::new();
    let algo = differ.repo.algo();
    differ.load_attributes(changes.iter().map(|c| c.path.as_slice()))?;
    for change in changes {
        let (old, new) = differ.contents(change)?;
        if differ.is_binary(&change.path, &old) || differ.is_binary(&change.path, &new) {
            key.push(1);
            for side in [change.old, change.new] {
                key.extend_from_slice(
                    side.map(|s| s.1)
                        .unwrap_or_else(|| ObjectId::zero(algo))
                        .as_bytes(),
                );
            }
        } else {
            let hunks = puregit::diff::hunks(&old, &new, &puregit::diff::HunkOptions::new());
            let mut normalized = Vec::new();
            for line in hunks.split(|&b| b == b'\n') {
                if !line.starts_with(b"@@") && !line.starts_with(b"\\ ") {
                    normalized.extend(line.iter().filter(|b| !b.is_ascii_whitespace()));
                }
            }
            key.push(0);
            key.extend(puregit::hash::hash_bytes(algo, &normalized));
        }
    }
    Ok(key)
}
