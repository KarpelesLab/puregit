use super::*;

pub(super) fn cmd_switch(args: &[String]) -> CmdResult {
    const SYN: &str = "switch [<options>] [<branch>]";
    let mut quiet = false;
    let mut detach = false;
    let mut ignore_worktrees = false;
    let mut mode = CheckoutMode::Safe;
    let mut create: Option<String> = None;
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-q" | "--quiet" => quiet = true,
            "-f" | "--force" => mode = CheckoutMode::Force,
            // Unlike --force, this still protects untracked files.
            "--discard-changes" => {
                if mode == CheckoutMode::Safe {
                    mode = CheckoutMode::DiscardChanges;
                }
            }
            "--ignore-other-worktrees" => ignore_worktrees = true,
            "-d" | "--detach" => detach = true,
            "-c" | "--create" => {
                i += 1;
                create = Some(args.get(i).ok_or_else(|| usage("switch", SYN))?.clone());
            }
            s if s.starts_with('-') => return Err(unknown_option("switch", s, SYN)),
            s => positional.push(s.to_string()),
        }
        i += 1;
    }
    let repo = open_here()?;
    // Unlike `checkout`, this never abandons an operation in progress.
    for (file, doing, command) in [
        ("rebase-merge", "rebasing", "rebase"),
        ("rebase-apply", "rebasing", "rebase"),
        ("MERGE_HEAD", "merging", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-picking", "cherry-pick"),
        ("REVERT_HEAD", "reverting", "revert"),
    ] {
        if repo.git_dir().join(file).exists() {
            return Err(format!(
                "cannot switch branch while {doing}\n\
                 Consider \"git {command} --quit\" or \"git worktree add\"."
            )
            .into());
        }
    }
    let opts = SwitchOpts {
        quiet,
        mode,
        ignore_worktrees,
    };
    if let Some(nb) = create {
        let opts = match positional.is_empty() {
            // With no start point there is nothing to switch, so git keeps the
            // changes even when told to discard them.
            true => SwitchOpts {
                mode: CheckoutMode::Safe,
                ..opts
            },
            false => opts,
        };
        return switch_new(&repo, &nb, positional.first().map(String::as_str), opts);
    }
    let target = positional
        .first()
        .cloned()
        .ok_or_else(|| Fail::Fatal("missing branch or commit argument".into()))?;
    if detach {
        return switch_detached(&repo, &target, opts);
    }
    if repo.refs().lookup(&format!("refs/heads/{target}")).is_ok() {
        return switch_branch(&repo, &target, opts);
    }
    if resolve(&repo, &target).is_ok() {
        return Err(format!("a branch is expected, got '{target}'").into());
    }
    Err(format!("invalid reference: {target}").into())
}
