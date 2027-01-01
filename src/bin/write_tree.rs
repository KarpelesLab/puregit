use super::*;

pub(super) fn cmd_write_tree(args: &[String]) -> CmdResult {
    use puregit::tree_builder::write_tree_from_index;
    if let Some(a) = args.first() {
        return Err(unknown_option(
            "write-tree",
            a,
            "write-tree [--missing-ok] [--prefix=<prefix>/]",
        ));
    }
    let repo = open_here()?;
    let index = repo.sparse_index()?;
    let id = write_tree_from_index(repo.objects(), &index)?;
    println!("{id}");
    Ok(())
}
