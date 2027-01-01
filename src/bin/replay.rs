//! Git's on-disk sequencer for cherry-pick and revert.
use super::*;
use puregit::diff::Favor;
use puregit::merge::{ReplayKind, ReplayOptions};
use puregit::repository::ResetMode;
use std::io::BufRead;

#[derive(Default)]
struct Options {
    no_commit: bool,
    rerere: Option<bool>,
    mainline: Option<usize>,
    signoff: bool,
    origin: bool,
    edit: Option<bool>,
    ff: bool,
    allow_empty: bool,
    empty_message: bool,
    keep: bool,
    drop: bool,
    favor: Option<Favor>,
}

fn failure(kind: ReplayKind, why: &str) -> Fail {
    Fail::Code(
        128,
        format!("error: {why}\nfatal: {} failed", kind.command()),
    )
}

fn parse_parent(s: &str) -> Result<usize, Fail> {
    s.parse().ok().filter(|&n| n > 0).ok_or_else(|| {
        Fail::Usage("error: option `mainline' expects a number greater than zero".into())
    })
}

pub(super) fn parse_favor(s: &str) -> Result<Favor, Fail> {
    match s {
        "ours" => Ok(Favor::Ours),
        "theirs" => Ok(Favor::Theirs),
        _ => Err(format!("unknown strategy option: -X{s}").into()),
    }
}

pub(super) fn run(args: &[String], kind: ReplayKind) -> CmdResult {
    const SYN: &str =
        "[<options>] <commit>...\n   or: git cherry-pick (--continue | --skip | --abort | --quit)";
    let repo = open_here()?;
    work_tree(&repo, kind.command())?;
    let dir = WorkDir::open(repo.git_dir())?;
    let mut opt = Options::default();
    let mut names = Vec::new();
    let mut rest = args.iter().map(String::as_str);
    let usage = || usage(kind.command(), SYN);
    while let Some(arg) = rest.next() {
        match arg {
            "--continue" | "--abort" | "--quit" | "--skip" if args.len() == 1 => {
                return resume(&repo, &dir, kind, arg);
            }
            "--" => {
                names.extend(rest.map(String::from));
                break;
            }
            "--stdin" => {
                for line in std::io::stdin().lock().lines() {
                    names.push(line?);
                }
            }
            "--rerere-autoupdate" => opt.rerere = Some(true),
            "--no-rerere-autoupdate" => opt.rerere = Some(false),
            "-n" | "--no-commit" => opt.no_commit = true,
            "-s" | "--signoff" => opt.signoff = true,
            "-x" if kind == ReplayKind::Pick => opt.origin = true,
            "--ff" if kind == ReplayKind::Pick => opt.ff = true,
            "--allow-empty" => opt.allow_empty = true,
            "--allow-empty-message" => opt.empty_message = true,
            "--empty=keep" | "--keep-redundant-commits" => {
                opt.keep = true;
                opt.allow_empty = true;
                opt.drop = false;
            }
            "--empty=drop" => {
                opt.drop = true;
                opt.keep = false;
            }
            "--empty=stop" => {
                opt.keep = false;
                opt.drop = false;
            }
            "-e" | "--edit" => opt.edit = Some(true),
            "--no-edit" => opt.edit = Some(false),
            "--no-gpg-sign" => {}
            "-m" | "--mainline" => {
                opt.mainline = Some(parse_parent(rest.next().ok_or_else(usage)?)?)
            }
            s if s.starts_with("-m") => opt.mainline = Some(parse_parent(&s[2..])?),
            s if s.starts_with("--mainline=") => opt.mainline = Some(parse_parent(&s[11..])?),
            "-X" | "--strategy-option" => {
                opt.favor = Some(parse_favor(rest.next().ok_or_else(usage)?)?)
            }
            s if s.starts_with("-X") => opt.favor = Some(parse_favor(&s[2..])?),
            s if s.starts_with("--strategy-option=") => opt.favor = Some(parse_favor(&s[18..])?),
            s if s.starts_with('-') => return Err(unknown_option(kind.command(), s, SYN)),
            name => names.push(name.to_owned()),
        }
    }
    if names.is_empty() {
        return Err(usage());
    }
    if opt.ff && (opt.no_commit || opt.origin || opt.signoff || opt.edit == Some(true)) {
        return Err(
            "cherry-pick: --ff is incompatible with --no-commit, -x, --signoff and --edit".into(),
        );
    }
    let todo = log::replay_order(&repo, &names, kind == ReplayKind::Pick)?;
    if todo.is_empty() {
        return Err(failure(kind, "empty commit set passed"));
    }
    if repo.index()?.entries.iter().any(|e| e.stage != 0) {
        return Err(unresolved(
            &repo,
            if kind == ReplayKind::Pick {
                "Cherry-picking"
            } else {
                "Reverting"
            },
        )?);
    }
    let sequencing = todo.len() > 1;
    if dir.kind(b"sequencer")?.is_some()
        || dir.kind(b"MERGE_HEAD")?.is_some()
        || dir.kind(b"CHERRY_PICK_HEAD")?.is_some()
        || (!opt.no_commit && dir.kind(b"REVERT_HEAD")?.is_some())
    {
        return Err(failure(
            kind,
            "a cherry-pick or revert is already in progress",
        ));
    }
    if sequencing {
        let head = repo.head_id()?;
        let tree = puregit::tree_builder::write_tree_from_index(repo.objects(), &repo.index()?)?;
        let staged = tree != read_commit(&repo, &head)?.tree;
        if staged && !opt.no_commit {
            return Err(staged_error(&repo, kind)?);
        }
        dir.root()
            .create_dir(b"sequencer".as_slice(), 0o777)
            .map_err(|e| e.to_string())?;
        dir.write_atomic(b"sequencer/head", format!("{head}\n").as_bytes(), 0o666)?;
        opt.save(&dir)?;
        if staged {
            dir.write_atomic(
                b"sequencer/start-index",
                format!("{tree}\n").as_bytes(),
                0o666,
            )?;
        }
    }
    sequence(&repo, &dir, kind, opt, &todo, sequencing)
}

impl Options {
    fn save(&self, dir: &WorkDir) -> CmdResult {
        let mut lines = Vec::new();
        if let Some(edit) = self.edit {
            lines.push(format!("\tedit = {edit}\n"));
        }
        for (name, on) in [
            ("no-commit", self.no_commit),
            ("signoff", self.signoff),
            ("allow-ff", self.ff),
            ("allow-empty", self.allow_empty),
            ("allow-empty-message", self.empty_message),
            ("keep-redundant-commits", self.keep),
            ("drop-redundant-commits", self.drop),
            ("record-origin", self.origin),
        ] {
            if on {
                lines.push(format!("\t{name} = true\n"));
            }
        }
        if let Some(auto) = self.rerere {
            lines.push(format!("\trerere-autoupdate = {auto}\n"));
        }
        if let Some(n) = self.mainline {
            lines.push(format!("\tmainline = {n}\n"));
        }
        if let Some(f) = self.favor {
            let v = if f == Favor::Ours { "ours" } else { "theirs" };
            lines.push(format!("\tstrategy-option = {v}\n"));
        }
        if !lines.is_empty() {
            dir.write_atomic(
                b"sequencer/opts",
                format!("[options]\n{}", lines.concat()).as_bytes(),
                0o666,
            )?;
        }
        Ok(())
    }

    fn load(dir: &WorkDir) -> Result<Self, Fail> {
        let data = dir.read_file(b"sequencer/opts")?.unwrap_or_default();
        let c = puregit::config::Config::parse(&lossy(&data))?;
        let flag = |name| c.get_bool("options", None, name) == Some(true);
        Ok(Self {
            no_commit: flag("no-commit"),
            rerere: c.get_bool("options", None, "rerere-autoupdate"),
            edit: c.get_bool("options", None, "edit"),
            signoff: flag("signoff"),
            ff: flag("allow-ff"),
            allow_empty: flag("allow-empty"),
            empty_message: flag("allow-empty-message"),
            keep: flag("keep-redundant-commits"),
            drop: flag("drop-redundant-commits"),
            origin: flag("record-origin"),
            mainline: c
                .get("options", None, "mainline")
                .map(parse_parent)
                .transpose()?,
            favor: c
                .get("options", None, "strategy-option")
                .map(parse_favor)
                .transpose()?,
        })
    }
}

fn action(kind: ReplayKind) -> &'static str {
    if kind == ReplayKind::Pick {
        "pick"
    } else {
        "revert"
    }
}

fn clear(dir: &WorkDir) -> CmdResult {
    for file in [
        "todo",
        "opts",
        "head",
        "abort-safety",
        "start-index",
        "step-index",
    ] {
        dir.remove_file(format!("sequencer/{file}").as_bytes())?;
    }
    dir.remove_empty_dir(b"sequencer")?;
    Ok(())
}

fn resume(repo: &Repository, dir: &WorkDir, kind: ReplayKind, operation: &str) -> CmdResult {
    let saved = dir.read_file(b"sequencer/todo")?;
    let multi = saved.is_some();
    let marker = dir.read_file(kind.marker().as_bytes())?;
    if operation == "--quit" {
        if multi {
            clear(dir)?;
        }
        if marker.is_some() {
            repo.clear_merge_state()?;
        }
        return Ok(());
    }
    let inactive = || {
        failure(
            kind,
            if operation == "--skip" {
                if kind == ReplayKind::Pick {
                    "no cherry-pick in progress"
                } else {
                    "no revert in progress"
                }
            } else {
                "no cherry-pick or revert in progress"
            },
        )
    };
    if !multi && marker.is_none() {
        return Err(inactive());
    }
    let mut todo = Vec::new();
    let opt = if let Some(bytes) = saved {
        for line in lossy(&bytes).lines() {
            let mut words = line.split_ascii_whitespace();
            if words.next() != Some(action(kind)) {
                return Err(inactive());
            }
            todo.push(resolve_commit(
                repo,
                words.next().ok_or("invalid sequencer todo")?,
            )?);
        }
        if todo.is_empty() {
            return Err(inactive());
        }
        Options::load(dir)?
    } else {
        Options::default()
    };
    let head = repo.head_id()?;
    let state_id = |name: &[u8]| -> Result<Option<ObjectId>, Fail> {
        Ok(dir
            .read_file(name)?
            .map(|data| ObjectId::from_hex(repo.algo(), lossy(&data).trim()))
            .transpose()?)
    };
    if operation == "--abort" || operation == "--skip" {
        let abort = operation == "--abort";
        if multi && state_id(b"sequencer/abort-safety")? != Some(head) {
            if !abort {
                return Err("HEAD has moved since the replay stopped".into());
            }
            eprintln!("warning: You seem to have moved HEAD. Not rewinding, check your HEAD!");
            clear(dir)?;
            repo.clear_merge_state()?;
            return Ok(());
        }
        let target = if abort && multi {
            state_id(b"sequencer/head")?.ok_or("missing sequencer head")?
        } else {
            head
        };
        let snapshot = if multi && opt.no_commit {
            state_id(if abort {
                b"sequencer/start-index"
            } else {
                b"sequencer/step-index"
            })?
        } else {
            None
        };
        if let Some(tree) = snapshot {
            repo.restore_replay_index(&tree)?;
        } else {
            repo.reset(ResetMode::Merge, &target).map_err(|e| match e {
                puregit::Error::WouldOverwrite(o) => reset_refused(&o, &target.to_hex()),
                e => e.into(),
            })?;
        }
        if abort {
            if multi {
                clear(dir)?;
            }
            return Ok(());
        }
    } else if marker.is_some() && !opt.no_commit {
        cmd_commit(&[b"--no-edit".to_vec()])?;
    } else if repo.index()?.entries.iter().any(|e| e.stage != 0) {
        return Err(unresolved(repo, "Committing")?);
    }
    if multi {
        sequence(repo, dir, kind, opt, &todo[1..], true)
    } else {
        Ok(())
    }
}

fn sequence(
    repo: &Repository,
    dir: &WorkDir,
    kind: ReplayKind,
    opt: Options,
    todo: &[ObjectId],
    multi: bool,
) -> CmdResult {
    let mut lines = Vec::new();
    let mut offsets = Vec::new();
    if multi {
        for id in todo {
            offsets.push(lines.len());
            writeln!(
                lines,
                "{} {} {}",
                action(kind),
                abbrev(repo, id),
                subject_of(&read_commit(repo, id)?.message)
            )?;
        }
    }
    for (n, id) in todo.iter().enumerate() {
        if multi {
            let head = repo.head_id()?;
            dir.write_atomic(b"sequencer/todo", &lines[offsets[n]..], 0o666)?;
            dir.write_atomic(
                b"sequencer/abort-safety",
                format!("{head}\n").as_bytes(),
                0o666,
            )?;
            if opt.no_commit {
                let before =
                    puregit::tree_builder::write_tree_from_index(repo.objects(), &repo.index()?)?;
                dir.write_atomic(
                    b"sequencer/step-index",
                    format!("{before}\n").as_bytes(),
                    0o666,
                )?;
            }
        }
        step(repo, dir, kind, &opt, id)?;
    }
    if multi {
        clear(dir)?;
    }
    Ok(())
}

fn step(
    repo: &Repository,
    dir: &WorkDir,
    kind: ReplayKind,
    opt: &Options,
    id: &ObjectId,
) -> CmdResult {
    let commit = read_commit(repo, id)?;
    let pick = kind == ReplayKind::Pick;
    let cmd = kind.command();
    if commit.parents.len() > 1 && opt.mainline.is_none() {
        return Err(failure(
            kind,
            &format!("commit {id} is a merge but no -m option was given."),
        ));
    }
    if let Some(n) = opt.mainline
        && n > commit.parents.len()
    {
        return Err(failure(
            kind,
            &format!("commit {id} does not have parent {n}"),
        ));
    }
    let subject = subject_of(&commit.message);
    let short = abbrev(repo, id);
    let label = format!("{short} ({subject})");
    let mut options = ReplayOptions::new(kind, label.as_bytes());
    options.mainline = opt.mainline;
    options.no_commit = opt.no_commit;
    options.fast_forward = opt.ff;
    options.favor = opt.favor;
    let mut msg = if pick {
        let mut text = commit.message.clone();
        if opt.origin {
            if !text.ends_with(b"\n") {
                text.push(b'\n');
            }
            text.extend_from_slice(format!("\n(cherry picked from commit {id})\n").as_bytes());
        }
        text
    } else {
        let title = if let Some(name) = subject
            .strip_prefix("Revert \"")
            .and_then(|s| s.strip_suffix('"'))
        {
            format!("Reapply \"{name}\"")
        } else {
            format!("Revert \"{subject}\"")
        };
        let mut text = format!("{title}\n\nThis reverts commit {id}");
        if let Some(n) = opt.mainline
            && commit.parents.len() > 1
        {
            text.push_str(&format!(
                ", reversing\nchanges made to {}",
                commit.parents[n - 1]
            ));
        }
        text.push_str(".\n");
        text.into_bytes()
    };
    let committer = if !opt.no_commit || opt.signoff {
        Some(repo.identity(Role::Committer)?)
    } else {
        None
    };
    if opt.signoff {
        commit::signoff(&mut msg, &committer.as_ref().unwrap().signature);
    }
    let step = match repo.stage_replay(id, &msg, &options) {
        Ok(step) => step,
        Err(puregit::Error::WouldOverwrite(o)) => {
            if !o.staged.is_empty() {
                return Err(staged_error(repo, kind)?);
            }
            emit_err(&overwrite_report(repo, &o, "merge", "merge"));
            return Err(format!("{cmd} failed").into());
        }
        Err(e) => return Err(e.into()),
    };
    if step.fast_forwarded {
        return Ok(());
    }
    for line in &step.merged.messages {
        emit(line);
        emit(b"\n");
    }
    if !step.merged.conflicts.is_empty() {
        rerere::record(repo, opt.rerere)?;
        let verb = if pick { "apply" } else { "revert" };
        let mut why = format!("error: could not {verb} {short}... {subject}");
        if advice(repo, "mergeConflict")? {
            if opt.no_commit {
                why.push_str("\nhint: after resolving the conflicts, mark the corrected paths\nhint: with 'git add <paths>' or 'git rm <paths>'");
            } else {
                why.push_str(&format!(
                    r#"
hint: After resolving the conflicts, mark them with
hint: "git add/rm <pathspec>", then run
hint: "git {cmd} --continue".
hint: You can instead skip this commit with "git {cmd} --skip".
hint: To abort and get back to the state before "git {cmd}",
hint: run "git {cmd} --abort"."#
                ));
            }
            why.push_str(
                "\nhint: Disable this message with \"git config set advice.mergeConflict false\"",
            );
        }
        return Err(Fail::Code(1, why));
    }
    if opt.no_commit {
        return Ok(());
    }
    if step.before == step.merged.tree && !(opt.keep || opt.allow_empty && step.originally_empty) {
        if !step.originally_empty && opt.drop {
            repo.clear_merge_state()?;
            return Ok(());
        }
        if !pick {
            dir.remove_file(b"REVERT_HEAD")?;
        }
        let result = cmd_commit(&[b"--no-edit".to_vec()]);
        if pick {
            emit_err(b"The previous cherry-pick is now empty, possibly due to conflict resolution.\nIf you wish to commit it anyway, use:\n\n    git commit --allow-empty\n\nOtherwise, please use 'git cherry-pick --skip'\n");
        }
        return result;
    }
    if opt.edit == Some(true) {
        dir.write_atomic(b"COMMIT_EDITMSG", &msg, 0o666)?;
        editor::run(Some(repo), &repo.git_dir().join("COMMIT_EDITMSG"))?;
        msg = clean_prepared(
            &dir.read_file(b"COMMIT_EDITMSG")?
                .ok_or("missing commit message")?,
            true,
        );
    }
    if msg.is_empty() && !opt.empty_message {
        return Err(Fail::Code(
            1,
            "Aborting commit due to empty commit message.".into(),
        ));
    }
    let author = if pick {
        commit.author
    } else {
        ident(repo, "AUTHOR")?
    };
    let committer = committer.unwrap();
    let who = commit::identity_notes(repo, &author, &committer, true)?;
    let new = repo.commit_replay(kind, &step, &msg, author, committer.signature)?;
    commit::summary(
        repo,
        &new,
        step.head.as_ref().map(|_| &step.before),
        &step.merged.tree,
        &msg,
        &who,
        false,
    )
}

fn staged_error(repo: &Repository, kind: ReplayKind) -> Result<Fail, Fail> {
    let mut why = format!(
        "your local changes would be overwritten by {}.",
        kind.command()
    );
    if advice(repo, "commitBeforeMerge")? {
        why.push_str("\nhint: commit your changes or stash them to proceed.");
    }
    Ok(failure(kind, &why))
}
