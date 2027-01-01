use super::*;

/// `ls-tree [<options>] <tree-ish> [<path>...]` — lists a tree. Like git, it
/// is relative to the current directory: with no paths it lists the entries of
/// that directory in the tree, and paths are resolved against it. A path
/// naming a directory selects its entry, one ending in `/` what is in it.
/// `--full-name` prints names from the root; `--full-tree` also ignores the
/// current directory for choosing entries.
pub(super) fn cmd_ls_tree(args: &[String]) -> CmdResult {
    const SYN: &str = "ls-tree [<options>] <tree-ish> [<path>...]";
    let mut opts = LsTreeOpts {
        recursive: false,
        show_trees: false,
        only_trees: false,
        name_only: false,
        nul: false,
        full_name: false,
        specs: Vec::new(),
    };
    let mut full_tree = false;
    let mut only_paths = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            s if only_paths => positional.push(s),
            "-r" => opts.recursive = true,
            "-t" => opts.show_trees = true,
            "-d" => opts.only_trees = true,
            "-z" => opts.nul = true,
            "--name-only" | "--name-status" => opts.name_only = true,
            "--full-name" => opts.full_name = true,
            "--full-tree" => full_tree = true,
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("ls-tree", s, SYN)),
            s => positional.push(s),
        }
    }
    let Some((rev, paths)) = positional.split_first() else {
        return Err(usage("ls-tree", SYN));
    };
    let repo = open_here()?;
    let id = resolve_object(&repo, rev)?;
    let mut cwd = Cwd::of(&repo)?;
    if full_tree {
        cwd.prefix.clear();
    }
    for p in paths {
        opts.specs.push(cwd.spec(p)?);
    }
    if opts.specs.is_empty() {
        opts.specs.push(cwd.prefix.clone());
    }
    // `-d -r` lists every tree it passes through, as `-t` does.
    opts.show_trees |= opts.only_trees && opts.recursive;
    let tree = peel_to(&repo, id, ObjectType::Tree)
        .map_err(|_| Fail::Fatal("not a tree object".into()))?;
    let mut out = Vec::new();
    ls_tree_into(&repo, &tree, b"", &cwd, &opts, &mut out)?;
    emit(&out);
    Ok(())
}

struct LsTreeOpts {
    recursive: bool,
    show_trees: bool,
    only_trees: bool,
    name_only: bool,
    nul: bool,
    /// Print names from the root rather than from the current directory.
    full_name: bool,
    /// The repository paths to list (an empty one selects everything).
    specs: Vec<Vec<u8>>,
}

fn ls_tree_into(
    repo: &Repository,
    tree: &ObjectId,
    prefix: &[u8],
    cwd: &Cwd,
    o: &LsTreeOpts,
    out: &mut Vec<u8>,
) -> CmdResult {
    let t = match repo.read_object(tree)? {
        Object::Tree(t) => t,
        _ => return Err("not a tree object".into()),
    };
    for e in &t.entries {
        let mut path = prefix.to_vec();
        path.extend_from_slice(&e.name);
        let is_tree = e.mode == FileMode::Tree;
        let matched = selected(&path, &o.specs);
        let mut sub = path.clone();
        sub.push(b'/');
        // A spec for something inside this tree leads into it even without
        // `-r` (`dir/` is such a spec, `dir` is not).
        let leads_in = is_tree && o.specs.iter().any(|s| s.starts_with(&sub));
        let descend = leads_in || (is_tree && matched && o.recursive);
        let show = if descend {
            o.show_trees
        } else {
            matched && (is_tree || !o.only_trees)
        };
        if show {
            if !o.name_only {
                out.extend_from_slice(
                    format!("{:06o} {} {}\t", mode_num(e.mode), mode_kind(e.mode), e.id).as_bytes(),
                );
            }
            let name = if o.full_name {
                path
            } else {
                cwd.relative(&path)
            };
            if o.nul {
                out.extend_from_slice(&name);
                out.push(0);
            } else {
                out.extend_from_slice(quote_path(&name).as_bytes());
                out.push(b'\n');
            }
        }
        if descend {
            ls_tree_into(repo, &e.id, &sub, cwd, o, out)?;
        }
    }
    Ok(())
}
