use super::*;

/// `verify-pack <packfile>` — validate a pack against its `.idx`. The index path
/// is derived by swapping the `.pack` suffix for `.idx`. Runs in a repository so
/// bases of a thin pack can be resolved from the object store.
pub(super) fn cmd_verify_pack(args: &[String]) -> CmdResult {
    let pack_path = args
        .first()
        .ok_or_else(|| usage("verify-pack", "<pack>.idx..."))?;
    let pack_path = match pack_path.strip_suffix(".idx") {
        Some(stem) => format!("{stem}.pack"),
        None => pack_path.clone(),
    };
    let idx_path = match pack_path.strip_suffix(".pack") {
        Some(stem) => format!("{stem}.idx"),
        None => format!("{pack_path}.idx"),
    };
    let pack = std::fs::read(&pack_path).map_err(|e| format!("reading {pack_path}: {e}"))?;
    let idx = std::fs::read(&idx_path).map_err(|e| format!("reading {idx_path}: {e}"))?;

    let repo = open_here()?;
    let resolver = |id: &ObjectId| repo.objects().read(id);
    let v = puregit::pack::verify_pack(&pack, &idx, repo.algo(), &resolver)?;

    for p in &v.problems {
        println!("{p}");
    }
    if v.is_ok() {
        eprintln!("verify-pack: {} object(s) ok", v.objects);
        Ok(())
    } else {
        Err(format!("{} problem(s) found", v.problems.len()).into())
    }
}
