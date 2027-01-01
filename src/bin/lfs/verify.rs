//! Verify changed paths against Git LFS locks before publishing any refs.
//! Use physical commit and tree objects, like the push pack writer.
use super::*;
use puregit::{config::Config, protocol::RefUpdateCommand};

pub(crate) fn check(
    repo: &Repository,
    cfg: &Config,
    remote: &str,
    url: &str,
    advertised: &BTreeMap<String, ObjectId>,
    commands: &[RefUpdateCommand],
) -> CmdResult {
    if commands.iter().all(|cmd| cmd.new.is_zero()) {
        return Ok(());
    }
    let explicit = cfg
        .get("lfs", None, "pushurl")
        .or_else(|| cfg.get("remote", Some(remote), "lfspushurl"))
        .or_else(|| cfg.get("lfs", None, "url"))
        .or_else(|| cfg.get("remote", Some(remote), "lfsurl"));
    let base = url.trim_end_matches('/');
    let endpoint = explicit.map(str::to_owned).unwrap_or_else(|| {
        let suffix = if base.ends_with(".git") { "" } else { ".git" };
        format!("{base}{suffix}/info/lfs")
    });
    let mode = cfg
        .get("lfs", Some(endpoint.trim_end_matches('/')), "locksverify")
        .or_else(|| cfg.get("lfs", None, "locksverify"))
        .map(|s| status_bool(s).ok_or("invalid LFS locksverify value"))
        .transpose()?;
    if mode == Some(false) {
        return Ok(());
    }
    let mandatory = mode == Some(true);
    // Avoid contacting an extra service on pushes from non-LFS projects.
    if !mandatory
        && (explicit.is_none() && !repo.common_dir().join("lfs").is_dir()
            || !(endpoint.starts_with("https://") || endpoint.starts_with("http://")))
    {
        return Ok(());
    }
    #[cfg(not(feature = "http"))]
    {
        let _ = (advertised, remote);
        if mandatory {
            return Err("LFS lock verification requires the http feature".into());
        }
        Ok(())
    }
    #[cfg(feature = "http")]
    {
        use puregit::lfs::transfer::{LfsClient, LockQuery};
        let client = LfsClient::new(endpoint).with_config(cfg, Some(remote))?;
        let mut conflicts = BTreeSet::new();
        let mut excluded = None;
        for cmd in commands.iter().filter(|cmd| !cmd.new.is_zero()) {
            let query = LockQuery {
                reference: Some(&cmd.name),
                ..Default::default()
            };
            let page = match super::locks::collect(&client, query, true) {
                Ok(page) => page,
                Err(e) if mandatory => return Err(e),
                Err(_) => {
                    eprintln!("warning: unable to verify Git LFS locks");
                    continue;
                }
            };
            if page.theirs.is_empty() {
                continue;
            }
            let paths: BTreeMap<_, _> = page
                .theirs
                .iter()
                .map(|lock| (lock.path.as_bytes(), lock))
                .collect();
            // A one-commit update based on the advertised tip needs no
            // ancestry walk. Share the exclusion set across larger updates.
            let direct = if !cmd.old.is_zero() && cmd.name.starts_with("refs/heads/") {
                let data = repo.objects().read_typed(&cmd.new, ObjectType::Commit)?;
                Commit::parse(repo.algo(), &data)?.parents == [cmd.old]
            } else {
                false
            };
            let immediate = BTreeSet::from([cmd.old]);
            let boundary = if direct {
                &immediate
            } else {
                if excluded.is_none() {
                    let tips: Vec<_> = advertised
                        .iter()
                        .filter(|(name, _)| name.starts_with("refs/heads/"))
                        .map(|(_, id)| *id)
                        .collect();
                    excluded = Some(
                        puregit::walk::RevWalk::new(repo.objects(), &tips)
                            .map(|item| item.map(|(id, _)| id))
                            .collect::<puregit::Result<BTreeSet<_>>>()?,
                    );
                }
                excluded.as_ref().unwrap()
            };
            for path in changed(repo, cmd.new, boundary, &paths)? {
                let lock = paths[path.as_slice()];
                let owner = lock.owner.as_deref().unwrap_or("unknown owner");
                let branch = cmd.name.strip_prefix("refs/heads/").unwrap_or(&cmd.name);
                conflicts.insert(format!("* {} - {owner} (refs: {branch})", lock.path));
            }
        }
        if !conflicts.is_empty() {
            eprintln!("Unable to push locked files:");
            for conflict in conflicts {
                eprintln!("{conflict}");
            }
            if mandatory {
                return Err(Fail::Code(1, "Cannot update locked files.".into()));
            }
            eprintln!("warning: The above files would have halted this push.");
        }
        Ok(())
    }
}

#[cfg(feature = "http")]
fn changed(
    repo: &Repository,
    mut tip: ObjectId,
    excluded: &BTreeSet<ObjectId>,
    locks: &BTreeMap<&[u8], &puregit::lfs::transfer::FileLock>,
) -> Result<BTreeSet<Vec<u8>>, Fail> {
    use puregit::walk::{TreeVisit, visit_tree_changes};
    let db = repo.objects();
    let mut seen = BTreeSet::new();
    let mut found = BTreeSet::new();
    let mut prefixes = BTreeSet::new();
    for path in locks.keys() {
        for (i, _) in path.iter().enumerate().filter(|(_, c)| **c == b'/') {
            prefixes.insert(&path[..i]);
        }
    }
    // Follow annotated tags, including tags that point at other tags.
    while seen.insert(tip) {
        match db.read_object(&tip)? {
            Object::Tag(tag) => tip = tag.object,
            Object::Commit(_) => break,
            _ => return Ok(found),
        }
    }
    let mut pending = vec![tip];
    seen.clear();
    while let Some(id) = pending.pop() {
        if excluded.contains(&id) || !seen.insert(id) {
            continue;
        }
        let commit = Commit::parse(repo.algo(), &db.read_typed(&id, ObjectType::Commit)?)?;
        let mut before = None;
        for (i, parent) in commit.parents.iter().enumerate() {
            if db.contains(parent) {
                pending.push(*parent);
                if i == 0 {
                    before = Some(
                        Commit::parse(repo.algo(), &db.read_typed(parent, ObjectType::Commit)?)?
                            .tree,
                    );
                }
            }
        }
        visit_tree_changes(db, before, Some(commit.tree), |path, _, new| {
            if let Some((mode, _)) = new {
                if mode == FileMode::Tree && prefixes.contains(path) {
                    return TreeVisit::Descend;
                }
                if matches!(mode, FileMode::Regular | FileMode::Executable)
                    && locks.contains_key(path)
                {
                    found.insert(path.to_vec());
                    if found.len() == locks.len() {
                        return TreeVisit::Stop;
                    }
                }
            }
            TreeVisit::Skip
        })?;
        if found.len() == locks.len() {
            break;
        }
    }
    Ok(found)
}
