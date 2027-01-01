use super::*;

/// `reset [--soft|--mixed|--hard|--merge] [-q] [<commit>]` — move the current branch to
/// `<commit>` (default `HEAD`); `--mixed` (default) also resets the index,
/// `--hard` also overwrites the working tree, `--soft` moves the ref only.
pub(super) fn cmd_reset(args: &[String]) -> CmdResult {
    use puregit::repository::ResetMode;
    const SYN: &str = "reset [--mixed | --soft | --hard | --merge] [-q] [<commit>]";

    let mut mode = ResetMode::Mixed;
    let mut quiet = false;
    let mut target = None;
    for arg in args {
        match arg.as_str() {
            "--soft" => mode = ResetMode::Soft,
            "--mixed" => mode = ResetMode::Mixed,
            "--hard" => mode = ResetMode::Hard,
            "--merge" => mode = ResetMode::Merge,
            "-q" | "--quiet" => quiet = true,
            other if other.starts_with('-') => return Err(unknown_option("reset", other, SYN)),
            other => target = Some(other.to_string()),
        }
    }
    let target = target.unwrap_or_else(|| "HEAD".to_string());

    let repo = open_here()?;
    let commit = resolve_commit(&repo, &target)?;
    if mode == ResetMode::Soft
        && (repo.merge_state()?.is_some() || repo.index()?.entries.iter().any(|e| e.stage != 0))
    {
        return Err("Cannot do a soft reset in the middle of a merge.".into());
    }
    if let Err(e) = repo.reset_to(mode, &commit, &target) {
        return Err(match e {
            puregit::Error::WouldOverwrite(o) => reset_refused(&o, &target),
            e => e.into(),
        });
    }
    if mode != ResetMode::Soft {
        stash::finish_auto(&repo, false, false)?;
    }
    if quiet {
        return Ok(());
    }
    match mode {
        ResetMode::Hard => println!("HEAD is now at {}", one_line(&repo, &commit)),
        // Inside the git directory there are no files to compare with.
        ResetMode::Mixed if repo.work_tree().is_none() => {}
        ResetMode::Mixed => unstaged(&repo)?,
        ResetMode::Soft | ResetMode::Merge => {}
    }
    Ok(())
}

pub(super) fn unstaged(repo: &Repository) -> CmdResult {
    let st = puregit::status::status(repo)?;
    if !st.unstaged.is_empty() {
        let mut out = String::from("Unstaged changes after reset:\n");
        for (p, c) in &st.unstaged {
            let l = match c {
                puregit::status::Change::Deleted => 'D',
                _ => 'M',
            };
            out.push_str(&format!("{l}\t{}\n", quote_path(p)));
        }
        emit(out.as_bytes());
    }
    Ok(())
}

/// Reports a refused `reset` to `target` (or an aborted merge) in git's words.
pub(super) fn reset_refused(o: &Overwrites, target: &str) -> Fail {
    let dir = o.directories.first();
    let file = o.untracked_overwritten.first();
    let msg = match (o.local_changes.first(), dir, file) {
        (Some(p), _, _) => not_up_to_date(p),
        (_, Some(p), _) => [
            b"error: Updating '",
            &p[..],
            b"' would lose untracked files in it\n",
        ]
        .concat(),
        (_, _, p) => untracked_in_the_way(p.map_or(b"", |p| p)),
    };
    emit_err(&msg);
    Fail::Fatal(format!(
        "Could not reset index file to revision '{target}'."
    ))
}

/// What git says about an untracked file it may not overwrite, where it only
/// names the first one.
pub(super) fn untracked_in_the_way(path: &[u8]) -> Vec<u8> {
    [
        b"error: Untracked working tree file '",
        path,
        b"' would be overwritten by merge.\n",
    ]
    .concat()
}
