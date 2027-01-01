use super::*;

pub(super) fn gc(args: &[String]) -> CmdResult {
    let mut auto = false;
    let mut expire = None;
    for a in args {
        match a.as_str() {
            "--auto" => auto = true,
            "--quiet" | "-q" | "--no-detach" => {}
            "--prune" => expire = None,
            "--no-prune" => expire = Some("never"),
            s if s.starts_with("--prune=") => expire = Some(&s[8..]),
            s => return Err(unknown_option("gc", s, "[--auto] [--prune[=<date>]] [-q]")),
        }
    }
    open_here()?.gc(auto, expire)?;
    Ok(())
}

pub(super) fn repack(args: &[String]) -> CmdResult {
    let (mut all, mut delete) = (false, false);
    for arg in args {
        match arg.as_str() {
            "--quiet" => {}
            val if val.starts_with('-') && val.len() > 1 => {
                for c in val[1..].chars() {
                    match c {
                        'q' => {}
                        'a' => all = true,
                        'd' => delete = true,
                        _ => return Err(unknown_option("repack", val, "[-a] [-d] [-q]")),
                    }
                }
            }
            _ => return Err(usage("repack", "[-a] [-d] [-q]")),
        }
    }
    let mut repo = open_here()?;
    if all {
        repo.repack_all(delete)?;
    } else {
        repo.repack_loose(delete)?;
    }
    Ok(())
}

pub(super) fn pack_refs(args: &[String]) -> CmdResult {
    let (mut all, mut prune) = (false, true);
    for arg in args {
        match arg.as_str() {
            "--all" => all = true,
            "--no-prune" => prune = false,
            "--prune" => prune = true,
            s => return Err(unknown_option("pack-refs", s, "[--all] [--no-prune]")),
        }
    }
    let repo = open_here()?;
    repo.refs().pack_refs(repo.objects(), all, prune)?;
    Ok(())
}

pub(super) fn prune(args: &[String]) -> CmdResult {
    let (mut dry, mut verbose) = (false, false);
    for arg in args {
        match arg.as_str() {
            "-n" | "--dry-run" => dry = true,
            "-v" | "--verbose" => verbose = true,
            "-nv" | "-vn" => {
                dry = true;
                verbose = true;
            }
            "--expire=now" => {}
            s => return Err(unknown_option("prune", s, "[-n] [-v]")),
        }
    }
    let mut repo = open_here()?;
    if dry || verbose {
        for id in repo.prune_candidates()? {
            let (ty, _) = repo.objects().read(&id)?;
            println!("{id} {}", ty.as_str());
        }
    }
    if !dry {
        repo.prune()?;
    }
    Ok(())
}
