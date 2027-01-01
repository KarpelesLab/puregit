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
            "-" => positional.push("@{-1}".to_owned()),
            s if s.starts_with('-') => return Err(unknown_option("switch", s, SYN)),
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

/// Expand a previous checkout to its *name*. A branch may have moved
/// since checkout, while a detached source is recorded as a full object ID.
pub(super) fn previous(repo: &Repository, spec: &str) -> Option<String> {
    let digits = spec.strip_prefix("@{-")?.strip_suffix('}')?;
    if !digits.as_bytes().iter().all(u8::is_ascii_digit) {
        return None;
    }
    let index = digits.parse::<usize>().ok()?.checked_sub(1)?;
    let log = read_log(repo, "HEAD")?;
    let from = log
        .lines()
        .rev()
        .filter_map(|line| {
            let message = line
                .split_once('\t')?
                .1
                .strip_prefix("checkout: moving from ")?;
            Some(message.split_once(" to ")?.0)
        })
        .nth(index)?;
    puregit::refs::is_valid_ref_name(&format!("refs/heads/{from}")).then(|| from.to_owned())
}
