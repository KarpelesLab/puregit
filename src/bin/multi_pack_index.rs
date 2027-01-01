use super::*;

pub(super) fn cmd_multi_pack_index(args: &[String]) -> CmdResult {
    const SYN: &str = "write [--incremental] | verify";
    let mut sub = None;
    let mut incremental = false;
    for arg in args {
        match arg.as_str() {
            "--incremental" => incremental = true,
            "--no-incremental" => incremental = false,
            "--progress" | "--no-progress" => {}
            "write" | "verify" if sub.is_none() => sub = Some(arg.as_str()),
            _ => return Err(usage("multi-pack-index", SYN)),
        }
    }
    let repo = open_here()?;
    match (sub.unwrap_or("write"), incremental) {
        ("verify", false) => {
            repo.verify_multi_pack_index()?;
        }
        ("write", true) => {
            repo.write_incremental_multi_pack_index()?;
        }
        ("write", false) => {
            repo.write_multi_pack_index()?;
        }
        _ => return Err(usage("multi-pack-index", SYN)),
    }
    Ok(())
}
