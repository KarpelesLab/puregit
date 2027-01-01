use super::*;
use puregit::index::EXT_INTENT_TO_ADD;

const SYN: &str = "[--missing-ok] [--prefix=<prefix>/]";

pub(super) fn cmd_write_tree(args: &[Vec<u8>]) -> CmdResult {
    let mut missing_ok = false;
    let mut prefix = &[][..];
    let mut args = args.iter().map(Vec::as_slice);
    while let Some(arg) = args.next() {
        match arg {
            b"--missing-ok" => missing_ok = true,
            b"--no-missing-ok" => missing_ok = false,
            b"--prefix" => prefix = args.next().ok_or_else(|| usage("write-tree", SYN))?,
            b"--" => break,
            _ if arg.starts_with(b"--prefix=") => prefix = &arg[9..],
            _ if arg.starts_with(b"-") => {
                return Err(unknown_option("write-tree", &lossy(arg), SYN));
            }
            _ => (),
        }
    }
    let repo = open_here()?;
    let index = repo.sparse_index()?;
    let mut conflicts = 0;
    for e in index.entries.iter().filter(|e| e.stage != 0) {
        if conflicts < 10 {
            eprintln!("{}: unmerged ({})", lossy(&e.path), e.id);
        }
        conflicts += 1;
    }
    if conflicts > 0 {
        if conflicts > 10 {
            eprintln!("...");
        }
        return Err("git-write-tree: error building trees".into());
    }
    if !missing_ok
        && repo
            .config()?
            .get("extensions", None, "partialClone")
            .is_none()
    {
        // Repeated entries commonly refer to the same blob. Avoid a
        // filesystem probe for packed objects or a repeat of the last ID.
        let mut last = None;
        for e in &index.entries {
            if e.mode == 0o160000 || e.extended_flags & EXT_INTENT_TO_ADD != 0 || last == Some(e.id)
            {
                continue;
            }
            if !repo.objects().contains_packed(&e.id) && !repo.objects().contains(&e.id) {
                eprintln!(
                    "error: invalid object {:o} {} for '{}'",
                    e.mode,
                    e.id,
                    lossy(&e.path)
                );
                return Err("git-write-tree: error building trees".into());
            }
            last = Some(e.id);
        }
    }
    let mut id = puregit::tree_builder::write_tree_from_index(repo.objects(), &index)?;
    let missing = || format!("git-write-tree: prefix {} not found", lossy(prefix));
    if prefix.starts_with(b"/") {
        return Err(missing().into());
    }
    for component in prefix.split(|&b| b == b'/').filter(|s| !s.is_empty()) {
        let data = repo.objects().read_typed(&id, ObjectType::Tree)?;
        let tree = Tree::parse(repo.algo(), &data)?;
        id = tree
            .get(component)
            .filter(|e| e.mode == FileMode::Tree)
            .ok_or_else(missing)?
            .id;
    }
    println!("{id}");
    Ok(())
}
