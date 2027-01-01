use super::*;

pub(super) fn cmd_commit(args: &[String]) -> CmdResult {
    const SYN: &str = "commit [-q] [--allow-empty] [-a] [--no-edit] [-m <msg>...]";
    let mut messages = Vec::new();
    let mut quiet = false;
    let mut allow_empty = false;
    let mut all = false;
    let mut no_edit = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-m" | "--message" => {
                messages.push(args.get(i + 1).ok_or_else(|| usage("commit", SYN))?.clone());
                i += 1;
            }
            s if s.starts_with("--message=") => messages.push(s[10..].to_string()),
            s if s.starts_with("-m") && s.len() > 2 => messages.push(s[2..].to_string()),
            "-q" | "--quiet" => quiet = true,
            "--allow-empty" => allow_empty = true,
            "--no-edit" => no_edit = true,
            "-a" | "--all" => all = true,
            s => return Err(unknown_option("commit", s, SYN)),
        }
        i += 1;
    }
    let repo = open_here()?;
    work_tree(&repo, "commit")?;
    // A merge, cherry-pick or squash in progress has left a message to use.
    let prepared = match messages.is_empty() {
        true => ["MERGE_MSG", "SQUASH_MSG"]
            .iter()
            .find_map(|f| std::fs::read(repo.git_dir().join(f)).ok()),
        false => None,
    };
    if messages.is_empty() && prepared.is_none() {
        return Err(Fail::Usage(format!(
            "error: puregit commit requires -m <message>\nusage: git {SYN}"
        )));
    }
    let merging = repo.merge_state()?.is_some();
    // Before anything is staged or written, not even if in the end there is
    // nothing to commit: but unresolved conflicts come first.
    if !all {
        refuse_unmerged(&repo)?;
    }
    let author = ident(&repo, "AUTHOR")?;
    let committer = repo.identity(Role::Committer)?;
    if all {
        let options = puregit::status::StatusOptions::new()
            .with_renames(None)
            .with_untracked(puregit::status::UntrackedFiles::No)
            .with_ignore_submodules(Some(IgnoreSubmodules::Dirty));
        let status = puregit::status::status_with(&repo, &options)?;
        let wd = open_work_dir(&work_tree(&repo, "commit")?)?;
        let mut lock = repo.lock_index()?;
        let mut index = repo.index()?;
        let mut edits = BTreeMap::new();
        for (path, now) in tracked_changes(&repo, &wd, status.unstaged, status.unmerged) {
            let action = match now {
                Tracked::Submodule => add::gitlink(&repo, &path)?,
                _ => puregit::repository::Stage::File,
            };
            edits.insert(path, action);
        }
        repo.stage_paths(&mut index, &edits)?;
        lock.prepare(&index)?;
        lock.publish()?;
    }
    let index = repo.index()?;
    let tree = puregit::tree_builder::write_tree_from_index(repo.objects(), &index)?;
    let parent = repo.head_id().ok();
    let parent_tree = match &parent {
        Some(p) => Some(read_commit(&repo, p)?.tree),
        None => None,
    };
    if !merging
        && !allow_empty
        && (parent_tree == Some(tree) || (parent.is_none() && index.entries.is_empty()))
    {
        // The long `status`, which says why.
        let config = StatusConfig::load(&repo);
        let options = config.options()?;
        let report = puregit::status::status_with(&repo, &options)?;
        let mut view = config.view(&repo)?;
        view.commit = true;
        emit(&view.long(&repo, &report, options.untracked)?);
        return Err(Fail::Code(1, String::new()));
    }

    let message = match prepared {
        // There is no editor to show the comments in, so unless told that the
        // message is final, they are dropped as if it had been closed again.
        Some(m) => clean_prepared(&m, !no_edit),
        None => clean_message(&messages),
    };
    if message.is_empty() {
        return Err(Fail::Code(
            1,
            "Aborting commit due to empty commit message.".into(),
        ));
    }
    let who = identity_notes(&repo, &author, &committer)?;
    let id = repo.commit(&message, author, committer.signature)?;
    if !quiet {
        let label = match head_branch(&repo) {
            Some(b) => b.strip_prefix("refs/heads/").unwrap_or(&b).to_string(),
            None => "detached HEAD".to_string(),
        };
        let root = if parent.is_none() {
            " (root-commit)"
        } else {
            ""
        };
        let subject = subject_of(&message);
        let mut out = format!("[{label}{root} {}] {subject}\n", abbrev(&repo, &id)).into_bytes();
        out.extend_from_slice(&who);
        if !merging {
            let formats = Formats {
                shortstat: true,
                summary: true,
                ..Formats::NONE
            };
            out.extend(tree_stat(&repo, parent_tree.as_ref(), &tree, formats)?);
        }
        emit(&out);
    }
    Ok(())
}

/// Fails, listing them, if there are unresolved conflicts to commit.
fn refuse_unmerged(repo: &Repository) -> CmdResult {
    let index = repo.index()?;
    let unmerged = index.entries.iter().filter(|e| e.stage != 0);
    let unmerged: BTreeSet<&[u8]> = unmerged.map(|e| &e.path[..]).collect();
    if unmerged.is_empty() {
        return Ok(());
    }
    let mut out = Vec::new();
    for path in unmerged {
        out.extend_from_slice(format!("U\t{}\n", quote_path(path)).as_bytes());
    }
    emit(&out);
    Err(unresolved(repo, "Committing")?)
}

/// What `commit` says about who made the commit: the author if that is not the
/// committer, and the committer if nobody has configured one, with the advice to
/// do so.
fn identity_notes(
    repo: &Repository,
    author: &Signature,
    committer: &puregit::repository::identity::Identity,
) -> Result<Vec<u8>, Fail> {
    let mut out = Vec::new();
    let mut note = |what: &str, who: &Signature| {
        out.extend_from_slice(what.as_bytes());
        out.extend_from_slice(&[&who.name[..], b" <", &who.email, b">\n"].concat());
    };
    let who = &committer.signature;
    if (&author.name, &author.email) != (&who.name, &who.email) {
        note(" Author: ", author);
    }
    if committer.explicit {
        return Ok(out);
    }
    note(" Committer: ", who);
    if !advice(repo, "implicitIdentity")? {
        return Ok(out);
    }
    // It depends on whether there is a file yet to add the settings to.
    let dir = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let home = dir("HOME")
        .or_else(|| dir("USERPROFILE"))
        .map(PathBuf::from);
    let xdg = (dir("XDG_CONFIG_HOME").map(PathBuf::from))
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let has_file = home.is_some_and(|h| h.join(".gitconfig").exists())
        || xdg.is_some_and(|x| x.join("git/config").exists());
    let how = if has_file {
        "You can suppress this message by setting them explicitly:\n\
         \n    \
             git config --global user.name \"Your Name\"\n    \
             git config --global user.email you@example.com\n"
    } else {
        "You can suppress this message by setting them explicitly. Run the\n\
         following command and follow the instructions in your editor to edit\n\
         your configuration file:\n\
         \n    \
             git config --global --edit\n"
    };
    out.extend_from_slice(
        format!(
            "Your name and email address were configured automatically based\n\
             on your username and hostname. Please check that they are accurate.\n\
             {how}\
             \n\
             After doing this, you may fix the identity used for this commit with:\n\
             \n    \
                 git commit --amend --reset-author\n\
             \n"
        )
        .as_bytes(),
    );
    Ok(out)
}

/// A prepared commit message with its lines tidied up as by [`clean_message`],
/// and without comment lines if `comments` are to go.
pub(super) fn clean_prepared(message: &[u8], comments: bool) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut blank = false;
    for line in message.split(|&b| b == b'\n') {
        if comments && line.starts_with(b"#") {
            continue;
        }
        let line = line.trim_ascii_end();
        if line.is_empty() {
            blank = !out.is_empty();
            continue;
        }
        if std::mem::take(&mut blank) {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out
}

/// The refusal to go on (`doing` something) with unresolved conflicts.
pub(super) fn unresolved(repo: &Repository, doing: &str) -> Result<Fail, Fail> {
    let hints = match advice(repo, "resolveConflict")? {
        true => {
            "hint: Fix them up in the work tree, and then use 'git add/rm <file>'\n\
             hint: as appropriate to mark resolution and make a commit.\n"
        }
        false => "",
    };
    Ok(Fail::Code(
        128,
        format!(
            "error: {doing} is not possible because you have unmerged files.\n{hints}\
             fatal: Exiting because of an unresolved conflict."
        ),
    ))
}

/// What `git commit` and `git merge` print about the changes between two trees
/// (`None` is the empty one): the given formats, with renames paired up unless
/// `diff.renames` is off.
pub(super) fn tree_stat(
    repo: &Repository,
    old: Option<&ObjectId>,
    new: &ObjectId,
    formats: Formats,
) -> Result<Vec<u8>, Fail> {
    let differ = Differ::new(repo, DiffOpts::porcelain(repo)?);
    let changes = differ.trees(old.copied(), Some(*new), &Pathspec::default())?;
    let mut out = Vec::new();
    differ.lists(&changes, formats, &mut out)?;
    Ok(out)
}
