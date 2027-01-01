use super::*;

/// `ls-files [-s] [-z] [--full-name] [<path>...]` — lists the index entries
/// under the current directory (or those the pathspecs select), named relative to the
/// current directory, or to the work-tree root with `--full-name`.
pub(super) fn cmd_ls_files(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "ls-files [<options>] [<file>...]";
    let mut stage = false;
    let mut resolve = false;
    let mut cached = false;
    let (mut tagged, mut lower, mut unmerged, mut deduplicate) = (false, false, false, false);
    let mut sparse = false;
    let mut nul = false;
    let mut full_name = false;
    let mut only_paths = false;
    let mut paths = Vec::new();
    let expanded = split_flags(args, "stvzuc");
    for a in &expanded {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "-s" | "--stage" => stage = true,
            "-z" => nul = true,
            "-v" => {
                tagged = true;
                lower = true;
            }
            "-t" => tagged = true,
            "-u" | "--unmerged" => {
                stage = true;
                unmerged = true;
            }
            "--sparse" => sparse = true,
            "--deduplicate" => deduplicate = true,
            "-c" | "--cached" => cached = true,
            "--resolve-undo" => resolve = true,
            "--full-name" => full_name = true,
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("ls-files", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    let repo = open_here()?;
    let cwd = Cwd::of(&repo)?;
    let spec = cwd.pathspec(&paths)?.or_beneath(&cwd.prefix);
    let mut index = if sparse {
        repo.sparse_index()?
    } else {
        repo.index()?
    };
    if sparse
        && index
            .entries
            .iter()
            .filter(|e| e.is_sparse_directory())
            .any(|e| {
                spec.included().any(|item| {
                    item.path().starts_with(&e.path) && item.path().len() > e.path.len()
                })
            })
    {
        index = repo.expand_index(index)?;
    }
    index
        .entries
        .sort_by(|a, b| a.path.cmp(&b.path).then(a.stage.cmp(&b.stage)));
    let mut out = Vec::new();
    let mut last = None;
    for e in index
        .entries
        .iter()
        .filter(|e| (!resolve || cached || stage) && spec.matches(&e.path))
    {
        if unmerged && e.stage == 0 || deduplicate && !stage && !tagged && last == Some(&e.path) {
            continue;
        }
        last = Some(&e.path);
        if tagged {
            let tag = if e.stage != 0 {
                b'M'
            } else if e.extended_flags & puregit::index::EXT_SKIP_WORKTREE != 0 {
                b'S'
            } else {
                b'H'
            };
            out.push(if lower && e.assume_valid {
                tag.to_ascii_lowercase()
            } else {
                tag
            });
            out.push(b' ');
        }
        if stage {
            out.extend_from_slice(format!("{:06o} {} {}\t", e.mode, e.id, e.stage).as_bytes());
        }
        let name = if full_name {
            e.path.clone()
        } else {
            cwd.relative(&e.path)
        };
        if nul {
            out.extend_from_slice(&name);
            out.push(0);
        } else {
            out.extend_from_slice(quote_path(&name).as_bytes());
            out.push(b'\n');
        }
    }
    if resolve {
        for (path, slots) in index.resolve_undo()? {
            if !spec.matches(&path) {
                continue;
            }
            let name = if full_name { path } else { cwd.relative(&path) };
            let name = if nul {
                name
            } else {
                quote_path_bytes(&name, true)
            };
            for (i, stage) in slots.into_iter().enumerate() {
                if let Some((mode, id)) = stage {
                    if tagged {
                        out.extend(b"U ");
                    }
                    write!(out, "{mode:06o} {id} {}\t", i + 1)?;
                    out.extend(&name);
                    out.push(if nul { 0 } else { b'\n' });
                }
            }
        }
    }
    emit(&out);
    Ok(())
}
