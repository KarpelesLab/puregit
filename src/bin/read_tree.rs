use super::*;

/// `read-tree <tree-ish>` — resolve a tree/commit and load its tree into the
/// index, replacing the current staged contents.
pub(super) fn cmd_read_tree(args: &[String]) -> CmdResult {
    let rev = args
        .first()
        .ok_or_else(|| usage("read-tree", "<tree-ish>"))?;
    let repo = open_here()?;
    let tree = resolve_tree(&repo, rev)?;
    repo.read_tree(&tree)?;
    Ok(())
}
