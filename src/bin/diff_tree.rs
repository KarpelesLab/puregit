use super::*;

/// `diff-tree [-r] [<options>] <tree-ish> <tree-ish> [--] [<path>...]` — the
/// changes between two trees, in the raw format unless another is asked for.
///
/// This is plumbing: of the configuration only the basic settings count, and
/// renames are detected only on request. Without `-r` a changed directory is
/// one entry, but the formats that look into files imply it.
pub(super) fn cmd_diff_tree(args: &[String]) -> CmdResult {
    const SYN: &str = "diff-tree [-r] [<diff-options>] <tree-ish> <tree-ish> [<path>...]";
    let mut recursive = false;
    let mut before = Vec::new();
    let repo = open_here()?;
    let mut opts = DiffOpts::plumbing(&repo)?;
    let dashes = args.iter().position(|a| a == "--");
    for a in &args[..dashes.unwrap_or(args.len())] {
        match a.as_str() {
            "-r" => recursive = true,
            s if !s.starts_with('-') => before.push(s.to_string()),
            s => {
                if !opts.take(s)? {
                    return Err(unknown_option("diff-tree", s, SYN));
                }
            }
        }
    }
    let cwd = Cwd::of(&repo)?;
    let (revs, spec) =
        split_revs_and_paths(&repo, &cwd, &before, dashes.map(|at| &args[at + 1..]))?;
    if revs.len() != 2 {
        return Err(usage("diff-tree", SYN));
    }
    let formats = opts.formats(Formats::RAW)?;
    let lists = Formats {
        raw: formats.raw,
        names: formats.names,
        name_status: formats.name_status,
        ..Formats::NONE
    };
    let old = Some(resolve_tree(&repo, &revs[0])?);
    let new = Some(resolve_tree(&repo, &revs[1])?);
    let differ = Differ::new(&repo, opts);
    let changes = if recursive || formats != lists {
        differ.trees(old, new, &spec)?
    } else {
        let changes = tree_changes(&repo, old, new, &spec, Depth::Entries)?;
        differ.find_renames(changes, || {
            let Some(Object::Tree(t)) = old.map(|id| repo.read_object(&id)).transpose()? else {
                return Ok(Vec::new());
            };
            Ok(t.entries
                .into_iter()
                .map(|e| (e.name, (mode_num(e.mode), e.id)))
                .collect())
        })?
    };
    let mut out = Vec::new();
    differ.print(&changes, formats, &mut out)?;
    emit(&out);
    Ok(())
}
