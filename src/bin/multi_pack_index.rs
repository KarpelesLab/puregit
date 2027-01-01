use super::*;

/// `multi-pack-index write|verify` — write `objects/pack/multi-pack-index`
/// covering every `.idx`, or parse-and-verify it.
pub(super) fn cmd_multi_pack_index(args: &[String]) -> CmdResult {
    let sub = args.first().map(String::as_str).unwrap_or("write");
    let repo = open_here()?;
    match sub {
        "write" => {
            let n = repo.write_multi_pack_index()?;
            eprintln!("multi-pack-index: wrote an index over {n} pack(s)");
            Ok(())
        }
        "verify" => {
            let path = repo.git_path("objects/pack/multi-pack-index");
            let data =
                std::fs::read(&path).map_err(|e| format!("reading multi-pack-index: {e}"))?;
            let m = puregit::multi_pack_index::MultiPackIndex::parse(repo.algo(), &data)?;
            eprintln!(
                "multi-pack-index: OK, {} object(s) over {} pack(s)",
                m.len(),
                m.pack_names().len()
            );
            Ok(())
        }
        other => Err(format!("multi-pack-index: unknown subcommand '{other}'").into()),
    }
}
