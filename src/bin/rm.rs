use super::*;

/// `rm [--cached] [-r] <file>...` — removes files from the index and (without
/// `--cached`) the work tree. Pathspecs are relative to the current directory; the
/// `rm '<path>'` lines name them from the work-tree root, as git prints them.
/// Nothing is removed if that would lose changes, unless forced with `-f`.
pub(super) fn cmd_rm(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "rm [<options>] [--] <file>...";
    let mut cached = false;
    let mut quiet = false;
    let mut recursive = false;
    let mut force = false;
    let mut only_paths = false;
    let mut paths = Vec::new();
    for a in args {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "--cached" => cached = true,
            "-q" | "--quiet" => quiet = true,
            "-r" => recursive = true,
            "-f" | "--force" => force = true,
            "-rf" | "-fr" => (recursive, force) = (true, true),
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("rm", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    if paths.is_empty() {
        return Err(usage("rm", SYN));
    }
    let mut repo = open_here()?;
    // The files are only compared, and then gone.
    print_notices(&mut repo, false);
    let cwd = Cwd::in_work_tree(&repo)?;
    let spec = cwd.pathspec(&paths)?.or_beneath(&cwd.prefix);
    let mut index = repo.index()?;
    for item in spec.included() {
        let arg = String::from_utf8_lossy(item.original());
        match index
            .entries
            .iter()
            .filter_map(|e| item.matches(&e.path))
            .max()
        {
            None => return Err(format!("pathspec '{arg}' did not match any files").into()),
            // Naming a directory takes `-r`; matching files in one does not.
            Some(MatchKind::Beneath) if !recursive => {
                return Err(format!("not removing '{arg}' recursively without -r").into());
            }
            Some(_) => {}
        }
    }
    if spec.included().next().is_none() && !recursive {
        return Err("not removing '.' recursively without -r".into());
    }
    // A set, since a conflicted path has several index entries.
    let paths = index.entries.iter().map(|e| &e.path);
    let doomed: BTreeSet<Vec<u8>> = paths.filter(|p| spec.matches(p)).cloned().collect();
    if !force {
        refuse_lossy_rm(&repo, &index, &doomed, cached)?;
    }
    index.entries.retain(|e| !doomed.contains(&e.path));
    repo.write_index(&index)?;
    let mut out = Vec::new();
    if !quiet {
        for p in &doomed {
            out.extend_from_slice(b"rm '");
            out.extend_from_slice(p);
            out.extend_from_slice(b"'\n");
        }
    }
    // Delete the work-tree files (best effort, as before: the index is
    // already written), pruning directories left empty, but never the current
    // directory. Through the race-free `WorkDir`, a path behind a symlinked
    // directory is simply not there — the file the link leads to is never
    // deleted.
    if !cached && let Ok(wd) = open_work_dir(&cwd.root) {
        for p in &doomed {
            let _ = wd.remove_file(p);
            wd.remove_empty_parents_except(p, &cwd.prefix);
        }
    }
    emit(&out);
    Ok(())
}

/// Fails (exit 1, listing the files) if `rm` of `doomed` would lose content
/// that exists nowhere else, by the rules of git-rm(1): the file, the index and
/// `HEAD` must agree, or with `--cached`, which keeps the file, the index must
/// agree with one of the other two. Missing files and conflicted paths are free
/// to go.
fn refuse_lossy_rm(
    repo: &Repository,
    index: &puregit::index::Index,
    doomed: &BTreeSet<Vec<u8>>,
    cached: bool,
) -> CmdResult {
    let head = match repo.head_id() {
        Ok(h) => puregit::walk::flatten_tree(repo.history(), &read_commit(repo, &h)?.tree)?,
        Err(_) => BTreeMap::new(),
    };
    let edited = repo.work_tree_changes(|p| doomed.contains(p))?;
    let (mut lost, mut staged, mut local) = (Vec::new(), Vec::new(), Vec::new());
    for e in &index.entries {
        if e.stage != 0 || !doomed.contains(&e.path) || matches!(edited.get(&e.path), Some(None)) {
            continue;
        }
        let in_head = head.get(&e.path).copied().map(side_of) == Some((e.mode, e.id));
        match (!in_head, edited.contains_key(&e.path)) {
            (true, true) => lost.push(&e.path),
            (true, false) if !cached => staged.push(&e.path),
            (false, true) if !cached => local.push(&e.path),
            _ => {}
        }
    }
    let mut msg = String::new();
    for (paths, what, hint) in [
        (
            lost,
            "staged content different from both the\nfile and the HEAD",
            "use -f to force removal",
        ),
        (
            staged,
            "changes staged in the index",
            "use --cached to keep the file, or -f to force removal",
        ),
        (
            local,
            "local modifications",
            "use --cached to keep the file, or -f to force removal",
        ),
    ] {
        if paths.is_empty() {
            continue;
        }
        let subject = if paths.len() == 1 {
            "file has"
        } else {
            "files have"
        };
        msg.push_str(&format!("error: the following {subject} {what}:\n"));
        for p in paths {
            msg.push_str(&format!("    {}\n", String::from_utf8_lossy(p)));
        }
        msg.push_str(&format!("({hint})\n"));
    }
    if msg.is_empty() {
        return Ok(());
    }
    Err(Fail::Code(1, msg.trim_end().to_string()))
}
