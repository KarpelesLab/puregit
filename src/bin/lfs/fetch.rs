//! Collect unique, missing pointers across selected snapshots. Only the
//! batch metadata is held in memory during transfer.
use super::*;
use puregit::lfs::{Pointer, batch::Operation};

pub(super) fn run(repo: &Repository, args: &[String]) -> CmdResult {
    let mut positional = Vec::new();
    let mut dry_run = false;
    for arg in args {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            s if s.starts_with('-') => {
                return Err(unknown_option(
                    "lfs fetch",
                    s,
                    "[--dry-run] [remote [ref...]]",
                ));
            }
            s => positional.push(s),
        }
    }
    let remote = positional.first().copied().unwrap_or("origin");
    let refs = positional
        .get(1..)
        .filter(|s| !s.is_empty())
        .unwrap_or(&["HEAD"]);
    let store = repo.lfs_store();
    let mut objects = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for name in refs {
        let tree = resolve_tree(repo, name)?;
        let mut files = Vec::new();
        puregit::walk::visit_tree(repo.history(), &tree, |path, entry| {
            if matches!(entry.mode, FileMode::Regular | FileMode::Executable)
                && !seen.contains(&entry.id)
            {
                files.push((path.to_vec(), entry.id));
            }
            Ok(entry.mode == FileMode::Tree)
        })?;
        let attrs =
            repo.snapshot_attributes(Some(&tree), files.iter().map(|(p, _)| p.as_slice()))?;
        let ids: Vec<_> = files
            .into_iter()
            .filter_map(|(path, id)| (attrs.is_lfs(&path) && seen.insert(id)).then_some(id))
            .collect();
        repo.prefetch_objects(ids.iter().copied())?;
        for id in ids {
            let data = repo.history().read_typed(&id, ObjectType::Blob)?;
            if let Ok(pointer) = Pointer::parse(&data)
                && pointer.size > 0
                && !store.contains(&pointer.oid)
            {
                if objects.get(&pointer.oid).is_some_and(|p| p != &pointer) {
                    return Err("lfs fetch: inconsistent pointer sizes".into());
                }
                objects.insert(pointer.oid.clone(), pointer);
            }
        }
    }
    if dry_run {
        for id in objects.keys() {
            println!("{id}");
        }
        return Ok(());
    }
    if objects.is_empty() {
        return Ok(());
    }
    let client = client(repo, remote)?;
    Ok(download(
        repo,
        &client,
        &objects.into_values().collect::<Vec<_>>(),
    )?)
}

pub(super) fn download(
    repo: &Repository,
    client: &puregit::lfs::transfer::LfsClient,
    pointers: &[Pointer],
) -> puregit::Result<()> {
    let common = WorkDir::open(repo.common_dir())?;
    for batch in pointers.chunks(100) {
        let actions = client.batch(Operation::Download, batch)?;
        let mut by_id = BTreeMap::new();
        for action in actions {
            if by_id.insert(action.oid.clone(), action).is_some() {
                return Err(puregit::Error::Protocol(
                    "lfs fetch: duplicate action".into(),
                ));
            }
        }
        for pointer in batch {
            let result = by_id
                .remove(&pointer.oid)
                .filter(|r| r.size == pointer.size && r.error.is_none())
                .and_then(|r| r.download)
                .ok_or_else(|| {
                    puregit::Error::Protocol(format!(
                        "lfs fetch: no matching download action for {}",
                        pointer.oid
                    ))
                })?;
            let path = format!("lfs/objects/{}", pointer.storage_path()?);
            common.create_dir_all(path.rsplit_once('/').unwrap().0.as_bytes())?;
            if common.kind(path.as_bytes())?.is_none() {
                common.write_atomic_with(path.as_bytes(), 0o644, |file| {
                    client.download_to(pointer, &result, file)
                })?;
            }
        }
    }
    Ok(())
}
