//! Run commands supplied with -x or in the edited rebase plan. The
//! sequencer records the command before starting it so that a child can
//! inspect the remaining steps or interrupt the run without replaying it.
use super::*;
use oscall::process::{Command, find_program_vec};

pub(super) fn insert(
    items: &mut Vec<Instruction>,
    commands: Vec<String>,
    zero: ObjectId,
) -> CmdResult {
    if commands.is_empty() {
        return Ok(());
    }
    for command in &commands {
        if command.trim().is_empty() {
            return Err(Fail::Code(1, "error: empty exec command".into()));
        }
        if command.contains(['\n', '\r', '\0']) {
            return Err(Fail::Code(
                1,
                "error: exec commands cannot contain newlines".into(),
            ));
        }
    }
    let mut original = std::mem::take(items).into_iter().peekable();
    while let Some(item) = original.next() {
        let run =
            item.action.writes_commit() && !original.peek().is_some_and(|next| next.action.meld());
        items.push(item);
        if run {
            items.extend(commands.iter().map(|command| Instruction {
                action: Action::Exec,
                id: zero,
                subject: command.clone(),
                empty: false,
            }));
        }
    }
    Ok(())
}

impl Rebase<'_> {
    pub(super) fn execute(&self, command: &str) -> Result<Progress, Fail> {
        let root = work_tree(self.repo, "rebase")?;
        let search = std::env::var_os("PATH").unwrap_or_default();
        let program = find_program_vec("sh", search.as_os_str()).map_err(|_| "cannot run sh")?;
        let shell = discovery::real_path(os_path(&program))?;
        if shell.starts_with(discovery::real_path(root.clone())?) {
            return Err("refusing to run a shell from the worktree".into());
        }
        if !self.opts.quiet {
            eprintln!("Executing: {command}");
        }
        std::io::stdout().flush()?;
        let mut child = Command::new(shell.as_path())
            .args(&["-c", command])
            .current_dir(root.as_path())
            .spawn()
            .map_err(|e| format!("cannot run sh: {e}"))?;
        let success = child.wait().map_err(|e| e.to_string())?.success();
        if head_branch(self.repo).is_some() {
            return Err("HEAD is no longer detached, refusing to continue the rebase".into());
        }
        let report = tracked(self.repo)?;
        let dirty =
            !report.unmerged.is_empty() || !report.staged.is_empty() || !report.unstaged.is_empty();
        if success && !dirty {
            return Ok(Progress::Next);
        }
        let status = if success { "succeeded" } else { "failed" };
        eprintln!("warning: execution {status}: {command}");
        if dirty {
            eprintln!("Commit or stash your changes, and then run");
        } else {
            eprintln!("You can fix the problem, and then run");
        }
        eprintln!("\n  git rebase --continue\n");
        Ok(Progress::Conflict)
    }
}
