//! Save and restore working changes using Git's stash commit layout.
use super::*;
use puregit::checkout::StashOptions;

const SYN: &str =
    "[push [-q] [-k] [-u | -p] [-m <message>] | list | show | apply | pop | drop | clear]";

pub(super) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let (cmd, args) = match args.split_first() {
        Some((s, rest)) if !s.starts_with('-') => (s.as_str(), rest),
        _ => ("push", args),
    };
    match cmd {
        "push" | "save" | "create" => save(&repo, cmd, args),
        "store" => store(&repo, args),
        "clear" if args.is_empty() => Ok(repo.drop_stash(None)?),
        "list" => list(&repo, args),
        "pop" | "apply" | "show" | "drop" => use_entry(&repo, cmd, args),
        _ => Err(usage("stash", SYN)),
    }
}

fn save(repo: &Repository, cmd: &str, args: &[String]) -> CmdResult {
    work_tree(repo, "stash")?;
    let head = repo
        .head_id()
        .map_err(|_| "You do not have the initial commit yet")?;
    let (mut quiet, mut keep_index, mut include_untracked) = (false, None, false);
    let mut patch = false;
    let mut paths = Vec::new();
    let mut message = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "-q" | "--quiet" => quiet = true,
            "-u" | "--include-untracked" => include_untracked = true,
            "--no-include-untracked" => include_untracked = false,
            "-k" | "--keep-index" => keep_index = Some(true),
            "--no-keep-index" => keep_index = Some(false),
            "-p" | "--patch" if cmd != "create" => patch = true,
            "-m" | "--message" => {
                message = Some(args.next().ok_or_else(|| usage("stash", SYN))?.to_owned())
            }
            s if s.starts_with("--message=") => message = Some(s[10..].to_owned()),
            s if s.starts_with("-m") => message = Some(s[2..].to_owned()),
            "--" if args.len() == 0 || patch => {
                paths.extend(args);
                break;
            }
            _ if patch && !arg.starts_with('-') && cmd == "push" => paths.push(arg),
            first if cmd != "push" => {
                message = Some(
                    std::iter::once(first)
                        .chain(args)
                        .collect::<Vec<_>>()
                        .join(" "),
                );
                break;
            }
            _ => return Err(usage("stash", SYN)),
        }
    }
    let branch = head_branch(repo).unwrap_or_else(|| "(no branch)".into());
    let name = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
    let description = format!("{name}: {}", one_line(repo, &head));
    let text = match message.filter(|m| !m.is_empty()) {
        None => format!("WIP on {description}"),
        Some(message) => format!("On {name}: {message}"),
    };
    let options = StashOptions {
        description: &description,
        message: &text,
        include_untracked,
        keep_index: keep_index.unwrap_or(patch),
        create_only: cmd == "create",
    };
    let id = if patch {
        if include_untracked {
            return Err(Fail::Code(
                1,
                "Can't use --patch and --include-untracked or --all at the same time".into(),
            ));
        }
        let spec = Cwd::in_work_tree(repo)?.pathspec(&paths)?;
        interactive::stash(repo, head, &options, &spec)?
    } else {
        repo.save_stash(&head, &ident(repo, "COMMITTER")?, &options)?
    };
    if !quiet {
        match (id, cmd) {
            (Some(id), "create") => println!("{id}"),
            (None, "create") => {}
            (Some(_), _) => println!("Saved working directory and index state {text}"),
            (None, _) => println!("No local changes to save"),
        }
    }
    Ok(())
}

fn store(repo: &Repository, args: &[String]) -> CmdResult {
    let mut message = "Created via \"git stash store\"";
    let mut name = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "-m" | "--message" => message = args.next().ok_or_else(|| usage("stash", SYN))?,
            "-q" | "--quiet" => {}
            _ if name.is_none() => name = Some(arg),
            _ => return Err(usage("stash", SYN)),
        }
    }
    let id = resolve_commit(repo, name.ok_or_else(|| usage("stash", SYN))?)?;
    Ok(repo.store_stash(&id, message)?)
}

fn list(repo: &Repository, args: &[String]) -> CmdResult {
    let mut limit = usize::MAX;
    let mut short = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--oneline" => short = true,
            "-n" => {
                limit = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| usage("stash", SYN))?
            }
            _ => {
                limit = arg
                    .strip_prefix("--max-count=")
                    .or_else(|| arg.strip_prefix('-'))
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| usage("stash", SYN))?
            }
        }
    }
    for (n, entry) in repo.stashes()?.iter().take(limit).enumerate() {
        if short {
            print!("{} ", abbrev(repo, &entry.id));
        }
        println!("stash@{{{n}}}: {}", lossy(&entry.message));
    }
    Ok(())
}

fn use_entry(repo: &Repository, cmd: &str, args: &[String]) -> CmdResult {
    let (mut index, mut quiet, mut extra, mut only) = (false, false, false, false);
    let mut name = None;
    let mut opts = DiffOpts::porcelain(repo)?;
    for arg in args {
        match arg.as_str() {
            "--index" if matches!(cmd, "pop" | "apply") => index = true,
            "--quiet" | "-q" => quiet = true,
            "-u" | "--include-untracked" if cmd == "show" => extra = true,
            "--only-untracked" if cmd == "show" => {
                only = true;
                extra = true;
            }
            s if s.starts_with('-') && cmd == "show" && opts.take(s)? => {}
            s if !s.starts_with('-') && name.is_none() => name = Some(s),
            _ => return Err(usage("stash", SYN)),
        }
    }
    let entries = repo.stashes()?;
    let n = match name {
        None | Some("stash" | "refs/stash") => Some(0),
        Some(name) => name
            .strip_prefix("stash@{")
            .or_else(|| name.strip_prefix("refs/stash@{"))
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or(name)
            .parse::<usize>()
            .ok(),
    };
    let id = if let Some(n) = n {
        entries
            .get(n)
            .ok_or_else(|| {
                Fail::Code(
                    // Git 2.56 reserves status 1 for application conflicts.
                    128,
                    if entries.is_empty() && name.is_none() {
                        "No stash entries found.".into()
                    } else {
                        format!("error: refs/stash@{{{n}}} is not a valid reference")
                    },
                )
            })?
            .id
    } else {
        if matches!(cmd, "drop" | "pop") {
            return Err("not a stash reference".into());
        }
        resolve_commit(repo, name.unwrap())?
    };
    if cmd == "show" {
        let c = read_commit(repo, &id)?;
        if !(2..=3).contains(&c.parents.len()) {
            return Err("not a stash-like commit".into());
        }
        let default = Formats {
            stat: true,
            ..Formats::NONE
        };
        let formats = opts.formats(default)?;
        let differ = Differ::new(repo, opts);
        let mut changes = if only {
            Vec::new()
        } else {
            differ.trees(
                Some(read_commit(repo, &c.parents[0])?.tree),
                Some(c.tree),
                &Pathspec::default(),
            )?
        };
        if extra && let Some(untracked) = c.parents.get(2) {
            changes.extend(differ.trees(
                None,
                Some(read_commit(repo, untracked)?.tree),
                &Pathspec::default(),
            )?);
            changes.sort_by(|a, b| a.path.cmp(&b.path));
        }
        let mut out = Vec::new();
        differ.print(&changes, formats, &mut out)?;
        emit(&out);
        return Ok(());
    }
    if cmd != "drop" {
        work_tree(repo, "stash")?;
        let result = match repo.apply_stash(&id, index) {
            Ok(merged) => {
                if !merged.conflicts.is_empty() {
                    rerere::record(repo, None)?;
                }
                if !quiet {
                    for message in &merged.messages {
                        emit(message);
                        emit(b"\n");
                    }
                    cmd_status(&[])?;
                }
                if merged.conflicts.is_empty() {
                    Ok(())
                } else {
                    Err(Fail::Code(1, String::new()))
                }
            }
            Err(puregit::Error::WouldOverwrite(o)) => {
                emit_err(&overwrite_report(repo, &o, "merge", "merge"));
                Err(Fail::Code(1, String::new()))
            }
            Err(e) => Err(e.into()),
        };
        if result.is_err() && cmd == "pop" {
            println!("The stash entry is kept in case you need it again.");
        }
        result?;
    }
    if matches!(cmd, "pop" | "drop") {
        let n = n.unwrap();
        repo.drop_stash(Some((n, id)))?;
        if !quiet {
            println!("Dropped refs/stash@{{{n}}} ({id})");
        }
    }
    Ok(())
}

pub(super) fn begin_auto(
    repo: &Repository,
    head: ObjectId,
    rebase: bool,
) -> Result<Option<ObjectId>, Fail> {
    let branch = head_branch(repo).unwrap_or_else(|| "(no branch)".into());
    let name = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
    let description = format!("{name}: {}", one_line(repo, &head));
    Ok(repo.save_autostash(
        &head,
        &repo.reflog_identity()?,
        &description,
        &format!("On {name}: autostash"),
        rebase,
    )?)
}

/// Keep the operation's recovery id until the changes have either been
/// applied successfully or recorded on the stash stack.
pub(super) fn finish_auto(repo: &Repository, apply: bool, rebase: bool) -> CmdResult {
    let dir = WorkDir::open(repo.git_dir())?;
    let file: &[u8] = if rebase {
        b"rebase-merge/autostash"
    } else {
        b"MERGE_AUTOSTASH"
    };
    let Some(data) = dir.read_file(file)? else {
        return Ok(());
    };
    let id = ObjectId::from_hex(repo.algo(), lossy(&data).trim())?;
    let result = apply.then(|| repo.apply_stash(&id, false));
    if matches!(&result, Some(Ok(m)) if m.conflicts.is_empty()) {
        eprintln!("Applied autostash.");
    } else {
        repo.store_stash(&id, "autostash")?;
        if let Some(Err(e)) = result {
            eprintln!("error: could not apply autostash: {e}\nYour changes are safe in the stash.");
        } else if apply {
            eprintln!(
                r#"Your local changes are stashed, however applying them
resulted in conflicts.  You can either resolve the conflicts
and then discard the stash with "git stash drop", or, if you
do not want to resolve them now, run "git reset --hard" and
apply the local changes later by running "git stash pop"."#
            );
        } else {
            eprintln!(
                r#"Autostash exists; creating a new stash entry.
Your changes are safe in the stash.
You can run "git stash pop" or "git stash drop" at any time."#
            );
        }
    }
    dir.remove_file(file)?;
    Ok(())
}
