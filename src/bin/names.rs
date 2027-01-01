//! Naming revisions by a preceding tag or a descendant ref.
use super::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Default)]
struct Selection {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl Selection {
    fn matches(&self, name: &str, suffix: bool) -> bool {
        let any = |patterns: &[String]| {
            patterns.iter().any(|pattern| {
                let matches =
                    |s: &str| puregit::ignore::glob_seg(pattern.as_bytes(), s.as_bytes(), false);
                matches(name)
                    || (suffix
                        && name
                            .match_indices('/')
                            .any(|(i, _)| matches(&name[i + 1..])))
            })
        };
        (self.include.is_empty() || any(&self.include)) && !any(&self.exclude)
    }
}

struct Tip {
    name: String,
    id: ObjectId,
    commit: ObjectId,
    tagger: Option<i64>,
    tag: bool,
}

fn tips(
    repo: &Repository,
    tags_only: bool,
    selection: &Selection,
    describe: bool,
) -> Result<Vec<Tip>, Fail> {
    let mut out = Vec::new();
    for (name, id) in repo.refs().list()? {
        let tag = name.starts_with("refs/tags/");
        if tags_only && !tag {
            continue;
        }
        let matches = if describe {
            let short = ["refs/tags/", "refs/heads/", "refs/remotes/"]
                .iter()
                .find_map(|p| name.strip_prefix(p));
            short.is_some_and(|s| selection.matches(s, false))
        } else {
            selection.matches(&name, true)
        };
        if !matches {
            continue;
        }
        let mut commit = id;
        let mut tagger = None;
        let mut seen = BTreeSet::new();
        while seen.insert(commit) {
            match repo.read_object(&commit) {
                Ok(Object::Tag(t)) => {
                    if commit == id {
                        tagger = t.tagger.map(|s| s.time);
                    }
                    commit = t.object;
                }
                Ok(Object::Commit(_)) => {
                    out.push(Tip {
                        name,
                        id,
                        commit,
                        tagger,
                        tag,
                    });
                    break;
                }
                _ => break,
            }
        }
    }
    Ok(out)
}

#[derive(Default)]
struct Describe {
    all: bool,
    tags: bool,
    always: bool,
    long: bool,
    first: bool,
    candidates: usize,
    abbrev: usize,
    selection: Selection,
}

pub(super) fn describe(args: &[String]) -> CmdResult {
    const SYN: &str = "[--all] [--tags] [--contains] [--abbrev=<n>] [<commit>...]";
    let repo = open_here()?;
    let mut opt = Describe {
        candidates: 10,
        abbrev: 7,
        ..Default::default()
    };
    let (mut dirty, mut broken, mut contains) = (None, None, false);
    let mut revisions = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--all" => opt.all = true,
            "--tags" => opt.tags = true,
            "--always" => opt.always = true,
            "--long" => opt.long = true,
            "--first-parent" => opt.first = true,
            "--contains" => contains = true,
            "--exact-match" => opt.candidates = 0,
            "--no-exact-match" => opt.candidates = 10,
            "--dirty" => dirty = Some("-dirty"),
            "--broken" => broken = Some("-broken"),
            "--no-match" => opt.selection.include.clear(),
            "--no-exclude" => opt.selection.exclude.clear(),
            "--match" | "--exclude" => {
                let pattern = args
                    .next()
                    .ok_or_else(|| usage("describe", SYN))?
                    .to_owned();
                if arg == "--match" {
                    opt.selection.include.push(pattern);
                } else {
                    opt.selection.exclude.push(pattern);
                }
            }
            "--" => {
                revisions.extend(args);
                break;
            }
            s if s.starts_with("--match=") => opt.selection.include.push(s[8..].into()),
            s if s.starts_with("--exclude=") => opt.selection.exclude.push(s[10..].into()),
            s if s.starts_with("--dirty=") => dirty = Some(&s[8..]),
            s if s.starts_with("--broken=") => broken = Some(&s[9..]),
            s if s.starts_with("--abbrev=") => {
                opt.abbrev = s[9..].parse().map_err(|_| usage("describe", SYN))?
            }
            s if s.starts_with("--candidates=") => {
                opt.candidates = s[13..].parse().map_err(|_| usage("describe", SYN))?
            }
            s if s.starts_with('-') => return Err(unknown_option("describe", s, SYN)),
            s => revisions.push(s),
        }
    }
    if opt.long && opt.abbrev == 0 {
        return Err("options '--long' and '--abbrev=0' cannot be used together".into());
    }
    if !revisions.is_empty() && (dirty.is_some() || broken.is_some()) {
        return Err("--dirty or --broken is incompatible with commit-ishes".into());
    }
    if revisions.is_empty() {
        revisions.push("HEAD");
    }
    if contains {
        let refs = tips(&repo, !opt.all, &opt.selection, true)?;
        let ids = revisions
            .iter()
            .map(|s| resolve_commit(&repo, s))
            .collect::<Result<Vec<_>, _>>()?;
        let names = ancestor_names(
            &repo,
            &refs,
            !opt.all,
            opt.first,
            Some(ids.iter().copied().collect()),
        )?;
        for id in ids {
            println!("{}", lookup(&repo, &names, id, false, opt.always)?);
        }
        return Ok(());
    }
    let (labels, ignored) = labels(&repo, &opt)?;
    if labels.is_empty() && ignored.is_empty() && !opt.always {
        return Err("No names found, cannot describe anything.".into());
    }
    let mut suffix = "";
    if dirty.is_some() || broken.is_some() {
        use puregit::status::{StatusOptions, UntrackedFiles, status_with};
        let opts = StatusOptions::new().with_untracked(UntrackedFiles::No);
        suffix = match status_with(&repo, &opts) {
            Ok(report) if !report.is_clean() => dirty.unwrap_or("-dirty"),
            Ok(_) => "",
            Err(_) if broken.is_some() => broken.unwrap(),
            Err(e) => return Err(e.into()),
        };
    }
    for spec in revisions {
        let id = resolve_commit(&repo, spec)?;
        let name = opt.find(&repo, id, &labels, &ignored)?;
        println!("{name}{suffix}");
    }
    Ok(())
}

fn labels(
    repo: &Repository,
    opt: &Describe,
) -> Result<(BTreeMap<ObjectId, Tip>, BTreeSet<ObjectId>), Fail> {
    let mut labels = BTreeMap::new();
    let mut ignored = BTreeSet::new();
    let rank = |t: &Tip| (t.tag && t.id != t.commit, t.tag, t.tagger);
    for t in tips(repo, !opt.all, &opt.selection, true)? {
        if !opt.all && !opt.tags && t.id == t.commit {
            ignored.insert(t.commit);
            continue;
        }
        if labels
            .get(&t.commit)
            .is_none_or(|prev| rank(&t) > rank(prev))
        {
            labels.insert(t.commit, t);
        }
    }
    Ok((labels, ignored))
}

pub(super) fn module_description(repo: &Repository, id: ObjectId) -> Option<String> {
    for (all, tags, candidates) in [
        (false, false, 10),
        (false, true, 10),
        (true, false, 0),
        (true, false, 10),
    ] {
        let opt = Describe {
            all,
            tags,
            candidates,
            abbrev: 7,
            ..Default::default()
        };
        let (labels, ignored) = labels(repo, &opt).ok()?;
        if !labels.is_empty()
            && let Ok(name) = opt.find(repo, id, &labels, &ignored)
        {
            return Some(name);
        }
    }
    Some(abbrev(repo, &id))
}

impl Describe {
    fn format(&self, repo: &Repository, id: ObjectId, tip: &Tip, distance: usize) -> String {
        let prefix = if self.all { "refs/" } else { "refs/tags/" };
        let label = tip.name.strip_prefix(prefix).unwrap_or(&tip.name);
        if self.long || (distance > 0 && self.abbrev != 0) {
            format!("{label}-{distance}-g{}", abbrev_len(repo, &id, self.abbrev))
        } else {
            label.to_owned()
        }
    }

    fn find(
        &self,
        repo: &Repository,
        id: ObjectId,
        labels: &BTreeMap<ObjectId, Tip>,
        ignored: &BTreeSet<ObjectId>,
    ) -> Result<String, Fail> {
        if let Some(t) = labels.get(&id) {
            return Ok(self.format(repo, id, t, 0));
        }
        if self.candidates == 0 {
            return Err(format!("no tag exactly matches '{id}'").into());
        }
        let mut walk = LogWalk::new(repo, &[id], &Pathspec::default())?;
        walk.first_parent = self.first;
        let mut parents = BTreeMap::new();
        let mut candidates = Vec::new();
        let mut lightweight = false;
        let mut linear = true;
        while let Some((oid, mut c)) = walk.next()? {
            if self.first {
                c.parents.truncate(1);
            }
            linear &= c.parents.len() <= 1;
            parents.insert(oid, c.parents);
            lightweight |= ignored.contains(&oid);
            if let Some(label) = labels.get(&oid)
                && candidates.len() < self.candidates
            {
                candidates.push(label);
            }
            // A single pending line of history below a tag cannot change
            // its distance. This is the usual case on a linear branch.
            if linear && candidates.len() == 1 && candidates[0].commit == oid {
                return Ok(self.format(repo, id, candidates[0], parents.len() - 1));
            }
        }
        // Distance is the number of commits in tag..tip, including side
        // branches. Count the complement of each candidate's ancestry.
        let mut best = None;
        for tag in candidates {
            let mut seen = BTreeSet::new();
            let mut stack = vec![tag.commit];
            while let Some(at) = stack.pop() {
                if seen.insert(at)
                    && let Some(ps) = parents.get(&at)
                {
                    stack.extend(ps.iter().copied().filter(|p| parents.contains_key(p)));
                }
            }
            let distance = parents.len() - seen.len();
            if best.is_none_or(|(n, _)| distance < n) {
                best = Some((distance, tag));
            }
        }
        if let Some((n, t)) = best {
            return Ok(self.format(repo, id, t, n));
        }
        if self.always {
            return Ok(if self.abbrev == 0 {
                id.to_hex()
            } else {
                abbrev_len(repo, &id, self.abbrev)
            });
        }
        if lightweight {
            return Err(format!("No annotated tags can describe '{id}'.\nHowever, there were unannotated tags: try --tags.").into());
        }
        Err(format!("No tags can describe '{id}'.\nTry --always, or create some tags.").into())
    }
}

fn lookup(
    repo: &Repository,
    names: &BTreeMap<ObjectId, String>,
    id: ObjectId,
    undefined: bool,
    always: bool,
) -> Result<String, Fail> {
    if let Some(name) = names.get(&id) {
        return Ok(name.clone());
    }
    if undefined {
        return Ok("undefined".into());
    }
    if always {
        return Ok(abbrev(repo, &id));
    }
    Err(format!("cannot describe '{id}'").into())
}

/// A multi-source walk. Prefer tags to branches, older tags to newer
/// ones and first-parent paths to crossing a merge. Keep a trailing run
/// of first parents as a number until a merge or output needs it.
fn ancestor_names(
    repo: &Repository,
    tips: &[Tip],
    short_tags: bool,
    first: bool,
    mut wanted: Option<BTreeSet<ObjectId>>,
) -> Result<BTreeMap<ObjectId, String>, Fail> {
    let mut names = BTreeMap::new();
    let mut queue = BinaryHeap::new();
    let shallow: BTreeSet<_> = repo.shallow()?.into_iter().collect();
    for (i, t) in tips.iter().enumerate() {
        let short = t
            .name
            .strip_prefix("refs/heads/")
            .or_else(|| t.name.strip_prefix("refs/"))
            .unwrap_or(&t.name);
        let short = if short_tags {
            short.strip_prefix("tags/").unwrap_or(short)
        } else {
            short
        };
        let date = if t.tag {
            match t.tagger {
                Some(d) => d,
                None => read_commit(repo, &t.commit)?.committer.time,
            }
        } else {
            i64::MAX
        };
        if t.id != t.commit {
            names.entry(t.id).or_insert_with(|| short.to_owned());
        }
        queue.push(Reverse((
            !t.tag,
            date,
            0u64,
            i,
            t.commit,
            short.to_owned(),
            0u64,
        )));
    }
    if let Some(wanted) = &mut wanted {
        wanted.retain(|id| !names.contains_key(id));
    }
    while let Some(Reverse((branch, date, cost, i, id, base, generation))) = queue.pop() {
        if names.contains_key(&id) {
            continue;
        }
        let path = if generation == 0 {
            base.clone()
        } else {
            format!("{base}~{generation}")
        };
        let label = if cost == 0 && tips[i].id != id {
            format!("{path}^0")
        } else {
            path.clone()
        };
        names.insert(id, label);
        if let Some(wanted) = &mut wanted {
            wanted.remove(&id);
            if wanted.is_empty() {
                break;
            }
        }
        if shallow.contains(&id) {
            continue;
        }
        let c = read_commit(repo, &id)?;
        for (n, parent) in c.parents.into_iter().enumerate() {
            if first && n != 0 {
                break;
            }
            if names.contains_key(&parent) {
                continue;
            }
            let (cost, expr, trail) = if n == 0 {
                (cost + 1, base.clone(), generation + 1)
            } else {
                (cost + 65535, format!("{path}^{}", n + 1), 0)
            };
            queue.push(Reverse((branch, date, cost, i, parent, expr, trail)));
        }
    }
    Ok(names)
}

pub(super) fn name_rev(args: &[String]) -> CmdResult {
    const SYN: &str = "[--tags] [--name-only] [--all | --annotate-stdin | <commit>...]";
    let mut selection = Selection::default();
    let mut revisions = Vec::new();
    let (mut tags, mut all, mut only, mut stdin) = (false, false, false, false);
    let (mut undefined, mut always) = (true, false);
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--all" => all = true,
            "--tags" => tags = true,
            "--name-only" => only = true,
            "--no-undefined" => undefined = false,
            "--undefined" => undefined = true,
            "--always" => always = true,
            "--annotate-stdin" | "--stdin" => stdin = true,
            "--refs" | "--exclude" => {
                let text = args
                    .next()
                    .ok_or_else(|| usage("name-rev", SYN))?
                    .to_owned();
                if arg == "--refs" {
                    selection.include.push(text);
                } else {
                    selection.exclude.push(text);
                }
            }
            s if s.starts_with("--refs=") => selection.include.push(s[7..].into()),
            s if s.starts_with("--exclude=") => selection.exclude.push(s[10..].into()),
            "--" => {
                revisions.extend(args);
                break;
            }
            s if s.starts_with('-') => return Err(unknown_option("name-rev", s, SYN)),
            s => revisions.push(s),
        }
    }
    if (all && stdin) || ((all || stdin) && !revisions.is_empty()) {
        return Err(usage("name-rev", SYN));
    }
    let repo = open_here()?;
    let refs = tips(&repo, tags, &selection, false)?;
    let revisions = revisions
        .into_iter()
        .filter_map(|arg| match resolve(&repo, arg) {
            Ok(id) => Some((arg, id)),
            Err(_) => {
                eprintln!("Could not get sha1 for {arg}. Skipping.");
                None
            }
        })
        .collect::<Vec<_>>();
    let wanted = (!all && !stdin).then(|| revisions.iter().map(|p| p.1).collect());
    let names = ancestor_names(&repo, &refs, tags && only, false, wanted)?;
    if stdin {
        use std::io::BufRead;
        let mut out = std::io::stdout().lock();
        let mut input = std::io::stdin().lock();
        let mut line = Vec::new();
        while input.read_until(b'\n', &mut line)? != 0 {
            let mut start = 0;
            while start < line.len() {
                let hex = line[start].is_ascii_hexdigit();
                let mut end = start + 1;
                while end < line.len() && line[end].is_ascii_hexdigit() == hex {
                    end += 1;
                }
                let chunk = &line[start..end];
                if hex
                    && chunk.len() == repo.algo().hex_len()
                    && let Ok(id) =
                        ObjectId::from_hex(repo.algo(), std::str::from_utf8(chunk).unwrap())
                    && let Some(name) = names.get(&id)
                {
                    if only {
                        out.write_all(name.as_bytes())?;
                    } else {
                        out.write_all(chunk)?;
                        write!(out, " ({name})")?;
                    }
                } else {
                    out.write_all(chunk)?;
                }
                start = end;
            }
            line.clear();
        }
        return Ok(());
    }
    let display = |arg: &str, id| -> CmdResult {
        let name = lookup(&repo, &names, id, undefined, always)?;
        if only {
            println!("{name}");
        } else {
            println!("{arg} {name}");
        }
        Ok(())
    };
    if all {
        let starts: Vec<_> = refs.iter().map(|t| t.commit).collect();
        let mut walk = LogWalk::new(&repo, &starts, &Pathspec::default())?;
        while let Some((id, _)) = walk.next()? {
            display(&id.to_hex(), id)?;
        }
    } else {
        for (arg, id) in revisions {
            display(arg, id)?;
        }
    }
    Ok(())
}
