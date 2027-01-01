//! Resolve ordinary file conflicts with a configured merge tool. Hand the
//! program private versions and publish only a confirmed resolution.
use super::*;
use external::Scratch;
use std::ffi::OsString;

pub(super) fn run(args: &[String]) -> CmdResult {
    const SYN: &str = "[-y] [-t <tool>] [--] [<path>...]";
    let repo = open_here()?;
    let cfg = repo.effective_config()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let wd = WorkDir::open(&cwd.root)?;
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
        .or_else(|| cfg.get("merge", None, "tool"))
        .ok_or("no merge tool configured")?;
    let command = cfg
        .get("mergetool", Some(tool), "cmd")
        .ok_or_else(|| format!("configure mergetool.{tool}.cmd to run this tool"))?;
    let words = editor::words(command)?;
    let (program, args) = words.split_first().ok_or("empty merge tool command")?;
    let backup = cfg
        .get_bool("mergetool", None, "keepBackup")
        .unwrap_or(true);
    let trust = cfg
        .get_bool("mergetool", Some(tool), "trustExitCode")
        .unwrap_or(false);
    let mut before = apply::Images::new();
    let mut after = apply::Images::new();
    let mut undo = index.resolve_undo()?;
    let mut resolved = BTreeMap::new();
    for (path, stages) in conflicts {
        let name = lossy(&path);
        if stages[1].is_none()
            || stages[2].is_none()
            || stages
                .iter()
                .flatten()
                .any(|(mode, _)| mode & 0o170000 != 0o100000)
        {
            return Err(format!("'{name}' is not a regular file content conflict").into());
        }
        let file = wd
            .read(&path)?
            .filter(|e| e.mode != FileMode::Symlink)
            .ok_or_else(|| format!("missing worktree file '{name}'"))?;
        if prompt {
            eprint!("Launch '{tool}' for '{name}' [Y/n]? ");
            std::io::stderr().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if answer.trim().starts_with(['n', 'N']) {
                continue;
            }
        }
        let mut files = Vec::new();
        let mut vars: Vec<(&str, OsString)> = Vec::new();
        for (label, stage) in ["BASE", "LOCAL", "REMOTE"].into_iter().zip(stages) {
            let bytes = if let Some((_, id)) = stage {
                let raw = repo.history().read_typed(&id, ObjectType::Blob)?;
                repo.convert_to_work_tree(&path, raw)?
            } else {
                Vec::new()
            };
            let temp = Scratch::new(&repo, &bytes)?;
            vars.push((label, temp.path.clone().into()));
            files.push(temp);
        }
        let merged = Scratch::new(&repo, &file.content)?;
        vars.push(("MERGED", merged.path.clone().into()));
        let args = external::expand_args(args, &vars);
        let (status, out) = external::run_env(&repo, program, &args, &[], false, &vars)?;
        emit(&out);
        if status != 0 {
            return Err(Fail::Code(1, format!("merge of {name} failed")));
        }
        let result = merged.read()?;
        if !trust && result == file.content {
            eprint!("'{name}' seems unchanged. Was the merge successful [y/N]? ");
            std::io::stderr().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if !answer.trim().starts_with(['y', 'Y']) {
                return Err(Fail::Code(1, format!("merge of {name} failed")));
            }
        }
        let blob = repo.convert_to_repository(&path, &result, true)?;
        let id = repo.write_object(ObjectType::Blob, &blob)?;
        let mode = file.mode;
        if backup {
            let orig = [path.as_slice(), b".orig"].concat();
            if wd.kind(&orig)?.is_some() || index.get(&orig).is_some() || after.contains_key(&orig)
            {
                return Err(format!("refusing to overwrite '{}'", lossy(&orig)).into());
            }
            before.insert(orig.clone(), None);
            after.insert(
                orig,
                Some(apply::Image {
                    mode,
                    data: file.content.clone(),
                }),
            );
        }
        undo.insert(path.clone(), stages);
        before.insert(
            path.clone(),
            Some(apply::Image {
                mode,
                data: file.content,
            }),
        );
        after.insert(path.clone(), Some(apply::Image { mode, data: result }));
        let entry = puregit::checkout::fresh_entry(&path, mode, id);
        resolved.insert(path, entry);
    }
    if after.is_empty() {
        return Ok(());
    }
    index.entries.retain(|e| !resolved.contains_key(&e.path));
    index.entries.extend(resolved.into_values());
    index
        .entries
        .sort_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
    index.set_resolve_undo(&undo)?;
    lock.prepare(&index)?;
    apply::publish(Some(&wd), &before, &after, Some(lock))
}
