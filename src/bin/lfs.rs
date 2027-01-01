use super::*;

pub(super) fn cmd_lfs(args: &[String]) -> CmdResult {
    use puregit::lfs::Pointer;
    let sub = args.first().map(String::as_str).unwrap_or("");
    let repo = open_here()?;
    match sub {
        "track" => {
            let pattern = args.get(1).ok_or("lfs track: missing <pattern>")?;
            repo.lfs_track(pattern)?;
            println!("Tracking \"{pattern}\"");
            Ok(())
        }
        "ls-files" => {
            let index = repo.index()?;
            for entry in &index.entries {
                if entry.stage != 0 {
                    continue;
                }
                if let Ok((_, blob)) = repo.objects().read(&entry.id)
                    && let Ok(ptr) = Pointer::parse(&blob)
                {
                    println!(
                        "{} * {}",
                        &ptr.oid[..10],
                        String::from_utf8_lossy(&entry.path)
                    );
                }
            }
            Ok(())
        }
        "pull" => cmd_lfs_pull(&repo),
        other => Err(format!("lfs: unknown subcommand '{other}' (try track|ls-files|pull)").into()),
    }
}

#[cfg(feature = "http")]
pub(super) fn cmd_lfs_pull(repo: &Repository) -> CmdResult {
    use puregit::lfs::batch::Operation;
    use puregit::lfs::transfer::LfsClient;

    let url = repo
        .effective_config()?
        .get("remote", Some("origin"), "url")
        .map(String::from)
        .ok_or("lfs pull: no remote.origin.url configured")?;
    let client = LfsClient::new(LfsClient::endpoint_from_remote(&url));

    let n = repo.lfs_smudge_worktree(|p| {
        let results = client.batch(Operation::Download, std::slice::from_ref(p))?;
        let action = results
            .first()
            .and_then(|r| r.download.as_ref())
            .ok_or_else(|| puregit::Error::Protocol("lfs pull: no download action".into()))?;
        client.download(p, action)
    })?;
    println!("Downloaded {n} LFS object(s).");
    Ok(())
}

#[cfg(not(feature = "http"))]
pub(super) fn cmd_lfs_pull(_repo: &Repository) -> CmdResult {
    Err("lfs pull: this build lacks the `http` feature".into())
}
