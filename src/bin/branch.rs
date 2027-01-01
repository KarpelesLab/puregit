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
    for a in args {
        match a.as_str() {
            "-d" | "--delete" => delete = Some(false),
            "-D" => delete = Some(true),
            "-f" | "--force" => force = true,
            "-l" | "--list" => list = true,
            "--show-current" => show_current = true,
            s if s.starts_with('-') => return Err(unknown_option("branch", s, SYN)),
            s => positional.push(s.to_string()),
        }
    }
    let repo = open_here()?;
    if show_current {
        if let Some(b) = head_branch(&repo) {
            println!("{}", b.strip_prefix("refs/heads/").unwrap_or(&b));
        }
        return Ok(());
    }
    if let Some(anyway) = delete {
        if positional.is_empty() {
            return Err("branch name required".into());
        }
        let head = repo.head_id().ok();
        let worktrees = repo.worktree_list()?;
        let mut out = String::new();
        let mut errors = Vec::new();
        for name in &positional {
            let full = format!("refs/heads/{name}");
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
            if !(anyway || force)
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
            out.push_str(&format!(
                "Deleted branch {name} (was {}).\n",
                abbrev(&repo, &id)
            ));
        }
        emit(out.as_bytes());
        return match errors.is_empty() {
            true => Ok(()),
            false => Err(Fail::Code(1, errors.join("\n"))),
        };
    }
    if positional.is_empty() || list {
        let mut out = String::new();
        let current = head_branch(&repo);
        if current.is_none()
            && let Ok(h) = repo.head_id()
        {
            let label = detached_label(&repo, &h).unwrap_or_else(|| "no branch".into());
            out.push_str(&format!("* ({label})\n"));
        }
        let worktrees = repo.worktree_list()?;
        for (name, _) in repo.refs().list()? {
            if let Some(short) = name.strip_prefix("refs/heads/") {
                let is_this = |branch: &Option<String>| branch.as_ref() == Some(&name);
                let mark = if is_this(&current) {
                    '*'
                } else if worktrees.iter().any(|w| is_this(&w.branch)) {
                    '+'
                } else {
                    ' '
                };
                out.push_str(&format!("{mark} {short}\n"));
            }
        }
        emit(out.as_bytes());
        return Ok(());
    }
    if positional.len() > 2 {
        return Err(usage("branch", SYN));
    }
    let name = &positional[0];
    if !puregit::refs::is_valid_ref_name(&format!("refs/heads/{name}")) || name.starts_with('-') {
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
        None => Ok(repo.create_branch(name, Some(start))?),
    }
}
