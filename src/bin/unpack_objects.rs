use super::*;

/// `unpack-objects [-q] [<pack>]` — explode a packfile into loose objects. Like
/// git, the pack is read from stdin; a path argument is accepted as a
/// convenience.
pub(super) fn cmd_unpack_objects(args: &[String]) -> CmdResult {
    let mut quiet = false;
    let mut path = None;
    for a in args {
        match a.as_str() {
            "-q" => quiet = true,
            "-n" | "--strict" => {}
            s if s.starts_with('-') => {
                return Err(usage("unpack-objects", "[-n] [-q] [-r] [--strict]"));
            }
            s => path = Some(s.to_string()),
        }
    }
    let pack = match &path {
        Some(p) => std::fs::read(p).map_err(|e| format!("reading {p}: {e}"))?,
        None => {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf)?;
            buf
        }
    };
    let repo = open_here()?;
    let ids = repo.ingest_pack(&pack)?;
    if !quiet {
        eprintln!("Unpacking objects: 100% ({0}/{0}), done.", ids.len());
    }
    Ok(())
}
