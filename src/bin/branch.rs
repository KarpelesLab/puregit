use super::*;

pub(super) fn cmd_branch(args: &[String]) -> CmdResult {
    const SYN: &str = "branch [<options>] [-l] [<pattern>...]\n   or: git branch [<options>] <branch-name> [<start-point>]\n   or: git branch [<options>] (-d | -D) <branch-name>...";
    if args.iter().any(|s| {
        s.starts_with("--set-upstream-to") || s == "--unset-upstream" || s.starts_with("-u")
    }) {
        return remote::upstream(args);
    }
    let mut delete: Option<bool> = None; // Some(force)
    let mut force = false;
    let mut list = false;
    let mut show_current = false;
    let mut positional = Vec::new();
    let repo = open_here()?;
    let mut color_setting = None;
    let mut filter = ref_commands::Filter::default();
    let (mut verbose, mut rename, mut remote, mut all) = (0, false, false, false);
    let mut format = None;
    let mut i = 0;
    while i < args.len() {
        if filter.take(&repo, args, &mut i)? {
            list = true;
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--color" => color_setting = Some(true),
            "--no-color" => color_setting = Some(false),
            s if s.starts_with("--color=") => {
                color_setting = Some(color::enabled(&s[8..], color::terminal())?)
            }
            "-m" | "--move" => rename = true,
            "-M" => {
                rename = true;
                force = true;
            }
            "-r" | "--remotes" => {
                remote = true;
                list = true;
            }
            "-a" | "--all" => {
                all = true;
                list = true;
            }
            "-v" | "--verbose" => {
                verbose = 1;
                list = true;
            }
            "-vv" => {
                verbose = 2;
                list = true;
            }
            s if s.starts_with("--format=") => {
                format = Some(&s[9..]);
                list = true;
            }
            "-d" | "--delete" => delete = Some(false),
            "-D" => delete = Some(true),
            "-f" | "--force" => force = true,
            "-l" | "--list" => list = true,
            "--show-current" => show_current = true,
            s if s.starts_with('-') => return Err(unknown_option("branch", s, SYN)),
            s => positional.push(s.to_string()),
        }
        i += 1;
    }
    if show_current {
        if let Some(b) = head_branch(&repo) {
            println!("{}", b.strip_prefix("refs/heads/").unwrap_or(&b));
        }
        return Ok(());
    }
    if let Some(anyway) = delete {
        if all || rename || format.is_some() {
            return Err(usage("branch", SYN));
        }
        if positional.is_empty() {
            return Err("branch name required".into());
        }
        let head = repo.head_id().ok();
        let worktrees = repo.worktree_list()?;
        let mut out = String::new();
        let mut errors = Vec::new();
        for name in &positional {
            let full = if remote {
                format!("refs/remotes/{name}")
            } else {
                format!("refs/heads/{name}")
            };
            if !puregit::refs::is_valid_ref_name(&full) {
                errors.push(format!("error: branch '{name}' not found"));
                continue;
            }
            // What is checked below is what gets deleted, or nothing is.
            let (Ok(seen), Ok(id)) = (repo.refs().lookup(&full), repo.refs().resolve(&full)) else {
                errors.push(format!("error: branch '{name}' not found"));
                continue;
            };
            if let Some(user) = worktrees.iter().find(|w| w.uses(&full)) {
                errors.push(format!(
                    "error: cannot delete branch '{name}' used by worktree at '{}'",
                    worktree_name(user)
                ));
                continue;
            }
            if !(anyway || force || remote)
                && let Some(h) = head
                && !puregit::walk::is_ancestor(repo.history(), &id, &h)?
            {
                errors.push(format!(
                    "error: the branch '{name}' is not fully merged\nhint: If you are sure you want to delete it, run 'git branch -D {name}'"
                ));
                continue;
            }
            repo.refs().delete_if(&full, &Expected::Value(seen))?;
            let _ = std::fs::remove_file(repo.reflog_path(&full));
            let kind = if remote {
                "remote-tracking branch"
            } else {
                "branch"
            };
            out.push_str(&format!(
                "Deleted {kind} {name} (was {}).\n",
                abbrev(&repo, &id)
            ));
        }
        emit(out.as_bytes());
        return match errors.is_empty() {
            true => Ok(()),
            false => Err(Fail::Code(1, errors.join("\n"))),
        };
    }
    if rename {
        return rename_branch(&repo, &positional, force);
    }
    if positional.is_empty() || list {
        let cfg = repo.effective_config()?;
        let colors = color::Palette::new(
            &cfg,
            "branch",
            color_setting.unwrap_or(color::use_color(&cfg, "branch")?),
            &[
                ("current", "green"),
                ("local", "normal"),
                ("remote", "red"),
                ("worktree", "cyan"),
                ("upstream", "blue"),
            ],
        )?;
        let mut out = Vec::new();
        let current = head_branch(&repo);
        if current.is_none()
            && !remote
            && positional.is_empty()
            && let Ok(h) = repo.head_id()
        {
            let label = detached_label(&repo, &h).unwrap_or_else(|| "no branch".into());
            out.extend_from_slice(format!("* ({label})\n").as_bytes());
        }
        let worktrees = repo.worktree_list()?;
        let mut refs = repo
            .refs()
            .list()?
            .into_iter()
            .filter(|(name, _)| {
                (name.starts_with("refs/heads/") && !remote
                    || name.starts_with("refs/remotes/") && (all || remote))
                    && (positional.is_empty()
                        || positional.iter().any(|p| {
                            puregit::ignore::glob_seg(
                                p.as_bytes(),
                                shorten_ref(name).as_bytes(),
                                false,
                            )
                        }))
            })
            .collect::<Vec<_>>();
        filter.apply(&repo, &mut refs)?;
        let display = |name: &str| {
            if all && name.starts_with("refs/remotes/") {
                name[5..].to_string()
            } else {
                shorten_ref(name)
            }
        };
        let width = refs
            .iter()
            .map(|(n, _)| display(n).chars().count())
            .max()
            .unwrap_or_default();
        for (name, id) in refs {
            if let Some(format) = format {
                out.extend(ref_commands::format_ref(&repo, &name, id, format)?);
                out.push(b'\n');
                continue;
            }
            let mark = if current.as_ref() == Some(&name) {
                '*'
            } else if worktrees.iter().any(|w| w.branch.as_ref() == Some(&name)) {
                '+'
            } else {
                ' '
            };
            let mut short = display(&name);
            if verbose > 0 {
                short = format!("{short:width$}");
            }
            if colors.active() {
                let slot = match mark {
                    '*' => "current",
                    '+' => "worktree",
                    _ if name.starts_with("refs/remotes/") => "remote",
                    _ => "local",
                };
                short = format!("{}{short}{}", colors.code(slot), color::RESET);
            }
            let text = if let Reference::Symbolic(target) = repo.refs().lookup(&name)? {
                format!("{short} -> {}", shorten_ref(&target))
            } else if verbose > 0 {
                let upstream = if verbose > 1 {
                    upstream_ref(&repo, &name)
                        .map(|s| format!("[{}] ", colors.paint("upstream", &shorten_ref(&s))))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let commit = read_commit(&repo, &id)?;
                format!(
                    "{short} {} {upstream}{}",
                    abbrev(&repo, &id),
                    subject_of(&commit.message)
                )
            } else {
                short
            };
            out.extend_from_slice(format!("{mark} {text}\n").as_bytes());
        }
        emit(&out);
        return Ok(());
    }
    if positional.len() > 2 {
        return Err(usage("branch", SYN));
    }
    let name = &positional[0];
    if name == "HEAD"
        || !puregit::refs::is_valid_ref_name(&format!("refs/heads/{name}"))
        || name.starts_with('-')
    {
        return Err(format!("'{name}' is not a valid branch name").into());
    }
    let full = format!("refs/heads/{name}");
    let old = repo.refs().resolve(&full).ok();
    if force {
        if let Some(user) = repo.worktree_list()?.iter().find(|w| w.uses(&full)) {
            return Err(format!(
                "cannot force update the branch '{name}' used by worktree at '{}'",
                worktree_name(user)
            )
            .into());
        }
    } else if repo.refs().lookup(&full).is_ok() {
        return Err(format!("a branch named '{name}' already exists").into());
    }
    let start = match positional.get(1) {
        Some(s) => resolve_commit(&repo, s)
            .map_err(|_| Fail::Fatal(format!("not a valid object name: '{s}'")))?,
        None => repo
            .head_id()
            .map_err(|_| Fail::Fatal("not a valid object name: 'HEAD'".into()))?,
    };
    match old {
        Some(old) => {
            let from = positional.get(1).map_or("HEAD", String::as_str);
            reset_branch(&repo, &full, &old, &start, from)
        }
        None => {
            repo.create_branch(name, Some(start))?;
            if let Some(upstream) = positional.get(1)
                && let Some(full) = dwim_ref_name(&repo, upstream)
                && full.starts_with("refs/remotes/")
                && repo
                    .effective_config()?
                    .get_bool("branch", None, "autosetupmerge")
                    != Some(false)
            {
                return remote::upstream(&["-u".into(), upstream.clone(), name.clone()]);
            }
            Ok(())
        }
    }
}

fn rename_branch(repo: &Repository, args: &[String], force: bool) -> CmdResult {
    let current = head_branch(repo);
    let (old, new) = match args {
        [new] => (
            current
                .as_deref()
                .and_then(|s| s.strip_prefix("refs/heads/"))
                .ok_or("cannot rename the current branch while not on any")?,
            new.as_str(),
        ),
        [old, new] => (old.as_str(), new.as_str()),
        _ => return Err(usage("branch", "-m [<old>] <new>")),
    };
    let from = format!("refs/heads/{old}");
    let to = format!("refs/heads/{new}");
    if !puregit::refs::is_valid_ref_name(&to)
        || new.starts_with('-')
        || new == "HEAD"
        || !puregit::refs::is_valid_ref_name(&from)
    {
        return Err(format!("'{new}' is not a valid branch name").into());
    }
    let active = current.as_ref() == Some(&from);
    let value = match repo.refs().lookup(&from) {
        Ok(value) => Some(value),
        Err(puregit::Error::NotFound(_)) if active => None,
        _ => return Err(format!("no branch named '{old}'").into()),
    };
    if from == to {
        return Ok(());
    }
    let prior = match repo.refs().lookup(&to) {
        Ok(value) if force => Some(value),
        Ok(_) => return Err(format!("a branch named '{new}' already exists").into()),
        Err(puregit::Error::NotFound(_)) => None,
        Err(e) => return Err(e.into()),
    };
    if repo.branch_used_elsewhere(&from)?.is_some()
        || repo.worktree_list()?.iter().any(|w| w.uses(&to))
    {
        return Err("branch is in use by another worktree".into());
    }
    let before = repo.config()?;
    let mut cfg = before.clone();
    cfg.rename_subsection("branch", old, Some(new));
    // Keep the original until the new ref, config and HEAD are all in place.
    if let Some(v) = &value {
        repo.refs().update_if(
            &to,
            v,
            &prior.clone().map_or(Expected::Missing, Expected::Value),
        )?;
    } else if prior.is_some() {
        return Err("refusing to overwrite a branch from an unborn HEAD".into());
    }
    let result = (|| -> CmdResult {
        config::save(repo, &before, &cfg)?;
        if active
            && let Err(e) = repo.refs().update_if(
                "HEAD",
                &Reference::Symbolic(to.clone()),
                &Expected::Value(Reference::Symbolic(from.clone())),
            )
        {
            config::save(repo, &cfg, &before)?;
            return Err(e.into());
        }
        Ok(())
    })();
    if let Err(error) = result {
        if let Some(value) = value {
            let expected = Expected::Value(value);
            if let Some(prior) = prior {
                repo.refs().update_if(&to, &prior, &expected)?;
            } else {
                repo.refs().delete_if(&to, &expected)?;
            }
        }
        return Err(error);
    }
    if let Some(value) = value {
        repo.refs().delete_if(&from, &Expected::Value(value))?;
        let dir = WorkDir::open(repo.common_dir())?;
        let src = format!("logs/{from}");
        let dst = format!("logs/{to}");
        if dir.kind(src.as_bytes())? == Some(FileType::File) && dir.kind(dst.as_bytes())?.is_none()
        {
            dir.rename(src.as_bytes(), dst.as_bytes())?;
        }
        let id = repo.refs().resolve(&to)?;
        repo.write_reflog(&to, &id, &id, &format!("Branch: renamed {from} to {to}"));
    }
    Ok(())
}
