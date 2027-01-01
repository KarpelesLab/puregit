use super::*;

const MERGE_SYN: &str =
    "merge [<options>] [<commit>]\n   or: git merge --abort\n   or: git merge --continue";

/// The options of `merge`.
struct MergeArgs {
    messages: Vec<String>,
    signoff: bool,
    ours: bool,
    strategy: Option<String>,
    squash: bool,
    autostash: Option<bool>,
    rerere: Option<bool>,
    favor: Option<puregit::diff::Favor>,
    file: Option<String>,
    into_name: Option<String>,
    fast_forward: Option<puregit::merge::FastForward>,
    commit: bool,
    verify: bool,
    quiet: bool,
    stat: Option<bool>,
    /// How many commits to list in the message.
    log: Option<usize>,
    allow_unrelated: bool,
    commits: Vec<String>,
}

/// The number of commits `--log` lists unless told otherwise.
const MERGE_LOG: usize = 20;

fn parse_merge(args: &[String]) -> Result<MergeArgs, Fail> {
    use puregit::merge::FastForward;
    let mut explicit_commit = false;
    let mut m = MergeArgs {
        signoff: false,
        ours: false,
        strategy: None,
        squash: false,
        autostash: None,
        rerere: None,
        favor: None,
        messages: Vec::new(),
        file: None,
        into_name: None,
        fast_forward: None,
        commit: true,
        verify: true,
        quiet: false,
        stat: None,
        log: None,
        allow_unrelated: false,
        commits: Vec::new(),
    };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        // The value of an option, either in the same argument or the next.
        let mut value = |attached: Option<&str>| match attached {
            Some(v) => Ok(v.to_string()),
            None => rest.next().cloned().ok_or_else(|| {
                let what = match arg.strip_prefix("--") {
                    Some(name) => format!("option `{name}'"),
                    None => format!("switch `{}'", arg.trim_start_matches('-')),
                };
                Fail::Code(129, format!("error: {what} requires a value"))
            }),
        };
        let (name, attached) = match arg.split_once('=') {
            Some((name, v)) if name.starts_with("--") => (name, Some(v)),
            _ if !arg.starts_with("--") && arg.starts_with('-') && arg.len() > 2 => {
                // `-mtext`; other letters can be combined, but are few.
                match arg.get(..2) {
                    Some(name @ ("-m" | "-F" | "-s" | "-X")) => (name, Some(&arg[2..])),
                    _ => (&arg[..], None),
                }
            }
            _ => (&arg[..], None),
        };
        match (name, attached) {
            ("-m" | "--message", v) => m.messages.push(value(v)?),
            ("-F" | "--file", v) => m.file = Some(value(v)?),
            ("--into-name", v) => m.into_name = Some(value(v)?),
            ("--log", Some(v)) => {
                m.log = Some(v.parse().map_err(|_| {
                    Fail::Code(129, "error: option `log' expects a numerical value".into())
                })?);
            }
            ("-s" | "--strategy", v) => {
                let strategy = value(v)?;
                m.ours = strategy == "ours";
                m.strategy = Some(strategy.clone());
                if !["ort", "recursive", "ours", "octopus"].contains(&&strategy[..]) {
                    return Err(Fail::Code(
                        1,
                        format!(
                            "Could not find merge strategy '{strategy}'.\n\
                             Available strategies are: octopus ort ours recursive."
                        ),
                    ));
                }
            }
            ("-X" | "--strategy-option", v) => {
                m.favor = Some(match value(v)?.as_str() {
                    "ours" => puregit::diff::Favor::Ours,
                    "theirs" => puregit::diff::Favor::Theirs,
                    other => return Err(format!("unknown strategy option: -X{other}").into()),
                });
            }
            (_, Some(_)) => return Err(unknown_option("merge", arg, MERGE_SYN)),
            ("--no-message", _) => m.messages.clear(),
            ("--log", _) => m.log = Some(MERGE_LOG),
            ("--no-log", _) => m.log = Some(0),
            ("--ff", _) => m.fast_forward = Some(FastForward::Allowed),
            ("--no-ff", _) => m.fast_forward = Some(FastForward::Never),
            ("--ff-only", _) => m.fast_forward = Some(FastForward::Only),
            ("--commit", _) => {
                m.commit = true;
                explicit_commit = true;
            }
            ("--no-commit", _) => {
                m.commit = false;
                explicit_commit = false;
            }
            ("--rerere-autoupdate", _) => m.rerere = Some(true),
            ("--no-rerere-autoupdate", _) => m.rerere = Some(false),
            ("--autostash", _) => m.autostash = Some(true),
            ("--no-autostash", _) => m.autostash = Some(false),
            ("--squash", _) => m.squash = true,
            ("--no-squash", _) => m.squash = false,
            ("--signoff", _) => m.signoff = true,
            ("--no-signoff", _) => m.signoff = false,
            ("--stat" | "--summary", _) => m.stat = Some(true),
            ("-n" | "--no-stat" | "--no-summary", _) => m.stat = Some(false),
            ("-q" | "--quiet", _) => m.quiet = true,
            ("--no-quiet" | "-v" | "--verbose", _) => m.quiet = false,
            ("--allow-unrelated-histories", _) => m.allow_unrelated = true,
            ("--no-allow-unrelated-histories", _) => m.allow_unrelated = false,
            ("--no-verify", _) => m.verify = false,
            ("--verify", _) => m.verify = true,
            ("--no-edit" | "--no-gpg-sign" | "--no-progress", _) => {}
            ("--", _) => {
                m.commits.extend(rest.cloned());
                break;
            }
            (s, _) if s.starts_with('-') && s.len() > 1 => {
                return Err(unknown_option("merge", arg, MERGE_SYN));
            }
            (s, _) => m.commits.push(s.to_string()),
        }
    }
    if m.ours {
        m.fast_forward = Some(FastForward::Never);
    }
    if m.squash {
        let incompatible = if explicit_commit {
            Some("--commit")
        } else if m.fast_forward == Some(FastForward::Never) {
            Some("--no-ff")
        } else {
            None
        };
        if let Some(flag) = incompatible {
            return Err(format!("options '--squash' and '{flag}.' cannot be used together").into());
        }
        m.commit = false;
    }
    Ok(m)
}

/// Ends or concludes a merge in progress: `--abort`, `--quit`, `--continue`.
fn merge_in_progress(action: &str) -> CmdResult {
    let repo = open_here()?;
    work_tree(&repo, "merge")?;
    let merging = repo.merge_state()?.is_some();
    match action {
        "--quit" => {
            stash::finish_auto(&repo, false, false)?;
            Ok(repo.clear_merge_state()?)
        }
        "--abort" => {
            if !merging {
                return Err("There is no merge to abort (MERGE_HEAD missing).".into());
            }
            repo.abort_merge().map_err(|e| match e {
                puregit::Error::WouldOverwrite(o) => reset_refused(&o, "HEAD"),
                e => e.into(),
            })?;
            stash::finish_auto(&repo, true, false)
        }
        _ if !merging => Err("There is no merge in progress (MERGE_HEAD missing).".into()),
        _ => cmd_commit(&[]),
    }
}

/// `merge [<options>] [<commit>]`, and `--abort`, `--quit` and `--continue`.
pub(super) fn cmd_merge(args: &[String]) -> CmdResult {
    merge(args, None)
}

pub(super) fn merge(args: &[String], pull: Option<(&str, &str)>) -> CmdResult {
    if let Some(action) = args
        .iter()
        .find(|a| ["--abort", "--quit", "--continue"].contains(&&a[..]))
    {
        if args.len() > 1 {
            return Err(Fail::Usage(format!(
                "fatal: {action} expects no arguments\n\nusage: git {MERGE_SYN}"
            )));
        }
        return merge_in_progress(action);
    }
    merge_in(&open_here()?, args, pull)
}

pub(super) fn merge_in(
    repo: &Repository,
    args: &[String],
    pull: Option<(&str, &str)>,
) -> CmdResult {
    use puregit::merge::{FastForward, MergeOptions, MergeStatus};
    let mut opts = parse_merge(args)?;
    if let [name] = opts.commits.as_mut_slice() {
        let spec = if name == "-" { "@{-1}" } else { name.as_str() };
        if let Some(previous) = switch::previous(repo, spec) {
            *name = previous;
        }
    }
    if repo.work_tree().is_none() {
        return Err("this operation must be run in a work tree".into());
    }
    if repo.index()?.entries.iter().any(|e| e.stage != 0) {
        return Err(unresolved(repo, "Merging")?);
    }
    for (file, what) in [("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick")] {
        if repo.git_dir().join(file).exists() {
            let hint = match advice(repo, "resolveConflict")? {
                true => "\nPlease, commit your changes before you merge.",
                false => "",
            };
            return Err(
                format!("You have not concluded your {what} ({file} exists).{hint}").into(),
            );
        }
    }

    let config = repo.effective_config()?;
    let fast_forward = opts
        .fast_forward
        .unwrap_or_else(|| match config.get("merge", None, "ff") {
            Some("only") => FastForward::Only,
            Some(v) if is_false(v) => FastForward::Never,
            _ => FastForward::Allowed,
        });
    let head = repo.head_id().ok();
    let branch = head_branch(repo);

    if opts.commits.is_empty() {
        // Whatever the branch follows.
        let branch = branch.as_deref().ok_or("No current branch.")?;
        let upstream = upstream_ref(repo, branch).ok_or("No remote for the current branch.")?;
        opts.commits.push(upstream);
    }
    if head.is_none() {
        if opts.squash {
            return Err("Squash commit into empty head not supported yet".into());
        }
        if fast_forward == FastForward::Never {
            return Err("Non-fast-forward commit does not make sense into an empty head".into());
        }
        if opts.commits.len() > 1 {
            return Err("Can merge only exactly one commit into empty head".into());
        }
    }
    let mut ids = Vec::new();
    for name in &opts.commits {
        let not_mergeable = |before: String| {
            Fail::Code(
                1,
                format!("{before}merge: {name} - not something we can merge"),
            )
        };
        let id = resolve(repo, name).map_err(|_| not_mergeable(String::new()))?;
        ids.push(peel_to(repo, id, ObjectType::Commit).map_err(|_| {
            let found = peel_tags(repo, id)
                .ok()
                .and_then(|id| read_raw(repo, &id).ok())
                .map(|(t, _)| {
                    format!(
                        "error: {name}: expected commit type, but the object dereferences to \
                         {t} type\n"
                    )
                });
            not_mergeable(found.unwrap_or_default())
        })?);
    }
    if ids.len() > 1
        && let Some(head) = head
    {
        let mut tips = ids.clone();
        tips.push(head);
        let mut keep: std::collections::BTreeSet<_> =
            puregit::walk::independent(repo.history(), &tips)?
                .into_iter()
                .collect();
        keep.remove(&head);
        let mut selected: Vec<_> = ids
            .iter()
            .copied()
            .zip(opts.commits)
            .filter(|(id, _)| keep.remove(id))
            .collect();
        if selected.is_empty() {
            selected.push((head, "HEAD".to_owned()));
        }
        (ids, opts.commits) = selected.into_iter().unzip();
    }
    let their = ids[0];
    let multi = ids.len() > 1;
    if multi && matches!(opts.strategy.as_deref(), Some("ort" | "recursive")) {
        return Err(Fail::Code(
            2,
            format!(
                "error: Not handling anything other than two heads merge.\nMerge with strategy {} failed.",
                opts.strategy.as_deref().unwrap()
            ),
        ));
    }
    let name = opts.commits.join(" ");

    let given = match &opts.file {
        Some(file) => {
            let text = std::fs::read(file)
                .map_err(|_| Fail::Code(129, format!("error: could not read file '{file}'")))?;
            Some(clean_prepared(&text, false))
        }
        None if opts.messages.is_empty() => None,
        None => Some(clean_message(&opts.messages)),
    };
    let have_message = given.is_some();
    let mut message = match given {
        Some(m) => m,
        None => {
            let dest = match (&opts.into_name, &branch) {
                (Some(name), _) => name.clone(),
                (_, Some(b)) => b.strip_prefix("refs/heads/").unwrap_or(b).to_string(),
                _ => "HEAD".to_string(),
            };
            if let Some((_, description)) = pull {
                let mut subject = format!("Merge {description}");
                if !merges_silently_into(repo, &dest)? {
                    subject.push_str(&format!(" into {dest}"));
                }
                subject.push('\n');
                subject.into_bytes()
            } else {
                merge_message(repo, &opts.commits, &dest)?
            }
        }
    };
    let log = opts
        .log
        .unwrap_or_else(|| match config.get("merge", None, "log") {
            None => 0,
            Some(v) => v.parse().unwrap_or(if is_false(v) { 0 } else { MERGE_LOG }),
        });
    if log > 0
        && let Some(head) = &head
    {
        for (name, tip) in opts.commits.iter().zip(&ids) {
            message.extend_from_slice(&merge_log(repo, name, head, tip, log)?);
        }
    }

    // Only needed where conflicts show the ancestor.
    let ancestor = match (&head, config.get("merge", None, "conflictstyle")) {
        (Some(head), Some(style)) if style != "merge" => {
            puregit::walk::merge_base(repo.history(), head, &their)?.map(|id| abbrev(repo, &id))
        }
        _ => None,
    };
    let squash = if opts.squash {
        Some(squash_message(repo, &head.unwrap(), &ids)?)
    } else {
        None
    };
    let mut options = MergeOptions::new(name.as_bytes())
        .with_fast_forward(fast_forward)
        .with_commit(opts.commit && !message.is_empty())
        .with_allow_unrelated(opts.allow_unrelated)
        .with_explicit_message(have_message)
        .with_ancestor_name(ancestor.as_deref().map(str::as_bytes));
    options.reflog_action = pull.map(|(action, _)| action);
    let (author, committer) = match (ident(repo, "COMMITTER"), ident(repo, "AUTHOR")) {
        (Ok(committer), Ok(author)) => (author, committer),
        (Err(e), _) | (_, Err(e)) => {
            // That is no obstacle as long as no commit is to be made.
            let odb = repo.history();
            let moves_only = match &head {
                None => true,
                Some(head) => {
                    fast_forward == FastForward::Only
                        || puregit::walk::is_ancestor(odb, &their, head)?
                        || (fast_forward == FastForward::Allowed
                            && puregit::walk::is_ancestor(odb, head, &their)?)
                }
            };
            if !moves_only {
                return Err(e);
            }
            let who = repo.reflog_identity()?;
            (who.clone(), who)
        }
    };
    options.ours = opts.ours;
    options.favor = opts.favor;
    options.squash = squash.as_deref();
    if opts.signoff {
        commit::signoff(&mut message, &committer);
    }
    let mut hooks = hooks::Hooks::new(repo)?;
    hooks.set(
        "GIT_REFLOG_ACTION",
        pull.map_or_else(|| format!("merge {name}"), |(action, _)| action.to_owned()),
    );
    // With pre-commit hooks, ask the merge machinery to leave a resumable
    // merge in the index. A veto then needs no rollback or second checkout.
    let deferred = options.commit
        && (hooks.installed("prepare-commit-msg")?
            || opts.verify
                && (hooks.installed("pre-merge-commit")? || hooks.installed("commit-msg")?));
    if deferred {
        options.commit = false;
    }
    let auto = opts
        .autostash
        .unwrap_or(config.get_bool("merge", None, "autostash") == Some(true));
    let saved = if auto
        && let Some(head) = head
        && (multi || !puregit::walk::is_ancestor(repo.history(), &their, &head)?)
    {
        stash::begin_auto(repo, head, false)?
    } else {
        None
    };
    let report = if multi {
        let tips: Vec<_> = ids
            .iter()
            .zip(&opts.commits)
            .map(|(&id, n)| (id, n.as_bytes()))
            .collect();
        repo.start_octopus(&tips, author.clone(), committer.clone(), &message, &options)
    } else {
        repo.start_merge(
            &their,
            author.clone(),
            committer.clone(),
            &message,
            &options,
        )
    };
    let mut report = report;
    if let Ok(result) = &mut report
        && deferred
        && result.status == MergeStatus::Uncommitted
    {
        let mut before = hooks.clone();
        before.set("GIT_EDITOR", ":");
        before.index(&repo.git_path("index"));
        let path = repo.git_dir().join("MERGE_MSG");
        let arg = before.relative(&path).as_os_str();
        let prepare = || -> CmdResult {
            if opts.verify {
                before.check("pre-merge-commit", &[], None)?;
            }
            // Git presents the un-terminated subject to the message hooks,
            // then normalizes the edited message for the commit.
            WorkDir::open(repo.git_dir())?.write_atomic(
                b"MERGE_MSG",
                message.strip_suffix(b"\n").unwrap_or(&message),
                0o666,
            )?;
            before.check("prepare-commit-msg", &[arg, "merge".as_ref()], None)?;
            if opts.verify {
                before.check("commit-msg", &[arg], None)?;
            }
            Ok(())
        };
        let refused = "Not committing merge; use 'git commit' to complete the merge.";
        if let Err(e) = prepare() {
            return Err(match e {
                Fail::Code(..) => Fail::Code(1, refused.into()),
                other => other,
            });
        }
        let raw = WorkDir::open(repo.git_dir())?
            .read_file(b"MERGE_MSG")?
            .ok_or("missing merge message")?;
        let message = clean_prepared(&raw, false);
        if message.is_empty() || message.contains(&0) {
            return Err(Fail::Code(
                1,
                format!("error: Invalid commit message.\n{refused}"),
            ));
        }
        if repo.merge_state()?.is_none() {
            return Err("merge state removed by hook".into());
        }
        let tree = puregit::tree_builder::write_tree_from_index(repo.objects(), &repo.index()?)?;
        let id = repo.commit_snapshot(tree, head, false, &message, author, committer)?;
        result.status = MergeStatus::Merged(id);
    }
    if let Some(id) = saved {
        if matches!(
            report.as_ref().map(|r| r.status),
            Ok(MergeStatus::FastForward(_))
        ) && !opts.quiet
            && let Some(h) = head
        {
            println!("Updating {}..{}", abbrev(repo, &h), abbrev(repo, &their));
        }
        println!("Created autostash: {}", abbrev(repo, &id));
        if !matches!(
            report.as_ref().map(|r| r.status),
            Ok(MergeStatus::Conflicted | MergeStatus::Uncommitted)
        ) && repo.merge_state()?.is_none()
        {
            stash::finish_auto(repo, true, false)?;
        }
    }
    let report = match report {
        Err(puregit::Error::WouldOverwrite(o)) => {
            return Err(merge_refused(repo, &their, &o, opts.quiet)?);
        }
        other => other?,
    };

    if report.status == MergeStatus::Conflicted {
        rerere::record(repo, opts.rerere)?;
    }
    if let Some(needed) = report.rename_limit_needed {
        emit_err(
            format!(
                "warning: exhaustive rename detection was skipped due to too many files.\n\
                 warning: you may want to set your merge.renamelimit variable to at least \
                 {needed} and retry the command.\n"
            )
            .as_bytes(),
        );
    }
    let post_merge = || {
        let squash = if opts.squash { "1" } else { "0" };
        hooks.notify("post-merge", &[squash.as_ref()], None);
    };
    let mut out = Vec::new();
    for line in &report.messages {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    if multi && !report.conflicts.is_empty() {
        for conflict in &report.conflicts {
            eprintln!(
                "ERROR: content conflict in {}",
                String::from_utf8_lossy(&conflict.path)
            );
        }
        eprintln!("fatal: merge program failed");
        if report.status == MergeStatus::OctopusFailed {
            out.extend_from_slice(
                b"Automated merge did not work.\nShould not be doing an octopus.\n",
            );
            emit(&out);
            return Err(Fail::Code(2, "Merge with strategy octopus failed.".into()));
        }
    }
    const SQUASH: &[u8] = b"Squash commit -- not updating HEAD\n";
    if opts.squash
        && matches!(
            report.status,
            MergeStatus::Uncommitted | MergeStatus::Conflicted
        )
    {
        out.extend_from_slice(SQUASH);
    }
    let pending = |out: &mut Vec<u8>| {
        if saved.is_some() {
            out.extend_from_slice(b"When finished, apply stashed changes with `git stash pop`\n");
        }
    };
    let new = match report.status {
        MergeStatus::AlreadyUpToDate => {
            if !opts.quiet {
                if opts.squash {
                    println!("Already up to date. (nothing to squash)");
                } else {
                    println!("Already up to date.");
                }
            }
            return Ok(());
        }
        MergeStatus::NotFastForward => return not_fast_forward(repo),
        MergeStatus::Unrelated => return Err("refusing to merge unrelated histories".into()),
        MergeStatus::Uncommitted => {
            pending(&mut out);
            if opts.commit {
                emit(&out);
                return Err(Fail::Code(
                    1,
                    "error: Empty commit message.\n\
                     Not committing merge; use 'git commit' to complete the merge."
                        .into(),
                ));
            }
            emit(&out);
            if opts.squash {
                post_merge();
            }
            eprintln!("Automatic merge went well; stopped before committing as requested");
            return Ok(());
        }
        MergeStatus::FastForward(id) => {
            if let Some(head) = head.as_ref().filter(|_| !opts.quiet) {
                if saved.is_none() {
                    out.extend_from_slice(
                        format!("Updating {}..{}\n", abbrev(repo, head), abbrev(repo, &id))
                            .as_bytes(),
                    );
                }
                out.extend_from_slice(match have_message {
                    true => b"Fast-forward (no commit created; -m option ignored)\n",
                    false => b"Fast-forward\n",
                });
            }
            if opts.squash {
                out.extend_from_slice(SQUASH);
            }
            id
        }
        MergeStatus::Merged(id) => {
            if !opts.quiet {
                out.extend_from_slice(if opts.ours {
                    b"Merge made by the 'ours' strategy.\n"
                } else if multi {
                    b"Merge made by the 'octopus' strategy.\n"
                } else {
                    b"Merge made by the 'ort' strategy.\n"
                });
            }
            id
        }
        _ => {
            out.extend_from_slice(
                b"Automatic merge failed; fix conflicts and then commit the result.\n",
            );
            pending(&mut out);
            emit(&out);
            return Err(Fail::Code(1, String::new()));
        }
    };
    let Some(head) = head.filter(|_| !opts.quiet) else {
        emit(&out);
        post_merge();
        return Ok(());
    };
    let stat = opts.stat.unwrap_or_else(|| {
        let configured = config.get("merge", None, "stat");
        let configured = configured.or_else(|| config.get("merge", None, "diffstat"));
        configured.is_none_or(|v| !is_false(v))
    });
    if stat {
        let trees = [
            read_commit(repo, &head)?.tree,
            read_commit(repo, &new)?.tree,
        ];
        let formats = Formats {
            stat: true,
            summary: true,
            ..Formats::NONE
        };
        out.extend(tree_stat(repo, Some(&trees[0]), &trees[1], formats)?);
    }
    emit(&out);
    post_merge();
    Ok(())
}

/// What the argument `name` of a merge refers to, as git words it.
enum MergeSource<'a> {
    /// A branch, and whether some of its latest commits are left out
    /// (`branch~2`).
    Branch(&'a str, bool),
    Tag,
    Remote,
    Commit,
}

fn merge_source<'a>(repo: &Repository, name: &'a str) -> MergeSource<'a> {
    let kind = |name: &str| dwim_ref_name(repo, name);
    match kind(name) {
        Some(full) if full.starts_with("refs/heads/") => return MergeSource::Branch(name, false),
        Some(full) if full.starts_with("refs/tags/") => return MergeSource::Tag,
        Some(full) if full.starts_with("refs/remotes/") => return MergeSource::Remote,
        _ => {}
    }
    // `branch^^` and `branch~<n>` are still that branch.
    let plain = name.trim_end_matches('^');
    let (plain, early) = match name.rsplit_once('~') {
        _ if plain != name => (plain, true),
        Some((plain, n)) if n.bytes().all(|b| b.is_ascii_digit()) => {
            (plain, n.is_empty() || n.bytes().any(|b| b != b'0'))
        }
        _ => return MergeSource::Commit,
    };
    match dwim_ref_name(repo, plain) {
        Some(full) if full.starts_with("refs/heads/") => MergeSource::Branch(plain, early),
        _ => MergeSource::Commit,
    }
}

/// Group like sources in the order used by fmt-merge-msg.
fn merge_message(repo: &Repository, names: &[String], dest: &str) -> Result<Vec<u8>, Fail> {
    let mut tag_messages = Vec::new();
    let mut groups: [Vec<String>; 4] = Default::default();
    for name in names {
        match merge_source(repo, name) {
            MergeSource::Branch(name, false) => groups[0].push(format!("'{name}'")),
            MergeSource::Branch(name, true) => groups[0].push(format!("'{name}' (early part)")),
            MergeSource::Remote => groups[1].push(format!("'{name}'")),
            MergeSource::Commit => groups[3].push(format!("'{name}'")),
            MergeSource::Tag => {
                if let Some((_, id)) = dwim_ref(repo, name)
                    && let Object::Tag(tag) = repo.read_object(&id)?
                {
                    tag_messages.push(clean_prepared(&tag.message, false));
                }
                groups[2].push(format!("'{name}'"));
            }
        }
    }
    let labels = [
        ("branch", "branches"),
        ("remote-tracking branch", "remote-tracking branches"),
        ("tag", "tags"),
        ("commit", "commits"),
    ];
    let mut parts = Vec::new();
    for (group, (one, many)) in groups.iter().zip(labels) {
        if let Some((last, rest)) = group.split_last() {
            if rest.is_empty() {
                parts.push(format!("{one} {last}"));
            } else {
                parts.push(format!("{many} {} and {last}", rest.join(", ")));
            }
        }
    }
    let mut message = format!("Merge {}", parts.join(", "));
    if !merges_silently_into(repo, dest)? {
        message.push_str(&format!(" into {dest}"));
    }
    message.push('\n');
    let mut message = message.into_bytes();
    for text in tag_messages.into_iter().filter(|t| !t.is_empty()) {
        message.push(b'\n');
        message.extend_from_slice(&text);
    }
    Ok(message)
}

/// Whether merges into `dest` go without saying so: that is so for the branches
/// `merge.suppressDest` matches, or without it the usual main branches.
fn merges_silently_into(repo: &Repository, dest: &str) -> Result<bool, Fail> {
    use puregit::pathspec::Pathspec;
    let config = repo.effective_config()?;
    let set = config.get_all("merge", None, "suppressdest");
    if set.is_empty() {
        return Ok(["main", "master"].contains(&dest));
    }
    // An empty value discards those before it.
    let from = set
        .iter()
        .rposition(|v| v.is_empty())
        .map_or(0, |at| at + 1);
    Ok(set[from..].iter().any(|pattern| {
        *pattern == dest
            || (pattern.contains(['*', '?', '['])
                && Pathspec::parse(b"", [pattern.as_bytes()])
                    .is_ok_and(|p| p.matches(dest.as_bytes())))
    }))
}

/// The list of commits being merged that `--log` adds to the message: the
/// subjects of up to `limit`, newest first, merges left out.
fn merge_log(
    repo: &Repository,
    name: &str,
    head: &ObjectId,
    their: &ObjectId,
    limit: usize,
) -> Result<Vec<u8>, Fail> {
    let known: BTreeSet<ObjectId> = walk_by_date(repo, &[*head])?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let subjects: Vec<String> = walk_by_date(repo, &[*their])?
        .into_iter()
        .filter(|(id, c)| c.parents.len() < 2 && !known.contains(id))
        .map(|(_, c)| subject_of(&c.message))
        .collect();
    if subjects.is_empty() {
        return Ok(Vec::new());
    }
    let what = match merge_source(repo, name) {
        MergeSource::Branch(name, true) => format!("'{name}' (early part)"),
        MergeSource::Branch(..) | MergeSource::Remote => name.to_string(),
        MergeSource::Tag => format!("tag '{name}'"),
        MergeSource::Commit => format!("commit '{name}'"),
    };
    let mut out = format!("\n* {what}:");
    if subjects.len() > limit {
        out.push_str(&format!(" ({} commits)", subjects.len()));
    }
    out.push('\n');
    for s in subjects.iter().take(limit) {
        out.push_str(&format!("  {s}\n"));
    }
    if subjects.len() > limit {
        out.push_str("  ...\n");
    }
    Ok(out.into_bytes())
}

/// Reports a refused merge in git's words. A fast-forward fails like a checkout
/// (exit 1); a true merge fails as a failed merge strategy (exit 2).
fn merge_refused(
    repo: &Repository,
    their: &ObjectId,
    o: &Overwrites,
    quiet: bool,
) -> Result<Fail, Fail> {
    const FAILED: &str = "Merge with strategy ort failed.";
    let Ok(ours) = repo.head_id() else {
        // Into an unborn branch: git stops at the first path.
        let staged = o.local_changes.first().map(|p| {
            [
                b"error: Entry '",
                &p[..],
                b"' would be overwritten by merge. Cannot merge.\n",
            ]
            .concat()
        });
        let untracked = o.paths().next().unwrap_or_default();
        emit_err(&staged.unwrap_or_else(|| untracked_in_the_way(untracked)));
        return Ok(Fail::Fatal("read-tree failed".into()));
    };
    if !o.staged.is_empty() {
        // Before a true merge git saves the state as a stash, which it cannot
        // do with an intent-to-add entry.
        let pending = repo.index().ok().and_then(|i| {
            i.entries
                .into_iter()
                .find(|e| e.extended_flags & puregit::index::EXT_INTENT_TO_ADD != 0)
        });
        let mut msg = b"error: ".to_vec();
        if let Some(e) = pending {
            msg.extend_from_slice(b"Entry '");
            msg.extend_from_slice(&e.path);
            msg.extend_from_slice(
                b"' not uptodate. Cannot merge.\nCannot save the current worktree state\n",
            );
            emit_err(&msg);
            return Ok(Fail::Fatal("stash failed".into()));
        }
        msg.extend_from_slice(
            b"Your local changes to the following files would be overwritten by merge:\n ",
        );
        for p in &o.staged {
            msg.push(b' ');
            msg.extend_from_slice(p);
        }
        msg.push(b'\n');
        emit_err(&msg);
        return Ok(Fail::Code(2, FAILED.into()));
    }
    let report = overwrite_report(repo, o, "merge", "merge");
    if puregit::walk::is_ancestor(repo.history(), &ours, their)? {
        if !quiet {
            println!("Updating {}..{}", abbrev(repo, &ours), abbrev(repo, their));
        }
        emit_err(&report);
        return Ok(Fail::Code(1, String::new()));
    }
    emit_err(&report);
    Ok(Fail::Code(2, FAILED.into()))
}

fn squash_message(repo: &Repository, head: &ObjectId, tips: &[ObjectId]) -> Result<Vec<u8>, Fail> {
    let spec = Pathspec::default();
    let mut walk = LogWalk::new(repo, tips, &spec)?;
    let exclude = log::ancestors(repo, &[*head])?;
    walk.seen.extend(&exclude);
    walk.pending.retain(|id, _| !exclude.contains(id));
    let identities = mailmap::Identities::new(repo, true)?;
    let mut printer = CommitPrinter::new(
        repo,
        DiffOpts::porcelain(repo)?,
        Pretty::Medium,
        MergeDiff::Omit,
        Formats::NONE,
        spec,
        &identities,
    )?;
    let mut out = b"Squashed commit of the following:\n\n".to_vec();
    while let Some((id, c)) = walk.next()? {
        if c.parents.len() <= 1 {
            printer.commit(&id, c, &mut out)?;
        }
    }
    Ok(out)
}

pub(super) fn not_fast_forward(repo: &Repository) -> CmdResult {
    if advice(repo, "diverging")? {
        emit_err(
            b"hint: Diverging branches can't be fast-forwarded, you need to either:\n\
                      hint:\n\
                      hint: \tgit merge --no-ff\n\
                      hint:\n\
                      hint: or:\n\
                      hint:\n\
                      hint: \tgit rebase\n\
                      hint:\n\
                      hint: Disable this message with \"git config set advice.diverging false\"\n",
        );
    }
    Err("Not possible to fast-forward, aborting.".into())
}
