use super::*;

pub(super) fn cmd_checkout(args: &[String]) -> CmdResult {
    const SYN: &str =
        "checkout [<options>] <branch>\n   or: git checkout [<options>] [<branch>] -- <file>...";
    let mut quiet = false;
    let mut detach = false;
    let mut ignore_worktrees = false;
    let mut mode = CheckoutMode::Safe;
    let mut new_branch: Option<String> = None;
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-q" | "--quiet" => quiet = true,
            "-f" | "--force" => mode = CheckoutMode::Force,
            "--ignore-other-worktrees" => ignore_worktrees = true,
            "--detach" => detach = true,
            "-b" => {
                i += 1;
                new_branch = Some(args.get(i).ok_or_else(|| usage("checkout", SYN))?.clone());
            }
            "-" => positional.push("@{-1}".to_owned()),
            s if s.starts_with('-') => return Err(unknown_option("checkout", s, SYN)),
            s => positional.push(s.to_string()),
        }
        i += 1;
    }
    let repo = open_here()?;
    if let Some(first) = positional.first_mut()
        && let Some(previous) = switch::previous(&repo, first)
    {
        *first = previous;
    }
    let opts = SwitchOpts {
        quiet,
        mode,
        ignore_worktrees,
    };
    if let Some(nb) = new_branch {
        return switch_new(&repo, &nb, positional.first().map(String::as_str), opts);
    }
    let target = positional.first().cloned();
    if detach {
        return switch_detached(&repo, target.as_deref().unwrap_or("HEAD"), opts);
    }
    let target = match target {
        Some(t) if t != "HEAD" => t,
        // Neither moves HEAD, nor detaches it.
        _ => return checkout_in_place(&repo, opts),
    };
    if repo.refs().lookup(&format!("refs/heads/{target}")).is_ok() {
        return switch_branch(&repo, &target, opts);
    }
    if resolve(&repo, &target).is_ok_and(|id| peel_to(&repo, id, ObjectType::Commit).is_ok()) {
        return switch_detached(&repo, &target, opts);
    }
    Err(Fail::Code(
        1,
        format!("error: pathspec '{target}' did not match any file(s) known to git"),
    ))
}
