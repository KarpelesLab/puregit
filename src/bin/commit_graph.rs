use super::*;

/// `commit-graph write|verify` — write the `objects/info/commit-graph` cache
/// (covering all commits reachable from refs/HEAD) or parse-and-verify it.
pub(super) fn cmd_commit_graph(args: &[String]) -> CmdResult {
    let sub = args.first().map(String::as_str).unwrap_or("write");
    let repo = open_here()?;
    match sub {
        "write" => {
            let n = repo.write_commit_graph()?;
            eprintln!("commit-graph: wrote {n} commit(s)");
            Ok(())
        }
        "verify" => {
            let path = repo.git_path("objects/info/commit-graph");
            let data = std::fs::read(&path).map_err(|e| format!("reading commit-graph: {e}"))?;
            let g = puregit::commit_graph::CommitGraph::parse(repo.algo(), &data)?;
            eprintln!("commit-graph: OK, {} commit(s)", g.len());
            Ok(())
        }
        other => Err(format!("commit-graph: unknown subcommand '{other}'").into()),
    }
}
