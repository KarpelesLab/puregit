use super::*;

/// `diff [<options>] [<commit>...] [--] [<path>...]`:
///
/// - no commit: the work tree against the index (conflicted paths as a
///   combined diff against both sides);
/// - one commit: the work tree against it, whether or not changes are staged;
/// - `--cached [<commit>]`: the index against it (default `HEAD`);
/// - two commits: the second against the first;
/// - more: the first as a merge of the others (a combined diff).
///
/// Paths are relative to the current directory and limit the output, which
/// always covers the whole tree otherwise and names files from its root.
pub(super) fn cmd_diff(args: &[String]) -> CmdResult {
    run("diff", args)
}

pub(super) fn run(command: &str, args: &[String]) -> CmdResult {
    let plumbing = !matches!(command, "diff" | "difftool");
    let mut quiet = false;
    let mut exit_code = false;
    let mut cached = false;
    let mut before = Vec::new();
    let repo = open_here()?;
    let mut opts = if plumbing {
        DiffOpts::plumbing(&repo)?
    } else {
        DiffOpts::porcelain(&repo)?
    };
    opts.textconv = !plumbing;
    opts.external = !plumbing;
    let tool_args;
    let args = if command == "difftool" {
        let (tool, rest) = difftool::Tool::parse(&repo.effective_config()?, args)?;
        opts.tool = Some(tool);
        tool_args = rest;
        &tool_args[..]
    } else {
        args
    };
    let mut merges = MergeDiff::Dense;
    let dashes = args.iter().position(|a| a == "--");
    for a in &args[..dashes.unwrap_or(args.len())] {
        match a.as_str() {
            "--quiet" => quiet = true,
            "--exit-code" => exit_code = true,
            "--cached" | "--staged" => cached = true,
            "--cc" => merges = MergeDiff::Dense,
            "-c" => merges = MergeDiff::Full,
            s if !s.starts_with('-') => before.push(s.to_string()),
            s => {
                if !opts.take(s)? {
                    return Err(Fail::Usage(format!("error: invalid option: {s}")));
                }
            }
        }
    }
    let formats = opts.formats(if plumbing {
        Formats::RAW
    } else {
        Formats::PATCH
    })?;
    let exit_code = exit_code || quiet;
    if quiet {
        // Nobody will see what is renamed.
        opts.renames = false;
    }
    let cwd = Cwd::of(&repo)?;
    let (revs, spec) =
        split_revs_and_paths(&repo, &cwd, &before, dashes.map(|at| &args[at + 1..]))?;
    match command {
        "diff-files" if !revs.is_empty() || cached => {
            return Err(usage(command, "[<options>] [--] [<path>...]"));
        }
        "diff-index" if revs.len() != 1 => {
            return Err(usage(
                command,
                "[--cached] [<options>] <tree-ish> [--] [<path>...]",
            ));
        }
        _ => (),
    }
    if opts.mnemonic {
        let (old, new) = match (revs.len(), cached) {
            (0, false) => ("i/", "w/"),
            (_, true) => ("c/", "i/"),
            (1, false) => ("c/", "w/"),
            _ => ("a/", "b/"),
        };
        opts.prefixes = [old.into(), new.into()];
    }
    let differ = Differ::new(&repo, opts);

    let mut changes: Vec<Change> = Vec::new();
    // Combined diffs, which git prints ahead of the ordinary ones, by path.
    let mut combined: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    // The whole old side, for `--find-copies-harder`.
    let mut old_side: Vec<(Vec<u8>, Side)> = Vec::new();
    let tree_map = |id: &ObjectId| -> Result<BTreeMap<Vec<u8>, Entry>, Fail> {
        let mut map = puregit::walk::flatten_tree(repo.history(), id)?;
        map.retain(|p, _| spec.matches(p));
        Ok(map)
    };
    let directory = differ.opts.tool.as_ref().filter(|tool| tool.directory);
    if revs.len() > 2 && directory.is_some() {
        return Err("difftool --dir-diff needs a two-sided comparison".into());
    }
    if revs.len() > 2 {
        let new = resolve_tree(&repo, &revs[0])?;
        let mut lists = Vec::new();
        for r in &revs[1..] {
            let old = resolve_tree(&repo, r)?;
            lists.push(differ.trees(Some(old), Some(new), &spec)?);
        }
        let first = lists[0].clone();
        let found = combined_changes(lists);
        if !quiet {
            let mut out = Vec::new();
            let dense = merges == MergeDiff::Dense;
            differ.print_combined(&found, &first, formats, dense, &mut out)?;
            emit(&out);
        }
        if exit_code && !found.is_empty() {
            return Err(Fail::Code(1, String::new()));
        }
        return Ok(());
    } else if revs.len() == 2 {
        let [old, new] = [&revs[0], &revs[1]].map(|r| resolve_tree(&repo, r));
        changes = differ.trees(Some(old?), Some(new?), &spec)?;
    } else {
        // Against the index or the work tree. `base` is the tree to compare
        // with, or `None` to compare the work tree with the index itself.
        let base = match (revs.first(), cached) {
            (Some(r), _) => Some(tree_map(&resolve_tree(&repo, r)?)?),
            (None, true) => Some(match repo.head_id() {
                Ok(h) => tree_map(&read_commit(&repo, &h)?.tree)?,
                Err(_) => BTreeMap::new(),
            }),
            (None, false) => None,
        };
        if !cached {
            Cwd::in_work_tree(&repo)?;
        }
        let (index, mut edited) = if cached {
            (repo.index()?, BTreeMap::new())
        } else {
            repo.work_tree_diff(|path| spec.matches(path))?
        };
        if base.is_none() && edited.is_empty() && !index.entries.iter().any(|e| e.stage != 0) {
            return Ok(());
        }
        let mut entries: BTreeMap<&[u8], Vec<&puregit::index::IndexEntry>> = BTreeMap::new();
        for e in index.entries.iter().filter(|e| spec.matches(&e.path)) {
            entries.entry(&e.path).or_default().push(e);
        }
        let in_base = base.iter().flat_map(|b| b.keys().map(|p| &p[..]));
        let paths: BTreeSet<&[u8]> = entries.keys().copied().chain(in_base).collect();
        for path in paths {
            let staged = entries.get(path).map_or(&[][..], |v| &v[..]);
            let stage = |n: u8| staged.iter().copied().find(|e| e.stage == n);
            let conflicted = staged.iter().any(|e| e.stage != 0);
            // An intent-to-add entry is a placeholder for a file that is only
            // in the work tree: the index has no content for it.
            let in_index = |e: &puregit::index::IndexEntry| -> Option<Side> {
                let placeholder = e.extended_flags & puregit::index::EXT_INTENT_TO_ADD != 0;
                (!placeholder).then_some((e.mode, e.id))
            };
            if conflicted && cached {
                let old = base.as_ref().and_then(|b| b.get(path));
                changes.push(Change::unmerged(path, old.copied().map(side_of), None));
                continue;
            }
            // The entry whose work-tree file is compared; of a conflicted
            // path's, preferably our side.
            let entry = stage(0).or(stage(2));
            let (new, content) = match edited.remove(path) {
                Some(None) => (None, None),
                Some(Some(f)) => (Some((mode_num(f.mode), f.id)), Some(f.content)),
                None => (entry.or(staged.first().copied()).and_then(in_index), None),
            };
            if conflicted && base.is_none() {
                let mode = new.map(|(mode, _)| (mode, ObjectId::zero(repo.algo())));
                changes.push(Change::unmerged(path, None, mode));
            }
            if base.is_none()
                && directory.is_none()
                && let (Some(ours), Some(theirs)) = (stage(2), stage(3))
            {
                let bytes = match &content {
                    Some(c) => c.clone(),
                    None => side_content(&repo, new)?,
                };
                let work = Merged::Work(new.map(|n| (n.0, bytes)));
                let sides = [ours, theirs].map(|e| Some((e.mode, e.id)));
                let dense = merges == MergeDiff::Dense;
                let text = differ.combined_patch(path, &sides, &work, dense)?;
                combined.insert(path.to_vec(), text);
            }
            let old = match (&base, entry) {
                (Some(b), _) => b.get(path).copied().map(side_of),
                (None, Some(e)) => in_index(e),
                // Our side deleted it: there is nothing to compare with.
                (None, None) => continue,
            };
            if let Some(old) = old {
                old_side.push((path.to_vec(), old));
            }
            if old != new {
                changes.push(Change {
                    content,
                    ..Change::new(path, old, new)
                });
            }
        }
    }

    if revs.len() < 2 {
        changes = differ.find_renames(changes, || Ok(old_side))?;
    }
    let differs = !changes.is_empty();
    if !quiet && let Some(tool) = directory {
        tool.show_directories(&differ, &changes)?;
    } else if !quiet {
        if exit_code && !plumbing {
            // git then compares the files themselves, and has their ids.
            changes.iter_mut().for_each(|c| c.hashed = true);
        }
        let mut out = Vec::new();
        if formats.patch {
            // Paths with a combined diff are not in the rest at all.
            out.extend(combined.values().flatten());
            changes.retain(|c| !combined.contains_key(&c.path));
        }
        differ.print(&changes, formats, &mut out)?;
        emit(&out);
    }
    if exit_code && differs {
        return Err(Fail::Code(1, String::new()));
    }
    Ok(())
}
