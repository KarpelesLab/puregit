use super::*;

/// `show [<options>] [<object>...] [--] [<path>...]` (default `HEAD`) — display
/// objects. A commit prints its header and message followed by its changes (for
/// a merge, the dense combined diff, or with `-c` the full one), which paths
/// limit; a tag prints its header and then the object it points at; a tree
/// lists its entry names; a blob prints its raw contents.
pub(super) fn cmd_show(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut opts = DiffOpts::porcelain(&repo)?;
    opts.textconv = true;
    let mut identities = mailmap::Identities::new(&repo, false)?;
    let mut pretty = Pretty::Medium;
    let mut notes = notes::Selection::default();
    let mut merges = MergeDiff::Dense;
    let mut before = Vec::new();
    let dashes = args.iter().position(|a| a == "--");
    for a in &args[..dashes.unwrap_or(args.len())] {
        if !a.starts_with('-') {
            before.push(a.clone());
        } else if !identities.take(a)
            && !notes.take(a)
            && !CommitPrinter::take(a, &mut opts, &mut pretty, &mut merges)?
        {
            return Err(Fail::Fatal(format!("unrecognized argument: {a}")));
        }
    }
    let cwd = Cwd::of(&repo)?;
    let (mut specs, paths) =
        split_revs_and_paths(&repo, &cwd, &before, dashes.map(|at| &args[at + 1..]))?;
    if specs.is_empty() {
        specs.push("HEAD".into());
    }
    let ids = specs
        .iter()
        .map(|spec| resolve_rev(&repo, spec))
        .collect::<Result<Vec<_>, _>>()?;
    let blob_textconv = opts.textconv
        && args[..dashes.unwrap_or(args.len())]
            .iter()
            .any(|a| a == "--textconv");
    let mut printer = CommitPrinter::new(
        &repo,
        opts,
        pretty,
        merges,
        Formats::PATCH,
        paths,
        &identities,
    )?;
    printer.notes = notes.load(&repo, &printer.pretty)?;
    for (spec, id) in specs.iter().zip(&ids) {
        if blob_textconv
            && let Some((_, path)) = spec.split_once(':')
            && let Object::Blob(data) = repo.read_object(id)?
        {
            emit(&diff_driver::textconv(&repo, path.as_bytes(), data)?);
            continue;
        }
        let mut out = Vec::new();
        printer.object(spec, id, &mut out)?;
        emit(&out);
    }
    Ok(())
}
