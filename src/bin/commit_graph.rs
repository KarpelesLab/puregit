use super::*;
use puregit::repository::{GraphLayout, GraphOptions};
use std::io::BufRead;

pub(super) fn cmd_commit_graph(args: &[String]) -> CmdResult {
    const SYN: &str =
        "write [--reachable | --stdin-commits] [--append] [--split[=<strategy>]] | verify";
    let repo = open_here()?;
    let mut options = GraphOptions::default();
    let mut stdin = false;
    let mut reachable = false;
    let sub = args.first().map(String::as_str).unwrap_or("write");
    for arg in args.iter().skip(1) {
        match arg.as_str() {
            "--progress" | "--no-progress" => (),
            "--shallow" if sub == "verify" => (),
            _ if sub != "write" => return Err(usage("commit-graph", SYN)),
            "--changed-paths" => options.changed_paths = Some(true),
            "--no-changed-paths" => options.changed_paths = Some(false),
            "--reachable" => reachable = true,
            "--stdin-commits" => stdin = true,
            "--append" => options.append = true,
            "--no-append" => options.append = false,
            "--split" | "--split=no-merge" => options.layout = GraphLayout::Split,
            "--split=replace" => options.layout = GraphLayout::Replace,
            "--no-split" => options.layout = GraphLayout::Single,
            _ => return Err(usage("commit-graph", SYN)),
        }
    }
    if stdin && reachable {
        return Err(usage("commit-graph", SYN));
    }
    if stdin {
        let mut tips = Vec::new();
        for line in std::io::stdin().lock().lines() {
            tips.push(ObjectId::from_hex(repo.algo(), &line?)?);
        }
        options.tips = Some(tips);
    }
    match sub {
        "write" => {
            repo.write_commit_graph_with(&options)?;
        }
        "verify" => repo.verify_commit_graph()?,
        _ => return Err(usage("commit-graph", SYN)),
    }
    Ok(())
}
