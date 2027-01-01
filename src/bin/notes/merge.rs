//! Merge annotated objects, independent of how each notes tree is fanned out.
use super::*;
use puregit::diff::{Merge3Options, merge3_with};
use puregit::notes::Combine;
use puregit::refs::Expected;

const PARTIAL: &[u8] = b"NOTES_MERGE_PARTIAL";
const LOCK: &[u8] = b"NOTES_MERGE_PARTIAL.lock";
const TARGET: &[u8] = b"NOTES_MERGE_REF";
const WORK: &[u8] = b"NOTES_MERGE_WORKTREE";
const USAGE: &str = "merge [<options>] <notes-ref>";

pub(super) fn run<'a>(
    repo: &Repository,
    name: &str,
    mut args: impl Iterator<Item = &'a str>,
) -> CmdResult {
    let bad = || usage("notes", USAGE);
    let mut other = None;
    let mut strategy = None;
    let mut finish = None;
    let mut quiet = false;
    while let Some(arg) = args.next() {
        match arg {
            "-q" | "--quiet" => quiet = true,
            "-v" | "--verbose" => quiet = false,
            "-s" | "--strategy" => strategy = Some(args.next().ok_or_else(bad)?),
            "--abort" | "--commit" if finish.is_none() => finish = Some(arg == "--commit"),
            s if s.starts_with("--strategy=") => strategy = Some(&s[11..]),
            s if s.starts_with('-') => return Err(unknown_option("notes", s, USAGE)),
            s if other.is_none() => other = Some(full(s)),
            _ => return Err(bad()),
        }
    }
    let dir = WorkDir::open(repo.git_dir())?;
    if let Some(commit) = finish {
        if other.is_some() || strategy.is_some() {
            return Err(bad());
        }
        drop(dir.create_new(LOCK, b"", false)?);
        let result = resume(repo, &dir, commit);
        dir.remove_file(LOCK)?;
        return result;
    }
    let other = other.ok_or_else(bad)?;
    if dir.kind(PARTIAL)?.is_some() || dir.kind(TARGET)?.is_some() {
        return Err("a notes merge is already in progress".into());
    }
    let cfg = repo.effective_config()?;
    let strategy = strategy
        .or_else(|| cfg.get("notes", name.strip_prefix("refs/notes/"), "mergeStrategy"))
        .or_else(|| cfg.get("notes", None, "mergeStrategy"))
        .unwrap_or("manual");
    let method = match strategy {
        "manual" => None,
        "ours" => Some(("Using local notes", Combine::Ignore)),
        "theirs" => Some(("Using remote notes", Combine::Overwrite)),
        "union" => Some(("Concatenating local and remote notes", Combine::Concatenate)),
        "cat_sort_uniq" => Some((
            "Concatenating unique lines in local and remote notes",
            Combine::CatSortUniq,
        )),
        _ => {
            return Err(Fail::Usage(format!(
                "error: unknown -s/--strategy: {strategy}\nusage: git notes {USAGE}"
            )));
        }
    };
    let mut ours = Notes::open(repo, name)?;
    let theirs = Notes::open(repo, &other)?;
    let Some(right) = theirs.tip() else {
        if ours.tip().is_some() {
            return Ok(());
        }
        return Err(format!(
            "Cannot merge empty notes ref ({other}) into empty notes ref ({name})"
        )
        .into());
    };
    let Some(left) = ours.tip() else {
        return Ok(repo
            .refs()
            .update_if(name, &Reference::Direct(right), &Expected::Missing)?);
    };
    let common = puregit::walk::merge_base(repo.history(), &left, &right)?;
    if common == Some(right) {
        if !quiet {
            println!("Already up to date.");
        }
        return Ok(());
    }
    if common == Some(left) {
        if !quiet {
            println!("Fast-forward");
        }
        return Ok(repo
            .refs()
            .update_if(name, &Reference::Direct(right), &left.into())?);
    }
    let base = Notes::at(repo, name, common)?;
    let objects: BTreeSet<_> = base.iter().chain(theirs.iter()).map(|(id, _)| id).collect();
    let mut message = format!("Merged notes from {other} into {name}");
    let mut conflicts = BTreeMap::new();
    for id in objects {
        let (a, b, c) = (base.get(&id), ours.get(&id), theirs.get(&id));
        if c == a || b == c {
            continue;
        }
        if b == a {
            ours.combine(id, c, Combine::Overwrite)?;
            continue;
        }
        if let Some((text, how)) = method {
            if !quiet {
                println!("{text} for {id}");
            }
            if strategy != "ours" {
                ours.combine(id, c, how)?;
            }
            continue;
        }
        if !quiet {
            println!("Auto-merging notes for {id}");
        }
        let bytes = match (ours.read(&id)?, theirs.read(&id)?) {
            (Some(local), Some(remote)) => {
                let original = base.read(&id)?.unwrap_or_default();
                let binary = [&original, &local, &remote]
                    .iter()
                    .any(|v| puregit::diff::is_binary(v));
                let bytes = if binary {
                    local
                } else {
                    let opts = Merge3Options::new().with_labels(
                        name.as_bytes(),
                        b"base",
                        other.as_bytes(),
                    );
                    let result = merge3_with(&original, &local, &remote, &opts);
                    if !result.conflicted {
                        ours.set(id, &result.merged)?;
                        continue;
                    }
                    result.merged
                };
                let kind = if a.is_some() { "content" } else { "add/add" };
                println!("CONFLICT ({kind}): Merge conflict in notes for object {id}");
                bytes
            }
            (Some(data), None) | (None, Some(data)) => {
                let (gone, kept) = if b.is_some() {
                    (&other[..], name)
                } else {
                    (name, &other[..])
                };
                println!(
                    "CONFLICT (delete/modify): Notes for object {id} deleted in {gone} and modified in {kept}. Version from {kept} left in tree."
                );
                data
            }
            (None, None) => unreachable!(),
        };
        ours.remove(&id);
        conflicts.insert(id, bytes);
    }
    if !conflicts.is_empty() {
        message.push_str("\n\nConflicts:\n");
        for id in conflicts.keys() {
            message.push_str(&format!("\t{id}\n"));
        }
    }
    let result = ours.write_commit(
        vec![left, right],
        ident(repo, "AUTHOR")?,
        ident(repo, "COMMITTER")?,
        message.into_bytes(),
    )?;
    if conflicts.is_empty() {
        repo.refs()
            .update_if(name, &Reference::Direct(result), &left.into())?;
        return Ok(());
    }
    save(&dir, name, result, &conflicts)?;
    Err(Fail::Code(1,"Automatic notes merge failed. Fix conflicts in .git/NOTES_MERGE_WORKTREE and commit the result with 'git notes merge --commit', or abort the merge with 'git notes merge --abort'.".into()))
}

fn save(
    dir: &WorkDir,
    name: &str,
    result: ObjectId,
    conflicts: &BTreeMap<ObjectId, Vec<u8>>,
) -> CmdResult {
    dir.create_dir_all(WORK)?;
    let work = dir.subdir(WORK)?;
    if !work.list_root()?.is_empty() {
        return Err("NOTES_MERGE_WORKTREE is not empty".into());
    }
    let target = format!("ref: {name}\n");
    let mut created = Vec::new();
    let mut wrote_target = false;
    let res = dir.write_atomic_with(PARTIAL, 0o666, |file| {
        if dir.kind(PARTIAL)?.is_some() {
            return Err(puregit::Error::Reference(
                "a notes merge is already in progress".into(),
            ));
        }
        writeln!(file, "{result}")?;
        drop(dir.create_new(TARGET, target.as_bytes(), false)?);
        wrote_target = true;
        for (id, data) in conflicts {
            let path = id.to_hex();
            drop(work.create_new(path.as_bytes(), data, false)?);
            created.push((path, data));
        }
        Ok(())
    });
    if res.is_err() {
        for (path, data) in created {
            if work.read_file(path.as_bytes())?.as_ref() == Some(data) {
                work.remove_file(path.as_bytes())?;
            }
        }
        if wrote_target && dir.read_file(TARGET)?.as_deref() == Some(target.as_bytes()) {
            dir.remove_file(TARGET)?;
        }
    }
    Ok(res?)
}

fn resume(repo: &Repository, dir: &WorkDir, commit: bool) -> CmdResult {
    let Some(raw) = dir.read_file(PARTIAL)? else {
        return if commit {
            Err("failed to read ref NOTES_MERGE_PARTIAL".into())
        } else {
            Ok(())
        };
    };
    let id = ObjectId::from_hex(repo.algo(), lossy(&raw).trim())?;
    let target = dir
        .read_file(TARGET)?
        .ok_or("failed to read ref NOTES_MERGE_REF")?;
    let Reference::Symbolic(name) = Reference::parse(repo.algo(), &target)? else {
        return Err("invalid NOTES_MERGE_REF".into());
    };
    if !name.starts_with("refs/notes/") {
        return Err("invalid NOTES_MERGE_REF".into());
    }
    let partial = read_commit(repo, &id)?;
    if partial.parents.len() != 2 {
        return Err("invalid notes merge parents".into());
    }
    let message = lossy(&partial.message);
    let (_, paths) = message
        .split_once("\n\nConflicts:\n")
        .ok_or("invalid partial notes merge")?;
    let work = dir.subdir(WORK)?;
    let mut entries = Vec::new();
    for line in paths.lines() {
        let object = ObjectId::from_hex(repo.algo(), line.trim())?;
        let file = object.to_hex();
        if let Some(data) = work.read_file(file.as_bytes())? {
            entries.push((object, file, data));
        }
    }
    if commit {
        let mut notes = Notes::at(repo, &name, Some(id))?;
        for (object, _, data) in &entries {
            notes.set(*object, data)?;
        }
        let old = partial.parents[0];
        let new = notes.write_commit(
            partial.parents,
            ident(repo, "AUTHOR")?,
            ident(repo, "COMMITTER")?,
            partial.message,
        )?;
        repo.refs()
            .update_if(&name, &Reference::Direct(new), &old.into())?;
    }
    // Only clean up paths listed in the partial commit. A concurrent
    // edit or an unrelated file in the resolution directory must survive.
    for (_, file, data) in entries {
        if work.read_file(file.as_bytes())?.as_ref() == Some(&data) {
            work.remove_file(file.as_bytes())?;
        }
    }
    if dir.read_file(TARGET)?.as_ref() == Some(&target)
        && dir.read_file(PARTIAL)?.as_ref() == Some(&raw)
    {
        dir.remove_file(TARGET)?;
        dir.remove_file(PARTIAL)?;
    }
    Ok(())
}
