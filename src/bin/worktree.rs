use super::*;
use puregit::config::Config;
use puregit::remote::Refspec;

const WORKTREE_ADD_SYN: &str = "add [-f] [--detach] [--checkout] [--lock [--reason <string>]]\n                        [(-b | -B) <new-branch>] <path> [<commit-ish>]";

/// `worktree add|list|lock|move|prune|remove|repair|unlock` — manages linked worktrees.
pub(super) fn cmd_worktree(args: &[String]) -> CmdResult {
    let usages = || {
        [
            WORKTREE_ADD_SYN,
            "list [-v | --porcelain [-z]]",
            "lock [--reason <string>] <worktree>",
            "move [-f] <worktree> <new-path>",
            "repair [<path>...]",
            "prune [-n] [-v] [--expire <expire>]",
            "remove [-f] <worktree>",
            "unlock <worktree>",
        ]
        .join("\n   or: git worktree ")
    };
    let Some(sub) = args.first() else {
        let usages = usages();
        return Err(Fail::Usage(format!(
            "error: need a subcommand\nusage: git worktree {usages}"
        )));
    };
    let rest = &args[1..];
    match sub.as_str() {
        "add" => worktree_add(rest),
        "list" => worktree_list(rest),
        "lock" => worktree_lock(rest),
        "prune" => worktree_prune(rest),
        "remove" => worktree_remove(rest),
        "unlock" => {
            let [arg] = rest else {
                return Err(usage("worktree", "unlock <worktree>"));
            };
            let repo = open_here()?;
            let worktree = the_worktree(&repo, arg)?;
            // Named in messages as it was given.
            if worktree.name.is_some() && worktree.locked.is_none() {
                return Err(format!("'{arg}' is not locked").into());
            }
            repo.unlock_worktree(&worktree).map_err(plain)
        }
        "move" | "repair" => relocate(sub, rest),
        _ => Err(Fail::Usage(format!(
            "error: unknown subcommand: `{sub}'\nusage: git worktree {}",
            usages()
        ))),
    }
}

fn enable_relative(repo: &Repository) -> CmdResult {
    let before = repo.config()?;
    if before.get_bool("extensions", None, "relativeworktrees") != Some(true) {
        let mut after = before.clone();
        after.set("core", None, "repositoryformatversion", "1");
        after.set("extensions", None, "relativeworktrees", "true");
        config::save(repo, &before, &after)?;
    }
    Ok(())
}

fn relocate(sub: &str, args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut force = 0u8;
    let mut relative = repo
        .effective_config()?
        .get_bool("worktree", None, "userelativepaths")
        == Some(true);
    let mut paths = Vec::new();
    let mut args = args.iter().map(String::as_str);
    let syn = if sub == "move" {
        "move [-f] <worktree> <new-path>"
    } else {
        "repair [<path>...]"
    };
    while let Some(arg) = args.next() {
        match arg {
            "--relative-paths" => relative = true,
            "--no-relative-paths" => relative = false,
            "-f" | "--force" if sub == "move" => force = force.saturating_add(1),
            "-ff" if sub == "move" => force = 2,
            "--" => {
                paths.extend(args);
                break;
            }
            s if s.starts_with('-') => return Err(unknown_option("worktree", s, syn)),
            _ => paths.push(arg),
        }
    }
    if sub == "move" && paths.len() != 2 {
        return Err(usage("worktree", syn));
    }
    if relative {
        enable_relative(&repo)?;
    }
    if sub == "move" {
        let tree = the_worktree(&repo, paths[0])?;
        if tree.name.is_none() {
            return Err(format!("'{}' is a main working tree", paths[0]).into());
        }
        return repo
            .move_worktree(&tree, Path::new(paths[1]), force, relative)
            .map_err(plain);
    }
    let mut failed = false;
    let mut repair = |path: &Path| match repo.repair_worktree(path, relative) {
        Ok(messages) => {
            for message in messages {
                eprintln!("{message}");
            }
        }
        Err(e) => {
            failed = true;
            eprintln!("error: {e}");
        }
    };
    if paths.is_empty()
        && let Some(root) = repo.work_tree()
    {
        repair(root);
    }
    for path in paths {
        repair(Path::new(path));
    }
    // Also check the return links, e.g. when only the main directory moved.
    for wt in repo.worktree_list()? {
        if wt.name.is_some()
            && wt.path.is_dir()
            && WorkDir::open(&wt.path)?.kind(b".git")?.is_some()
        {
            repair(&wt.path);
        }
    }
    if failed {
        Err(Fail::Code(1, String::new()))
    } else {
        Ok(())
    }
}

/// The worktree that `arg` names on the command line.
fn the_worktree(repo: &Repository, arg: &str) -> Result<Worktree, Fail> {
    repo.find_worktree(Path::new(arg))?
        .ok_or_else(|| format!("'{arg}' is not a working tree").into())
}

/// Match remote branches through the configured fetch refspecs. A default
/// remote can disambiguate the same branch name on several remotes.
fn remote_start(repo: &Repository, cfg: &Config, name: &str) -> Option<String> {
    let source = format!("refs/heads/{name}");
    let mut refs = BTreeSet::new();
    for remote in cfg.subsections("remote") {
        for spec in cfg.get_all("remote", Some(remote), "fetch") {
            if let Some(dest) = Refspec::parse(spec).ok().and_then(|r| r.dst_for(&source))
                && repo.refs().resolve(&dest).is_ok()
            {
                if cfg.get("checkout", None, "defaultremote") == Some(remote) {
                    return Some(dest);
                }
                refs.insert(dest);
            }
        }
    }
    if refs.len() == 1 {
        refs.pop_first()
    } else {
        None
    }
}

fn tracking(
    repo: &Repository,
    cfg: &Config,
    start: &str,
    name: &str,
    track: Option<bool>,
) -> Result<Option<(String, String)>, Fail> {
    if track == Some(false) {
        return Ok(None);
    }
    let setting = cfg
        .get("branch", None, "autosetupmerge")
        .unwrap_or("true")
        .to_ascii_lowercase();
    if track.is_none() && matches!(setting.as_str(), "no" | "0" | "false" | "off") {
        return Ok(None);
    }
    let full = if start == "HEAD" {
        head_branch(repo)
    } else {
        dwim_ref_name(repo, start)
    };
    if let Some(full) = full {
        if let Some(branch) = full.strip_prefix("refs/heads/") {
            if track == Some(true) || setting == "always" {
                return Ok(Some((".".into(), full)));
            }
            if setting == "inherit" {
                return Ok(puregit::remote::branch_tracking(cfg, branch));
            }
        } else {
            for remote in cfg.subsections("remote") {
                for spec in cfg.get_all("remote", Some(remote), "fetch") {
                    if let Some(src) = Refspec::parse(spec)?.src_for(&full) {
                        if track.is_none()
                            && (setting == "inherit"
                                || setting == "simple"
                                    && src.strip_prefix("refs/heads/") != Some(name))
                        {
                            return Ok(None);
                        }
                        return Ok(Some((remote.into(), src)));
                    }
                }
            }
        }
    }
    if track == Some(true) {
        return Err(format!(
            "cannot set up tracking information; starting point '{start}' is not a branch"
        )
        .into());
    }
    Ok(None)
}

/// `worktree add <path> [<commit-ish>]` — checks out a branch or commit in a new
/// linked worktree. Without either, a branch named after the directory is
/// checked out, and created first if there is none.
fn worktree_add(args: &[String]) -> CmdResult {
    let bad_usage = || usage("worktree", WORKTREE_ADD_SYN);
    let (mut quiet, mut detach, mut lock) = (false, false, false);
    let mut checkout = true;
    let mut orphan = false;
    let mut relative = None;
    let (mut track, mut guess) = (None, None);
    let mut force = 0u8;
    // The branch to create, and whether it may exist already (`-B`).
    let mut create: Option<(String, bool)> = None;
    let mut reason = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "-f" | "--force" => force = force.saturating_add(1),
            "-q" | "--quiet" => quiet = true,
            "-d" | "--detach" => detach = true,
            "--relative-paths" => relative = Some(true),
            "--no-relative-paths" => relative = Some(false),
            "--orphan" => orphan = true,
            "--track" | "--track=direct" | "-t" => track = Some(true),
            "--no-track" => track = Some(false),
            "--guess-remote" => guess = Some(true),
            "--no-guess-remote" => guess = Some(false),
            "--checkout" => checkout = true,
            "--no-checkout" => checkout = false,
            "--lock" => lock = true,
            "-b" | "-B" => {
                let name = args.next().ok_or_else(|| {
                    Fail::Usage(format!("error: switch `{}' requires a value", &a[1..]))
                })?;
                if create.is_some() {
                    detach = true; // refused below
                }
                create = Some((name.clone(), a == "-B"));
            }
            "--reason" => reason = Some(args.next().ok_or_else(bad_usage)?.clone()),
            s if s.starts_with("--reason=") => reason = Some(s["--reason=".len()..].into()),
            "--" => positional.extend(args.by_ref().map(String::as_str)),
            s if s.starts_with('-') && s.len() > 1 => {
                return Err(unknown_option("worktree", s, WORKTREE_ADD_SYN));
            }
            s => positional.push(s),
        }
    }
    if detach && create.is_some() {
        return Err("options '-b', '-B', and '--detach' cannot be used together".into());
    }
    if reason.is_some() && !lock {
        return Err("the option '--reason' requires '--lock'".into());
    }
    let (path, commit_ish) = match positional[..] {
        [path] => (path, None),
        [path, commit_ish] => (path, Some(commit_ish)),
        _ => return Err(bad_usage()),
    };

    if orphan {
        if commit_ish.is_some() {
            return Err("option '--orphan' and commit-ish cannot be used together".into());
        }
        for (bad, flag) in [
            (detach, "--detach"),
            (!checkout, "--no-checkout"),
            (track == Some(true), "--track"),
        ] {
            if bad {
                return Err(
                    format!("options '--orphan' and '{flag}' cannot be used together").into(),
                );
            }
        }
    }
    let repo = open_here()?;
    let exists = |name: &str| repo.refs().lookup(&format!("refs/heads/{name}")).is_ok();
    // The branch to check out, if it is one.
    let mut branch = create.as_ref().map(|(name, _)| name.clone());
    let mut new = create.is_some();
    if !detach && branch.is_none() {
        match commit_ish {
            Some(name) => branch = exists(name).then(|| name.to_string()),
            None => {
                let trimmed = path.trim_end_matches(std::path::is_separator);
                let name = trimmed.rsplit(std::path::is_separator).next();
                let name = name.unwrap_or_default().to_string();
                new = !exists(&name);
                branch = Some(name);
            }
        }
    }
    let cfg = repo.effective_config()?;
    let guess =
        guess.unwrap_or_else(|| cfg.get_bool("worktree", None, "guessremote") == Some(true));
    let mut start = commit_ish.unwrap_or("HEAD").to_owned();
    if !orphan && !detach && create.is_none() {
        if let Some(name) = commit_ish {
            if branch.is_none()
                && resolve_commit(&repo, name).is_err()
                && let Some(remote) = remote_start(&repo, &cfg, name)
            {
                branch = Some(name.into());
                start = remote;
                new = true;
            }
        } else if new
            && guess
            && let Some(remote) = remote_start(&repo, &cfg, branch.as_deref().unwrap())
        {
            start = remote;
        }
    }
    if !orphan
        && !detach
        && commit_ish.is_none()
        && start == "HEAD"
        && repo.head_id().is_err()
        && !repo
            .refs()
            .list()?
            .keys()
            .any(|name| name.starts_with("refs/heads/"))
    {
        if !quiet {
            eprintln!("No possible source branch, inferring '--orphan'");
        }
        orphan = true;
    }
    new |= orphan;
    let start = start.as_str();
    let commit = if orphan {
        ObjectId::zero(repo.algo())
    } else {
        resolve_commit(&repo, start)
            .map_err(|_| Fail::Fatal(format!("invalid reference: {start}")))?
    };

    let full = branch.as_ref().map(|name| format!("refs/heads/{name}"));
    let user = match &full {
        Some(full) => (repo.worktree_list()?.into_iter()).find(|w| w.uses(full)),
        None => None,
    };
    let may_exist = create.as_ref().is_some_and(|(_, reset)| *reset);
    let used = |name: &str, user: &Worktree| -> Fail {
        let at = worktree_name(user);
        format!("'{name}' is already used by worktree at '{at}'").into()
    };
    if may_exist
        && force == 0
        && let (Some(name), Some(user)) = (&branch, &user)
    {
        return Err(used(name, user));
    }
    let old = full
        .as_ref()
        .and_then(|full| repo.refs().resolve(full).ok());
    if !quiet {
        eprintln!(
            "Preparing worktree ({})",
            match (&branch, &old) {
                (Some(name), Some(old)) if may_exist => {
                    format!("resetting branch '{name}'; was at {}", abbrev(&repo, old))
                }
                (Some(name), _) if new => format!("new branch '{name}'"),
                (Some(name), _) => format!("checking out '{name}'"),
                (None, _) => format!("detached HEAD {}", abbrev(&repo, &commit)),
            }
        );
    }

    if track.is_some() && !new {
        return Err("--[no-]track can only be used if a new branch is created".into());
    }
    let upstream = if new && !orphan {
        tracking(&repo, &cfg, start, branch.as_deref().unwrap(), track)?
    } else {
        None
    };
    if orphan
        && let (Some(name), Some(full)) = (&branch, &full)
        && (!puregit::refs::is_valid_ref_name(full) || name.starts_with('-') || name == "HEAD")
    {
        return Err(format!("'{name}' is not a valid branch name").into());
    }
    let relative = relative
        .unwrap_or_else(|| cfg.get_bool("worktree", None, "userelativepaths") == Some(true));
    if relative {
        enable_relative(&repo)?;
    }
    let mut undo = None;
    if let (Some(name), Some(full), true) = (&branch, &full, new && !orphan) {
        // Git has another process of its own create the branch, which is
        // where this exit code is from.
        if !puregit::refs::is_valid_ref_name(full) || name.starts_with('-') {
            let message = format!("fatal: '{name}' is not a valid branch name");
            return Err(Fail::Code(255, message));
        }
        if exists(name) && !may_exist {
            let message = format!("fatal: a branch named '{name}' already exists");
            return Err(Fail::Code(255, message));
        }
        match &old {
            Some(old) => reset_branch(&repo, full, old, &commit, start)?,
            None => repo.create_branch(name, Some(commit))?,
        }
        undo = Some((full.clone(), old));
    }
    let head = match full {
        Some(full) if orphan => WorktreeHead::Orphan(full),
        Some(full) => WorktreeHead::Branch(full),
        None => WorktreeHead::Detached(commit),
    };
    let mut worktree = NewWorktree::new(path, head);
    worktree.checkout = checkout;
    worktree.relative_paths = relative;
    worktree.force = force;
    worktree.lock = lock.then(|| reason.unwrap_or_default());
    let made = match repo.create_worktree(&worktree) {
        Ok(made) => made,
        Err(e) => {
            // The branch was made for this alone.
            match undo {
                Some((full, None)) => {
                    let _ = repo.refs().delete(&full);
                    let _ = std::fs::remove_file(repo.reflog_path(&full));
                }
                Some((full, Some(old))) => {
                    let _ = reset_branch(&repo, &full, &commit, &old, &old.to_hex());
                }
                None => {}
            }
            return Err(plain(e));
        }
    };
    if let Some((remote, source)) = upstream {
        remote::set_tracking(&repo, branch.as_deref().unwrap(), &remote, &source, quiet)?;
    }
    if !quiet && checkout && !orphan {
        println!("HEAD is now at {}", one_line(&made, &made.head_id()?));
    }
    Ok(())
}

/// `worktree list [-v | --porcelain [-z]]` — the main worktree, then the linked
/// ones, each with what it has checked out.
fn worktree_list(args: &[String]) -> CmdResult {
    const SYN: &str = "list [-v | --porcelain [-z]]";
    let (mut verbose, mut porcelain, mut nul) = (false, false, false);
    for a in args {
        match a.as_str() {
            "-v" | "--verbose" => verbose = true,
            "--porcelain" => porcelain = true,
            "-z" => nul = true,
            s if s.starts_with('-') => return Err(unknown_option("worktree", s, SYN)),
            _ => return Err(usage("worktree", SYN)),
        }
    }
    if verbose && porcelain {
        return Err("options '--verbose' and '--porcelain' cannot be used together".into());
    }
    if nul && !porcelain {
        return Err("the option '-z' requires '--porcelain'".into());
    }
    let repo = open_here()?;
    let list = repo.worktree_list()?;
    let null = ObjectId::zero(repo.algo());
    let mut out = String::new();
    if porcelain {
        let end = if nul { '\0' } else { '\n' };
        for w in &list {
            let mut line = |text: String| {
                out.push_str(&text);
                out.push(end);
            };
            line(format!("worktree {}", worktree_name(w)));
            if w.bare {
                line("bare".into());
            } else {
                line(format!("HEAD {}", w.head.unwrap_or(null)));
                match &w.branch {
                    Some(branch) => line(format!("branch {branch}")),
                    None => line("detached".into()),
                }
            }
            for (what, reason) in [("locked", &w.locked), ("prunable", &w.prunable)] {
                match reason.as_deref() {
                    None => {}
                    Some("") => line(what.into()),
                    Some(reason) if nul => line(format!("{what} {reason}")),
                    Some(reason) => line(format!("{what} {}", quote_path(reason.as_bytes()))),
                }
            }
            line(String::new());
        }
        emit(out.as_bytes());
        return Ok(());
    }

    let paths: Vec<String> = (list.iter())
        .map(|w| quote_path(&path_bytes(&w.path)))
        .collect();
    let width = paths.iter().map(|p| p.chars().count()).max().unwrap_or(0);
    let ids: Vec<String> = (list.iter())
        .map(|w| match &w.head {
            Some(id) => abbrev(&repo, id),
            None => null.to_hex()[..7].to_string(),
        })
        .collect();
    let id_width = ids.iter().map(String::len).max().unwrap_or(0);
    for ((w, path), id) in list.iter().zip(&paths).zip(&ids) {
        out.push_str(&format!("{path:<width$} "));
        out.push_str(&match (&w.branch, w.bare) {
            (_, true) => "(bare)".to_string(),
            (Some(branch), _) => format!("{id:<id_width$} [{}]", shorten_ref(branch)),
            (None, _) => format!("{id:<id_width$} (detached HEAD)"),
        });
        for (what, reason) in [("locked", &w.locked), ("prunable", &w.prunable)] {
            match reason.as_deref() {
                None => {}
                Some(reason) if verbose && !reason.is_empty() => {
                    out.push_str(&format!("\n\t{what}: {reason}"));
                }
                Some(_) => out.push_str(&format!(" {what}")),
            }
        }
        out.push('\n');
    }
    emit(out.as_bytes());
    Ok(())
}

/// `worktree lock [--reason <string>] <worktree>` — protects a linked worktree
/// from being removed or pruned, say while the disk it is on is not there.
fn worktree_lock(args: &[String]) -> CmdResult {
    const SYN: &str = "lock [--reason <string>] <worktree>";
    let mut reason = String::new();
    let mut positional = Vec::new();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--reason" => reason = args.next().ok_or_else(|| usage("worktree", SYN))?.clone(),
            s if s.starts_with("--reason=") => reason = s["--reason=".len()..].to_string(),
            s if s.starts_with('-') => return Err(unknown_option("worktree", s, SYN)),
            s => positional.push(s),
        }
    }
    let [arg] = positional[..] else {
        return Err(usage("worktree", SYN));
    };
    let repo = open_here()?;
    let worktree = the_worktree(&repo, arg)?;
    if worktree.name.is_some()
        && let Some(old) = &worktree.locked
    {
        return Err(match old.as_str() {
            "" => format!("'{arg}' is already locked"),
            _ => format!("'{arg}' is already locked, reason: {old}"),
        }
        .into());
    }
    repo.lock_worktree(&worktree, &reason).map_err(plain)
}

/// `worktree remove [-f] <worktree>` — deletes a linked worktree and its files.
fn worktree_remove(args: &[String]) -> CmdResult {
    const SYN: &str = "remove [-f] <worktree>";
    let mut force = 0u8;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "-f" | "--force" => force = force.saturating_add(1),
            "-ff" => force = 2,
            s if s.starts_with('-') => return Err(unknown_option("worktree", s, SYN)),
            s => positional.push(s),
        }
    }
    let [arg] = positional[..] else {
        return Err(usage("worktree", SYN));
    };
    let repo = open_here()?;
    let mut worktree = the_worktree(&repo, arg)?;
    let result = repo.remove_worktree(&worktree, force);
    result.map_err(|e| match plain(e) {
        // Git names it in its messages as it was given.
        Fail::Fatal(m) => {
            let path = std::mem::take(&mut worktree.path);
            let ours = format!("'{}'", path.display());
            Fail::Fatal(match m.strip_prefix(&ours) {
                Some(rest) => format!("'{arg}'{rest}"),
                None => m,
            })
        }
        other => other,
    })
}

/// `worktree prune [-n] [-v] [--expire <time>]` — cleans up after worktrees whose
/// files were deleted.
fn worktree_prune(args: &[String]) -> CmdResult {
    const SYN: &str = "prune [-n] [-v] [--expire <expire>]";
    let (mut dry_run, mut verbose) = (false, false);
    let mut expire = None;
    let mut args = args.iter();
    while let Some(a) = args.next() {
        let time = match a.as_str() {
            "-n" | "--dry-run" => {
                dry_run = true;
                continue;
            }
            "-v" | "--verbose" => {
                verbose = true;
                continue;
            }
            "--expire" => args.next().ok_or_else(|| usage("worktree", SYN))?.as_str(),
            s if s.starts_with("--expire=") => &s["--expire=".len()..],
            s if s.starts_with('-') => return Err(unknown_option("worktree", s, SYN)),
            _ => return Err(usage("worktree", SYN)),
        };
        expire = Some(match time {
            "now" | "all" => None,
            "never" => return Ok(()),
            // In seconds since 1970; no other form is understood.
            _ => {
                let seconds: u32 = (time.strip_prefix('@').unwrap_or(time).parse())
                    .map_err(|_| format!("malformed expiration date '{time}'"))?;
                let since = std::time::Duration::from_secs(seconds.into());
                Some(std::time::SystemTime::UNIX_EPOCH + since)
            }
        });
    }
    let repo = open_here()?;
    let pruned = repo.prune_worktrees(expire.flatten(), dry_run)?;
    if dry_run || verbose {
        for (name, why) in pruned {
            eprintln!("Removing worktrees/{name}: {why}");
        }
    }
    Ok(())
}
