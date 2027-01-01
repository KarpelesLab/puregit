//! Replay a branch with the on-disk state used by Git's merge backend.
use super::*;
use puregit::diff::Favor;
use puregit::merge::{ReplayKind, ReplayOptions};
use puregit::refs::{RefChange, RefEdit};
use puregit::status::{StatusOptions, UntrackedFiles};

const SYN: &str = "[--onto <newbase>] [<upstream> [<branch>]]\n   or: git rebase (--continue | --skip | --abort | --quit)";
const DETACHED: &str = "detached HEAD";

#[derive(Default)]
struct Options {
    quiet: bool,
    force: bool,
    autostash: bool,
    keep_empty: bool,
    keep_redundant: bool,
    signoff: bool,
    favor: Option<Favor>,
}

struct Rebase<'a> {
    repo: &'a Repository,
    dir: WorkDir,
    original: ObjectId,
    branch: String,
    onto: ObjectId,
    opts: Options,
}

#[derive(Clone)]
struct Instruction {
    id: ObjectId,
    subject: String,
}

impl Instruction {
    fn render(&self) -> String {
        format!("pick {} # {}\n", self.id, self.subject)
    }
}

fn tracked(repo: &Repository) -> Result<puregit::status::StatusReport, Fail> {
    let options = StatusOptions::new()
        .with_untracked(UntrackedFiles::No)
        .with_renames(None);
    Ok(puregit::status::status_with(repo, &options)?)
}

fn require_clean(repo: &Repository) -> CmdResult {
    let report = tracked(repo)?;
    if !report.unmerged.is_empty() {
        return Err(unresolved(repo, "Rebasing")?);
    }
    let why = match (report.unstaged.is_empty(), report.staged.is_empty()) {
        (true, true) => return Ok(()),
        (true, false) => "Your index contains uncommitted changes.",
        (false, true) => "You have unstaged changes.",
        (false, false) => {
            "You have unstaged changes.\nerror: additionally, your index contains uncommitted changes."
        }
    };
    Err(Fail::Code(
        1,
        format!("error: cannot rebase: {why}\nerror: Please commit or stash them."),
    ))
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    work_tree(&repo, "rebase")?;
    let dir = WorkDir::open(repo.git_dir())?;
    let config = repo.effective_config()?;
    let mut opts = Options {
        keep_empty: true,
        autostash: config.get_bool("rebase", None, "autoStash") == Some(true),
        ..Options::default()
    };
    let mut onto = None;
    let mut names = Vec::new();
    let mut rest = args.iter().map(String::as_str);
    let usage = || usage("rebase", SYN);
    while let Some(arg) = rest.next() {
        match arg {
            "--abort" | "--quit" | "--skip" | "--continue" | "--show-current-patch"
                if args.len() == 1 =>
            {
                return Rebase::resume(&repo, dir, arg);
            }
            "--onto" => onto = Some(rest.next().ok_or_else(usage)?),
            s if s.starts_with("--onto=") => onto = Some(&s[7..]),
            "-q" | "--quiet" => opts.quiet = true,
            "-f" | "--force-rebase" | "--no-ff" => opts.force = true,
            "--autostash" => opts.autostash = true,
            "--no-autostash" => opts.autostash = false,
            "--keep-empty" => opts.keep_empty = true,
            "--no-keep-empty" => opts.keep_empty = false,
            "--empty=keep" => opts.keep_redundant = true,
            "--empty=drop" => opts.keep_redundant = false,
            "--signoff" => opts.signoff = true,
            "--no-signoff" => opts.signoff = false,
            "--merge" | "-m" | "--no-stat" | "--no-verify" => (),
            "-X" | "--strategy-option" => {
                opts.favor = Some(replay::parse_favor(rest.next().ok_or_else(usage)?)?)
            }
            s if s.starts_with("-X") => opts.favor = Some(replay::parse_favor(&s[2..])?),
            "--" => {
                names.extend(rest);
                break;
            }
            s if s.starts_with('-') => return Err(usage()),
            s => names.push(s),
        }
    }
    if names.len() > 2 {
        return Err(usage());
    }
    for name in ["rebase-merge", "rebase-apply"] {
        if dir.kind(name.as_bytes())?.is_some() {
            return Err(format!(
                "It seems that there is already a {name} directory, and
I wonder if you are in the middle of another rebase.  If that is the
case, please try
\tgit rebase (--continue | --abort | --skip)
If that is not the case, please
\trm -fr \".git/{name}\"
and run me again.  I am stopping in case you still have something
valuable there.\n"
            )
            .into());
        }
    }
    for name in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "sequencer",
        "MERGE_AUTOSTASH",
    ] {
        if dir.kind(name.as_bytes())?.is_some() {
            return Err("finish the operation in progress before rebasing".into());
        }
    }
    let head = repo.head_id()?;
    let (branch, original) = if let Some(target) = names.get(1) {
        let full = format!("refs/heads/{target}");
        if let Ok(id) = repo.refs().resolve(&full) {
            if let Some(user) = repo.branch_used_elsewhere(&full)? {
                return Err(format!(
                    "'{target}' is already used by worktree at '{}'",
                    worktree_name(&user)
                )
                .into());
            }
            (full, id)
        } else {
            (
                DETACHED.to_string(),
                resolve_commit(&repo, target)
                    .map_err(|_| format!("no such branch/commit '{target}'"))?,
            )
        }
    } else {
        (head_branch(&repo).unwrap_or_else(|| DETACHED.into()), head)
    };
    let upstream = match names.first() {
        Some(name) => name.to_string(),
        None => upstream_ref(&repo, &branch).ok_or_else(|| {
            let name = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
            println!(
                "There is no tracking information for the current branch.
Please specify which branch you want to rebase against.
See git-rebase(1) for details.

    git rebase '<branch>'

If you wish to set tracking information for this branch you can do so with:

    git branch --set-upstream-to=<remote>/<branch> {name}\n"
            );
            Fail::Code(1, String::new())
        })?,
    };
    let base =
        resolve_commit(&repo, &upstream).map_err(|_| format!("invalid upstream '{upstream}'"))?;
    let name = onto.unwrap_or(&upstream);
    let onto = resolve_commit(&repo, name)
        .map_err(|_| format!("Does not point to a valid commit '{name}'"))?;
    let commits = log::range_commits(&repo, original, &[base])?;
    let linear = commits.iter().all(|(_, c)| c.parents.len() <= 1);
    let current = onto == base
        && linear
        && (base == original
            || commits
                .first()
                .is_some_and(|(_, c)| c.parents.first() == Some(&base)));
    let mut todo = Vec::new();
    for (id, c) in commits {
        if c.parents.len() > 1 {
            continue;
        }
        if !opts.keep_empty
            && let Some(p) = c.parents.first()
            && read_commit(&repo, p)?.tree == c.tree
        {
            continue;
        }
        todo.push(Instruction {
            id,
            subject: subject_of(&c.message),
        });
    }
    let rb = Rebase {
        repo: &repo,
        dir,
        original,
        branch,
        onto,
        opts,
    };
    if !rb.opts.autostash {
        require_clean(&repo)?;
    }
    rb.dir
        .root()
        .create_dir(b"rebase-merge".as_slice(), 0o777)
        .map_err(|e| e.to_string())?;
    let result = rb.start(head, name, current, &todo);
    if result.is_err() && rb.read("head-name")?.is_none() {
        rb.cleanup(true)?;
    }
    result
}

impl<'a> Rebase<'a> {
    fn write(&self, name: &str, data: impl AsRef<[u8]>) -> CmdResult {
        Ok(self.dir.write_atomic(
            format!("rebase-merge/{name}").as_bytes(),
            data.as_ref(),
            0o666,
        )?)
    }

    fn read(&self, name: &str) -> Result<Option<Vec<u8>>, Fail> {
        Ok(self
            .dir
            .read_file(format!("rebase-merge/{name}").as_bytes())?)
    }

    fn remove(&self, name: &str) -> CmdResult {
        self.dir
            .remove_file(format!("rebase-merge/{name}").as_bytes())?;
        Ok(())
    }

    fn cleanup(&self, apply: bool) -> CmdResult {
        stash::finish_auto(self.repo, apply, true)?;
        self.dir.remove_dir_all(b"rebase-merge")?;
        Ok(())
    }

    fn start(&self, head: ObjectId, name: &str, current: bool, todo: &[Instruction]) -> CmdResult {
        let repo = self.repo;
        if self.opts.autostash
            && let Some(id) = stash::begin_auto(repo, head, true)?
        {
            println!("Created autostash: {}", abbrev(repo, &id));
        }
        if current {
            if !self.opts.quiet {
                let what = self
                    .branch
                    .strip_prefix("refs/heads/")
                    .map_or_else(|| "HEAD".into(), |s| format!("Current branch {s}"));
                let end = if self.opts.force {
                    ", rebase forced."
                } else {
                    "."
                };
                println!("{what} is up to date{end}");
            }
            if !self.opts.force {
                if head_branch(repo).as_deref() != Some(&self.branch) && self.branch != DETACHED {
                    switch_branch(
                        repo,
                        self.branch.trim_start_matches("refs/heads/"),
                        SwitchOpts {
                            quiet: true,
                            mode: CheckoutMode::Safe,
                            ignore_worktrees: false,
                        },
                    )?;
                }
                return self.cleanup(true);
            }
        }
        let lines: String = todo.iter().map(Instruction::render).collect();
        self.write("git-rebase-todo.backup", &lines)?;
        self.write("git-rebase-todo", &lines)?;
        self.write("end", format!("{}\n", todo.len()))?;
        self.write("onto", format!("{}\n", self.onto))?;
        self.write("orig-head", format!("{}\n", self.original))?;
        self.write("interactive", "")?;
        self.write("no-reschedule-failed-exec", "")?;
        self.write(
            if self.opts.keep_redundant {
                "keep_redundant_commits"
            } else {
                "drop_redundant_commits"
            },
            "",
        )?;
        if self.opts.quiet {
            self.write("quiet", "")?;
        }
        if self.opts.signoff {
            self.write("signoff", "")?;
        }
        if let Some(favor) = self.opts.favor {
            self.write(
                "strategy_opts",
                if favor == Favor::Ours {
                    " 'ours'\n"
                } else {
                    " 'theirs'\n"
                },
            )?;
        }
        let lock = repo.lock_index()?;
        let plan = plan_switch(repo, &self.onto, CheckoutMode::Safe)?;
        let mut checks = vec![RefEdit {
            name: "HEAD".into(),
            expected: Expected::Value(repo.head()?),
            change: RefChange::Set(Reference::Direct(self.onto)),
        }];
        if self.branch != DETACHED {
            checks.push(RefEdit {
                name: self.branch.clone(),
                expected: self.original.into(),
                change: RefChange::Verify,
            });
        }
        let transaction = repo.refs().prepare(&checks)?;
        if repo.head_id()? != head {
            return Err("HEAD changed while preparing rebase".into());
        }
        self.dir.write_atomic(
            b"ORIG_HEAD",
            format!("{}\n", self.original).as_bytes(),
            0o666,
        )?;
        self.write("head-name", format!("{}\n", self.branch))?;
        lock.apply_switch(plan)?;
        transaction.commit()?;
        repo.write_reflog(
            "HEAD",
            &head,
            &self.onto,
            &format!("rebase (start): checkout {name}"),
        );
        self.sequence(todo, 0)
    }

    fn resume(repo: &'a Repository, dir: WorkDir, action: &str) -> CmdResult {
        if dir.kind(b"rebase-merge")? != Some(FileType::Directory) {
            return Err("no rebase in progress".into());
        }
        if action == "--quit" {
            stash::finish_auto(repo, false, true)?;
            dir.remove_dir_all(b"rebase-merge")?;
            return Ok(());
        }
        let read = |name: &str| -> Result<Option<String>, Fail> {
            Ok(dir
                .read_file(format!("rebase-merge/{name}").as_bytes())?
                .map(|d| lossy(&d).into_owned()))
        };
        let required = |name: &str| {
            read(name)?.ok_or_else(|| Fail::Fatal(format!("missing rebase state '{name}'")))
        };
        let branch = required("head-name")?.trim().to_string();
        if branch != DETACHED
            && !(branch.starts_with("refs/heads/") && puregit::refs::is_valid_ref_name(&branch))
        {
            return Err("invalid rebase head-name".into());
        }
        let original = ObjectId::from_hex(repo.algo(), required("orig-head")?.trim())?;
        let onto = ObjectId::from_hex(repo.algo(), required("onto")?.trim())?;
        let opts = Options {
            quiet: read("quiet")?.is_some(),
            signoff: read("signoff")?.is_some(),
            keep_redundant: read("keep_redundant_commits")?.is_some(),
            favor: read("strategy_opts")?
                .map(|s| replay::parse_favor(s.trim().trim_matches('\'')))
                .transpose()?,
            ..Options::default()
        };
        let rb = Self {
            repo,
            dir,
            branch,
            original,
            onto,
            opts,
        };
        let head = repo.head_id()?;
        if head_branch(repo).is_some() {
            return Err("HEAD is no longer detached, refusing to continue the rebase".into());
        }
        if action == "--abort" {
            return rb.finish(true);
        }
        if action == "--show-current-patch" {
            return cmd_show(&["REBASE_HEAD".into()]);
        }
        let mut todo = Vec::new();
        let data = rb
            .read("git-rebase-todo")?
            .ok_or("missing git-rebase-todo")?;
        for line in lossy(&data)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            let mut parts = line.split_ascii_whitespace();
            let Some("pick" | "p") = parts.next() else {
                return Err(format!("unsupported rebase command: {line}").into());
            };
            let id = resolve_commit(repo, parts.next().ok_or("missing commit")?)?;
            todo.push(Instruction {
                id,
                subject: subject_of(&read_commit(repo, &id)?.message),
            });
        }
        let done = rb.read("done")?.unwrap_or_default();
        let count = lossy(&done)
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .count();
        if action == "--skip" {
            repo.restore_replay_index(&read_commit(repo, &head)?.tree)?;
        } else {
            rb.continue_commit(head)?;
        }
        rb.clear_step()?;
        rb.sequence(&todo, count)
    }

    fn continue_commit(&self, head: ObjectId) -> CmdResult {
        let repo = self.repo;
        let report = tracked(repo)?;
        if !report.unmerged.is_empty() || !report.unstaged.is_empty() {
            for path in &report.unmerged {
                println!("{}: needs merge", lossy(&path.path));
            }
            println!(
                "You must edit all merge conflicts and then\nmark them as resolved using git add"
            );
            return Err(Fail::Code(1, String::new()));
        }
        if !report.staged.is_empty() {
            let id = self.read("stopped-sha")?.ok_or("missing stopped-sha")?;
            let id = ObjectId::from_hex(repo.algo(), lossy(&id).trim())?;
            let original = read_commit(repo, &id)?;
            let bytes = self.read("message")?.ok_or("missing commit message")?;
            let message = self.edit_message(&bytes)?;
            let tree =
                puregit::tree_builder::write_tree_from_index(repo.objects(), &repo.index()?)?;
            self.publish(head, tree, original.author, message, "continue", true)?;
        }
        Ok(())
    }

    fn edit_message(&self, bytes: &[u8]) -> Result<Vec<u8>, Fail> {
        self.dir.write_atomic(b"COMMIT_EDITMSG", bytes, 0o666)?;
        editor::run(Some(self.repo), &self.repo.git_path("COMMIT_EDITMSG"))?;
        let data = self
            .dir
            .read_file(b"COMMIT_EDITMSG")?
            .ok_or("missing commit message")?;
        let message = clean_prepared(&data, true);
        if message.is_empty() {
            return Err(Fail::Code(
                1,
                "Aborting commit due to empty commit message.".into(),
            ));
        }
        Ok(message)
    }

    fn clear_step(&self) -> CmdResult {
        self.repo.clear_merge_state()?;
        self.dir.remove_file(b"REBASE_HEAD")?;
        for name in ["stopped-sha", "message", "author-script", "patch", "amend"] {
            self.remove(name)?;
        }
        Ok(())
    }

    fn sequence(&self, todo: &[Instruction], done: usize) -> CmdResult {
        let mut pending = String::new();
        let offsets: Vec<_> = todo
            .iter()
            .map(|item| {
                pending.push_str(&item.render());
                pending.len()
            })
            .collect();
        let mut past = self.read("done")?.unwrap_or_default();
        for (i, item) in todo.iter().enumerate() {
            let count = done + i + 1;
            let end = done + todo.len();
            if !self.opts.quiet {
                eprint!("Rebasing ({count}/{end})\r");
            }
            self.write("msgnum", format!("{count}\n"))?;
            let step = self.step(item)?;
            past.extend_from_slice(item.render().as_bytes());
            self.write("done", &past)?;
            self.write("git-rebase-todo", &pending[offsets[i]..])?;
            if !step {
                return Err(Fail::Code(1, String::new()));
            }
        }
        self.finish(false)
    }

    fn step(&self, item: &Instruction) -> Result<bool, Fail> {
        let repo = self.repo;
        let id = item.id;
        let mut c = read_commit(repo, &id)?;
        let subject = &item.subject;
        let short = abbrev(repo, &id);
        let label = format!("{short} ({subject})");
        let mut options = ReplayOptions::new(ReplayKind::Pick, label.as_bytes());
        options.sequenced = true;
        options.favor = self.opts.favor;
        if self.opts.signoff {
            commit::signoff(&mut c.message, &repo.identity(Role::Committer)?.signature);
        }
        let step = repo.stage_replay(&id, &c.message, &options)?;
        if !step.merged.conflicts.is_empty() {
            let msg = self
                .dir
                .read_file(b"MERGE_MSG")?
                .ok_or("missing merge message")?;
            self.write("message", &msg)?;
            self.write("stopped-sha", format!("{id}\n"))?;
            self.dir
                .write_atomic(b"REBASE_HEAD", format!("{id}\n").as_bytes(), 0o666)?;
            self.write_author(&c.author)?;
            let patch = self.patch(&c)?;
            self.write("patch", patch)?;
            for line in step.merged.messages {
                emit(&line);
                emit(b"\n");
            }
            eprintln!("error: could not apply {short}... {subject}");
            if advice(repo, "mergeConflict")? {
                eprintln!(
                    r#"hint: Resolve all conflicts manually, mark them as resolved with
hint: "git add/rm <conflicted_files>", then run "git rebase --continue".
hint: You can instead skip this commit: run "git rebase --skip".
hint: To abort and get back to the state before "git rebase", run "git rebase --abort".
hint: Disable this message with "git config set advice.mergeConflict false""#
                );
            }
            eprintln!("Could not apply {short}... # {subject}");
            return Ok(false);
        }
        if step.merged.tree == step.before && !step.originally_empty && !self.opts.keep_redundant {
            eprintln!("dropping {id} {subject} -- patch contents already upstream");
        } else {
            let head = step.head.ok_or("missing HEAD")?;
            self.publish(head, step.merged.tree, c.author, c.message, "pick", false)?;
        }
        self.clear_step()?;
        Ok(true)
    }

    fn patch(&self, c: &Commit) -> Result<Vec<u8>, Fail> {
        let repo = self.repo;
        let differ = Differ::new(repo, DiffOpts::porcelain(repo)?);
        let parent = c
            .parents
            .first()
            .map(|p| read_commit(repo, p).map(|c| c.tree))
            .transpose()?;
        let changes = differ.trees(parent, Some(c.tree), &Pathspec::default())?;
        let mut out = Vec::new();
        differ.print(
            &changes,
            Formats {
                patch: true,
                ..Formats::NONE
            },
            &mut out,
        )?;
        Ok(out)
    }

    fn write_author(&self, author: &Signature) -> CmdResult {
        let mut data = Vec::new();
        let date = format!("@{} {}", author.time, lossy(&author.tz));
        for (key, value) in [
            ("NAME", &author.name[..]),
            ("EMAIL", &author.email[..]),
            ("DATE", date.as_bytes()),
        ] {
            write!(data, "GIT_AUTHOR_{key}='")?;
            for &b in value {
                if b == b'\'' {
                    data.extend_from_slice(b"'\\''");
                } else {
                    data.push(b);
                }
            }
            data.extend_from_slice(b"'\n");
        }
        self.write("author-script", data)
    }

    fn publish(
        &self,
        head: ObjectId,
        tree: ObjectId,
        author: Signature,
        message: Vec<u8>,
        action: &str,
        show: bool,
    ) -> CmdResult {
        let repo = self.repo;
        let committer = repo.identity(Role::Committer)?;
        let c = Commit {
            tree,
            author,
            committer: committer.signature.clone(),
            parents: vec![head],
            extra_headers: Vec::new(),
            message,
        };
        let id = repo.objects().write(ObjectType::Commit, &c.serialize())?;
        repo.refs()
            .update_if("HEAD", &Reference::Direct(id), &head.into())?;
        repo.write_reflog(
            "HEAD",
            &head,
            &id,
            &format!("rebase ({action}): {}", subject_of(&c.message)),
        );
        if show && !self.opts.quiet {
            let who = commit::identity_notes(repo, &c.author, &committer, false)?;
            let parent_tree = read_commit(repo, &head)?.tree;
            commit::summary(
                repo,
                &id,
                Some(&parent_tree),
                &tree,
                &c.message,
                &who,
                false,
            )?;
        }
        Ok(())
    }

    fn finish(&self, abort: bool) -> CmdResult {
        let repo = self.repo;
        let head = repo.head_id()?;
        let branch = &self.branch;
        let attached = branch != DETACHED;
        let target = if abort { self.original } else { head };
        if abort || attached {
            let reference = if attached {
                Reference::Symbolic(branch.clone())
            } else {
                Reference::Direct(target)
            };
            let tx = repo.refs().prepare(&[RefEdit {
                name: "HEAD".into(),
                expected: head.into(),
                change: RefChange::Set(reference),
            }])?;
            let action = if abort { "abort" } else { "finish" };
            if abort {
                if attached && repo.refs().resolve(branch)? != self.original {
                    return Err("original branch changed during rebase".into());
                }
                repo.restore_replay_index(&read_commit(repo, &target)?.tree)?;
                self.clear_step()?;
            } else {
                repo.refs()
                    .update_if(branch, &Reference::Direct(head), &self.original.into())?;
                if head != self.original {
                    repo.write_reflog(
                        branch,
                        &self.original,
                        &head,
                        &format!("rebase (finish): {branch} onto {}", self.onto),
                    );
                }
            }
            tx.commit()?;
            let label = if attached {
                branch.clone()
            } else {
                target.to_hex()
            };
            repo.write_reflog(
                "HEAD",
                &head,
                &target,
                &format!("rebase ({action}): returning to {label}"),
            );
        }
        self.cleanup(true)?;
        if !abort && !self.opts.quiet {
            eprintln!("Successfully rebased and updated {branch}.");
        }
        Ok(())
    }
}
