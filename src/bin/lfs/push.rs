//! Explicit uploads, separate from publishing Git refs.
use super::*;
use puregit::lfs::Pointer;

const USAGE: &str = "[--dry-run] [--all | --object-id] [--stdin] <remote> [<ref>...]";

pub(super) fn run(repo: &Repository, args: &[String]) -> CmdResult {
    use std::io::BufRead;
    let (mut dry_run, mut all, mut by_id, mut stdin) = (false, false, false, false);
    let mut positional = Vec::new();
    let mut options = true;
    for arg in args {
        match arg.as_str() {
            "--" if options => options = false,
            "--dry-run" if options => dry_run = true,
            "--all" if options => all = true,
            "--object-id" if options => by_id = true,
            "--stdin" if options => stdin = true,
            s if options && s.starts_with('-') => return Err(unknown_option("lfs push", s, USAGE)),
            _ => positional.push(arg.clone()),
        }
    }
    if positional.is_empty() || (stdin && positional.len() > 1) {
        return Err(usage("lfs push", USAGE));
    }
    let remote = positional.remove(0);
    if stdin {
        for line in std::io::stdin().lock().lines() {
            let line = line?;
            if !line.is_empty() {
                positional.push(line);
            }
        }
    }
    if positional.is_empty() && (by_id || !all) {
        let msg = if by_id {
            "At least one object ID must be supplied with --object-id"
        } else {
            "At least one ref must be supplied without --all"
        };
        return Err(Fail::Code(1, msg.into()));
    }
    let common = WorkDir::open(repo.common_dir())?;
    let mut pointers = Vec::new();
    if by_id {
        let mut seen = BTreeSet::new();
        for oid in positional {
            if !seen.insert(oid.clone()) {
                continue;
            }
            let mut pointer = Pointer { oid, size: 0 };
            let path = media_path(&pointer)?;
            let file = common.open_file(path.as_bytes()).map_err(|err| {
                Fail::Code(2, format!("Unable to stat local media path: {path}: {err}"))
            })?;
            pointer.size = file.metadata()?.len();
            if dry_run {
                println!(
                    "push {} => {}",
                    pointer.oid,
                    repo.common_dir().join(path).display()
                );
            }
            pointers.push(pointer);
        }
    } else {
        pointers = outgoing(repo, &remote, &positional, all, dry_run)?;
    }
    if dry_run || pointers.is_empty() {
        return Ok(());
    }
    let client = super::transfer_client(repo, &remote, true)?;
    for batch in pointers.chunks(100) {
        client.upload_batch(batch, |pointer| {
            common
                .open_file(media_path(pointer)?.as_bytes())
                .map_err(|err| {
                    puregit::Error::Io(format!("lfs push: cannot open {}: {err}", pointer.oid))
                })
        })?;
    }
    Ok(())
}

fn media_path(pointer: &Pointer) -> puregit::Result<String> {
    Ok(format!("lfs/objects/{}", pointer.storage_path()?))
}

// Like git rev-list --objects, deduplicate subtrees and blobs across the
// entire history. A historical pointer remains uploadable even when the
// path's current attributes no longer select the LFS filter.
fn outgoing(
    repo: &Repository,
    remote: &str,
    names: &[String],
    all: bool,
    dry_run: bool,
) -> Result<Vec<Pointer>, Fail> {
    let db = repo.objects();
    let mut tips = Vec::new();
    if names.is_empty() {
        for (name, id) in repo.refs().list()? {
            if name.starts_with("refs/heads/") || name.starts_with("refs/tags/") {
                match db.read_object(&id)? {
                    Object::Commit(_) => tips.push(id),
                    Object::Tag(_) => {
                        let peeled =
                            peel_tags(repo, id).map_err(|_| format!("invalid tag {name}"))?;
                        if matches!(db.read_object(&peeled)?, Object::Commit(_)) {
                            tips.push(peeled);
                        }
                    }
                    _ => {}
                }
            }
        }
    } else {
        for name in names {
            tips.push(resolve_commit(repo, name)?);
        }
    }
    let mut seen = if all {
        BTreeSet::new()
    } else {
        let prefix = format!("refs/remotes/{remote}/");
        let haves: Vec<_> = repo
            .refs()
            .list()?
            .into_iter()
            .filter_map(|(name, id)| name.starts_with(&prefix).then_some(id))
            .collect();
        puregit::walk::reachable_objects(db, &haves)?
    };
    let shallow: BTreeSet<_> = repo.shallow()?.into_iter().collect();
    let mut sizes = BTreeMap::new();
    let mut pointers = Vec::new();
    tips.reverse();
    while let Some(id) = tips.pop() {
        if !seen.insert(id) {
            continue;
        }
        let commit = Commit::parse(repo.algo(), &db.read_typed(&id, ObjectType::Commit)?)?;
        if !shallow.contains(&id) {
            tips.extend(commit.parents.into_iter().rev());
        }
        if !seen.insert(commit.tree) {
            continue;
        }
        puregit::walk::visit_tree(db, &commit.tree, |path, entry| {
            if !matches!(
                entry.mode,
                FileMode::Tree | FileMode::Regular | FileMode::Executable
            ) || !seen.insert(entry.id)
            {
                return Ok(false);
            }
            if entry.mode == FileMode::Tree {
                return Ok(true);
            }
            let blob = db.read_typed(&entry.id, ObjectType::Blob)?;
            if let Ok(pointer) = Pointer::parse(&blob)
                && pointer.size != 0
            {
                if let Some(previous) = sizes.insert(pointer.oid.clone(), pointer.size) {
                    if previous != pointer.size {
                        return Err(puregit::Error::Protocol(
                            "lfs push: inconsistent pointer sizes".into(),
                        ));
                    }
                } else {
                    if dry_run {
                        println!("push {} => {}", pointer.oid, String::from_utf8_lossy(path));
                    }
                    pointers.push(pointer);
                }
            }
            Ok(false)
        })?;
    }
    Ok(pointers)
}
