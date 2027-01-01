//! Resolve side choices interactively and ordinary file conflicts with a tool. Hand the
//! program private versions and publish only a confirmed resolution.
use super::*;
use external::Scratch;
use std::ffi::OsString;

pub(super) fn run(args: &[String]) -> CmdResult {
    const SYN: &str = "[-y] [-t <tool>] [--] [<path>...]";
    let repo = open_here()?;
    let cfg = repo.effective_config()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let symlinks = cfg.get_bool("core", None, "symlinks").unwrap_or(cfg!(unix));
    let wd = WorkDir::open(&cwd.root)?.with_symlinks(symlinks);
    let mut prompt = cfg.get_bool("mergetool", None, "prompt").unwrap_or(true);
    let mut gui = false;
    let mut tool = None;
    let mut paths = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => {
                paths.extend(iter.map(String::as_bytes));
                break;
            }
            "-y" | "--no-prompt" => prompt = false,
            "--prompt" => prompt = true,
            "-g" | "--gui" => gui = true,
            "--no-gui" => gui = false,
            "-t" | "--tool" => {
                tool = Some(iter.next().ok_or_else(|| usage("mergetool", SYN))?.as_str())
            }
            s if s.starts_with("--tool=") => tool = Some(&s[7..]),
            s if s.starts_with('-') => return Err(unknown_option("mergetool", s, SYN)),
            _ => paths.push(arg.as_bytes()),
        }
    }
    let spec = cwd.pathspec(&paths)?;
    let mut lock = repo.lock_index()?;
    let mut index = repo.index()?;
    let conflicts = index.conflict_stages(|p| spec.matches(p));
    if conflicts.is_empty() {
        if paths.is_empty() {
            println!("No files need merging");
            return Ok(());
        }
        return Err(Fail::Code(1, "No files need merging".into()));
    }
    let tool = tool
        .or_else(|| {
            if gui {
                cfg.get("merge", None, "guitool")
            } else {
                None
            }
        })
        .or_else(|| cfg.get("merge", None, "tool"));
    let backup = cfg
        .get_bool("mergetool", None, "keepBackup")
        .unwrap_or(true);
    let mut before = apply::Images::new();
    let mut after = apply::Images::new();
    let mut undo = index.resolve_undo()?;
    let mut resolved = BTreeMap::new();
    let mut directories = Vec::new();
    for (path, stages) in conflicts {
        let name = lossy(&path);
        let gitlink = stages[1..].iter().flatten().any(|s| s.0 == 0o160000);
        let directory = wd.kind(&path)? == Some(FileType::Directory);
        let file = if directory && gitlink {
            None
        } else {
            apply::read(&wd, &path)?
        };
        let choice = choose(&repo, &path, stages, gitlink)?;
        let (entry, image) = match choice {
            Choice::Side(Some((mode, id))) => {
                let mode = FileMode::from_mode_bits(mode)?;
                let entry = puregit::checkout::fresh_entry(&path, mode, id);
                if mode == FileMode::Gitlink {
                    if file.is_some() {
                        return Err(format!("refusing to replace '{name}' with a submodule").into());
                    }
                    if !directory {
                        directories.push(path.clone());
                    }
                    undo.insert(path.clone(), stages);
                    resolved.insert(path, Some(entry));
                    continue;
                }
                if directory {
                    return Err(
                        format!("refusing to overwrite submodule directory '{name}'").into(),
                    );
                }
                let raw = repo.history().read_typed(&id, ObjectType::Blob)?;
                let data = if mode == FileMode::Symlink {
                    raw
                } else {
                    repo.convert_to_work_tree(&path, raw)?
                };
                (Some(entry), Some(apply::Image { mode, data }))
            }
            Choice::Side(None) => (None, None),
            Choice::WorkTree | Choice::Content => {
                let current = file
                    .as_ref()
                    .ok_or_else(|| format!("missing worktree file '{name}'"))?;
                let mut result = current.clone();
                if matches!(choice, Choice::Content) {
                    if current.mode == FileMode::Symlink {
                        return Err(format!("unexpected symbolic link '{name}'").into());
                    }
                    let tool = tool.ok_or("no merge tool configured")?;
                    if prompt {
                        eprint!("Launch '{tool}' for '{name}' [Y/n]? ");
                        std::io::stderr().flush()?;
                        let mut answer = String::new();
                        std::io::stdin().read_line(&mut answer)?;
                        if answer.trim().starts_with(['n', 'N']) {
                            continue;
                        }
                    }
                    let command = cfg.get("mergetool", Some(tool), "cmd").ok_or_else(|| {
                        format!("configure mergetool.{tool}.cmd to run this tool")
                    })?;
                    let trust = cfg
                        .get_bool("mergetool", Some(tool), "trustExitCode")
                        .unwrap_or(false);
                    result.data = content(&repo, &path, stages, current, command, trust)?;
                }
                let mode = if !symlinks && stages[1].or(stages[2]).is_some_and(|s| s.0 == 0o120000)
                {
                    FileMode::Symlink
                } else {
                    result.mode
                };
                let blob = if mode == FileMode::Symlink {
                    result.data.clone()
                } else {
                    repo.convert_to_repository(&path, &result.data, true)?
                };
                let id = repo.write_object(ObjectType::Blob, &blob)?;
                (
                    Some(puregit::checkout::fresh_entry(&path, mode, id)),
                    Some(result),
                )
            }
        };
        if let Some(current) = &file
            && backup
            && image.is_some()
            && current.mode != FileMode::Symlink
        {
            let orig = [path.as_slice(), b".orig"].concat();
            if wd.kind(&orig)?.is_some()
                || index.entries.iter().any(|e| e.path == orig)
                || after.contains_key(&orig)
            {
                return Err(format!("refusing to overwrite '{}'", lossy(&orig)).into());
            }
            before.insert(orig.clone(), None);
            after.insert(orig, Some(current.clone()));
        }
        undo.insert(path.clone(), stages);
        if file.is_some() || image.is_some() {
            before.insert(path.clone(), file);
            after.insert(path.clone(), image);
        }
        resolved.insert(path, entry);
    }
    if resolved.is_empty() {
        return Ok(());
    }
    index.entries.retain(|e| !resolved.contains_key(&e.path));
    index.entries.extend(resolved.into_values().flatten());
    index
        .entries
        .sort_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
    index.set_resolve_undo(&undo)?;
    lock.prepare(&index)?;
    // A gitlink records a commit in the superproject. Leave any nested
    // checkout and its local changes alone, even when resolving to deletion.
    for path in directories {
        wd.create_dir_all(&path)?;
    }
    apply::publish(Some(&wd), &before, &after, Some(lock))
}

enum Choice {
    Content,
    WorkTree,
    Side(Option<Side>),
}

fn choose(
    repo: &Repository,
    path: &[u8],
    stages: [Option<Side>; 3],
    gitlink: bool,
) -> Result<Choice, Fail> {
    let [base, local, remote] = stages;
    let deleted = !gitlink && (local.is_none() || remote.is_none());
    let kind = if gitlink {
        "Submodule"
    } else if deleted {
        "Deleted"
    } else if [local, remote].iter().flatten().any(|s| s.0 == 0o120000) {
        "Symbolic link"
    } else {
        return Ok(Choice::Content);
    };
    println!("{kind} merge conflict for '{}':", lossy(path));
    for (label, side) in [("local", local), ("remote", remote)] {
        print!("  {{{label}}}: ");
        match side {
            None => println!("deleted"),
            Some((0o160000, id)) => println!("submodule commit {id}"),
            Some((0o120000, id)) => println!(
                "a symbolic link -> '{}'",
                lossy(&repo.history().read_typed(&id, ObjectType::Blob)?)
            ),
            Some(_) if base.is_some() => println!("modified file"),
            Some(_) => println!("created file"),
        }
    }
    loop {
        print!(
            "{}",
            if !deleted {
                "Use (l)ocal or (r)emote, or (a)bort? "
            } else if base.is_some() {
                "Use (m)odified or (d)eleted file, or (a)bort? "
            } else {
                "Use (c)reated or (d)eleted file, or (a)bort? "
            }
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        let n = std::io::stdin().read_line(&mut answer)?;
        match answer.trim().to_ascii_lowercase().as_bytes().first() {
            Some(b'm' | b'c') if deleted => return Ok(Choice::WorkTree),
            Some(b'd') if deleted => return Ok(Choice::Side(None)),
            Some(b'l') if !deleted => return Ok(Choice::Side(local)),
            Some(b'r') if !deleted => return Ok(Choice::Side(remote)),
            Some(b'a') => break,
            _ if n == 0 => break,
            _ => (),
        }
    }
    Err(Fail::Code(1, format!("merge of {} failed", lossy(path))))
}

fn content(
    repo: &Repository,
    path: &[u8],
    stages: [Option<Side>; 3],
    file: &apply::Image,
    command: &str,
    trust: bool,
) -> Result<Vec<u8>, Fail> {
    let name = lossy(path);
    let words = editor::words(command)?;
    let (program, args) = words.split_first().ok_or("empty merge tool command")?;
    let mut files = Vec::new();
    let mut vars: Vec<(&str, OsString)> = Vec::new();
    for (label, stage) in ["BASE", "LOCAL", "REMOTE"].into_iter().zip(stages) {
        let bytes = if let Some((0o100644 | 0o100755, id)) = stage {
            let raw = repo.history().read_typed(&id, ObjectType::Blob)?;
            repo.convert_to_work_tree(path, raw)?
        } else {
            Vec::new()
        };
        let temp = Scratch::new(repo, &bytes)?;
        vars.push((label, temp.path.clone().into()));
        files.push(temp);
    }
    let merged = Scratch::new(repo, &file.data)?;
    vars.push(("MERGED", merged.path.clone().into()));
    let args = external::expand_args(args, &vars);
    let (status, out) = external::run_env(repo, program, &args, &[], false, &vars)?;
    emit(&out);
    if status != 0 {
        return Err(Fail::Code(1, format!("merge of {name} failed")));
    }
    let result = merged.read()?;
    if !trust && result == file.data {
        eprint!("'{name}' seems unchanged. Was the merge successful [y/N]? ");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !answer.trim().starts_with(['y', 'Y']) {
            return Err(Fail::Code(1, format!("merge of {name} failed")));
        }
    }
    Ok(result)
}
