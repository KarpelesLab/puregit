//! Replay a branch with the on-disk state used by Git's merge backend.
use super::*;
mod exec;
mod merges;
mod refs;
mod rewrites;
mod todo;
use puregit::diff::Favor;
use puregit::merge::{ReplayKind, ReplayOptions};
use puregit::refs::{RefChange, RefEdit};
use puregit::status::{StatusOptions, UntrackedFiles};
use rewrites::Rewrites;
use todo::{Action, Instruction};

const SYN: &str = "[--onto <newbase>] [<upstream> [<branch>]]\n   or: git rebase (--continue | --skip | --abort | --quit)";
const DETACHED: &str = "detached HEAD";

#[derive(Default)]
struct Options {
    quiet: bool,
    interactive: bool,
    rerere: Option<bool>,
    reschedule: bool,
    autosquash: Option<bool>,
    force: bool,
    autostash: bool,
    reflog_action: Option<String>,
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

#[derive(PartialEq, Eq)]
enum Progress {
    Next,
    Stop,
    Conflict,
}

fn tracked(repo: &Repository) -> Result<puregit::status::StatusReport, Fail> {
    let options = StatusOptions::new()
        .with_untracked(UntrackedFiles::No)
        .with_renames(None);
    Ok(puregit::status::status_with(repo, &options)?)
}

pub(super) fn require_clean(repo: &Repository, pull: bool) -> CmdResult {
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
    let operation = if pull { "pull with rebase" } else { "rebase" };
    Err(Fail::Code(
        if pull { 128 } else { 1 },
        format!("error: cannot {operation}: {why}\nerror: Please commit or stash them."),
    ))
}

pub(super) fn run(args: &[String]) -> CmdResult {
    rebase(args, None)
}

pub(super) fn rebase(args: &[String], reflog_action: Option<String>) -> CmdResult {
    rebase_in(&open_here()?, args, reflog_action)
}

pub(super) fn rebase_in(
    repo: &Repository,
    args: &[String],
    reflog_action: Option<String>,
) -> CmdResult {
    work_tree(repo, "rebase")?;
    let dir = WorkDir::open(repo.git_dir())?;
    let config = repo.effective_config()?;
    let mut opts = Options {
        keep_empty: true,
        reschedule: config.get_bool("rebase", None, "rescheduleFailedExec") == Some(true),
        reflog_action,
        autostash: config.get_bool("rebase", None, "autoStash") == Some(true),
        ..Options::default()
    };
    let mut update_refs = config.get_bool("rebase", None, "updateRefs") == Some(true);
    let mut preserve = match config.get("rebase", None, "rebaseMerges") {
        Some("rebase-cousins") => Some(merges::Mode::Cousins),
        Some("no-rebase-cousins") => Some(merges::Mode::Preserve),
        _ => config
            .get_bool("rebase", None, "rebaseMerges")
            .unwrap_or(false)
            .then_some(merges::Mode::Preserve),
    };
    let mut commands = Vec::new();
    let mut onto = None;
    let mut reapply = false;
    let mut verify = true;
    let mut names = Vec::new();
    let mut rest = args.iter().map(String::as_str);
    let usage = || usage("rebase", SYN);
    while let Some(arg) = rest.next() {
        match arg {
            "--abort"
            | "--quit"
            | "--skip"
            | "--continue"
            | "--show-current-patch"
            | "--edit-todo"
                if args.len() == 1 =>
            {
                return Rebase::resume(repo, dir, arg);
            }
            "--onto" => onto = Some(rest.next().ok_or_else(usage)?),
            s if s.starts_with("--onto=") => onto = Some(&s[7..]),
            "-i" | "--interactive" => opts.interactive = true,
            "--exec" | "-x" => commands.push(rest.next().ok_or_else(usage)?.to_owned()),
            s if s.starts_with("--exec=") => commands.push(s[7..].to_owned()),
            s if s.starts_with("-x") => commands.push(s[2..].to_owned()),
            "-r" | "--rebase-merges" => preserve = Some(merges::Mode::Preserve),
            "-ir" | "-ri" => {
                opts.interactive = true;
                preserve = Some(merges::Mode::Preserve);
            }
            "--no-rebase-merges" => preserve = None,
            s if s.starts_with("--rebase-merges=") => preserve = Some(merges::mode(&s[16..])?),
            "--update-refs" => update_refs = true,
            "--no-update-refs" => update_refs = false,
            "--reschedule-failed-exec" => opts.reschedule = true,
            "--no-reschedule-failed-exec" => opts.reschedule = false,
            "--reapply-cherry-picks" => reapply = true,
            "--no-reapply-cherry-picks" => reapply = false,
            "--autosquash" => opts.autosquash = Some(true),
            "--no-autosquash" => opts.autosquash = Some(false),
            "-q" | "--quiet" => opts.quiet = true,
            "-f" | "--force-rebase" | "--no-ff" => opts.force = true,
            "--rerere-autoupdate" => opts.rerere = Some(true),
            "--no-rerere-autoupdate" => opts.rerere = Some(false),
            "--autostash" => opts.autostash = true,
            "--no-autostash" => opts.autostash = false,
            "--keep-empty" => opts.keep_empty = true,
            "--no-keep-empty" => opts.keep_empty = false,
            "--empty=keep" => opts.keep_redundant = true,
            "--empty=drop" => opts.keep_redundant = false,
            "--signoff" => opts.signoff = true,
            "--no-signoff" => opts.signoff = false,
            "--merge" | "-m" | "--no-stat" => (),
            "--no-verify" => verify = false,
            "--verify" => verify = true,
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
                resolve_commit(repo, target)
                    .map_err(|_| format!("no such branch/commit '{target}'"))?,
            )
        }
    } else {
        (head_branch(repo).unwrap_or_else(|| DETACHED.into()), head)
    };
    let upstream = match names.first() {
        Some(name) => name.to_string(),
        None => upstream_ref(repo, &branch).ok_or_else(|| {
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
        resolve_commit(repo, &upstream).map_err(|_| format!("invalid upstream '{upstream}'"))?;
    let name = onto.unwrap_or(&upstream);
    let onto = resolve_commit(repo, name)
        .map_err(|_| format!("Does not point to a valid commit '{name}'"))?;
    let commits = log::range_commits(repo, original, &[base])?;
    let linear = commits.iter().all(|(_, c)| c.parents.len() <= 1);
    let autosquash = opts.autosquash.unwrap_or_else(|| {
        opts.interactive && config.get_bool("rebase", None, "autosquash") == Some(true)
    });
    let current = commands.is_empty()
        && !opts.interactive
        && !autosquash
        && onto == base
        && linear
        && (base == original
            || commits
                .first()
                .is_some_and(|(_, c)| c.parents.first() == Some(&base)));
    let skipped = if reapply || current {
        BTreeSet::new()
    } else {
        cherry::upstream_matches(repo, base, original, &commits)?
    };
    let trees: BTreeMap<_, _> = commits.iter().map(|(id, c)| (*id, c.tree)).collect();
    let mut warned = false;
    let mut todo = Vec::new();
    for &(id, ref c) in &commits {
        if c.parents.len() > 1 {
            if preserve.is_some() {
                todo.push(Instruction {
                    action: Action::Merge,
                    id,
                    subject: subject_of(&c.message),
                    empty: false,
                });
            }
            continue;
        }
        let empty = if let Some(p) = c.parents.first() {
            let parent = match trees.get(p) {
                Some(tree) => *tree,
                None => read_commit(repo, p)?.tree,
            };
            parent == c.tree
        } else {
            c.tree == puregit::hash::hash_object(repo.algo(), ObjectType::Tree, b"")
        };
        if empty {
            if !opts.keep_empty {
                continue;
            }
        } else if skipped.contains(&id) {
            warned = true;
            if !opts.quiet {
                eprintln!(
                    "warning: skipped previously applied commit {}",
                    abbrev(repo, &id)
                );
            }
            continue;
        }
        todo.push(Instruction {
            action: Action::Pick,
            empty,
            id,
            subject: subject_of(&c.message),
        });
    }
    if warned && advice(repo, "skippedCherryPicks")? {
        eprintln!("hint: use --reapply-cherry-picks to include skipped commits");
        eprintln!(
            "hint: Disable this message with \"git config set advice.skippedCherryPicks false\""
        );
    }
    if let Some(mode) = preserve {
        merges::layout(repo, &mut todo, &commits, base, original, mode)?;
    }
    if autosquash {
        todo::autosquash(&mut todo);
    }
    exec::insert(&mut todo, commands, ObjectId::zero(repo.algo()))?;
    if update_refs {
        refs::insert(repo, &branch, &mut todo)?;
    }
    let rb = Rebase {
        repo,
        dir,
        original,
        branch,
        onto,
        opts,
    };
    if !rb.opts.autostash {
        require_clean(repo, false)?;
    }
    if verify && (!current || rb.opts.force) {
        let mut args = vec![std::ffi::OsStr::new(&upstream)];
        if let Some(branch) = names.get(1) {
            args.push(branch.as_ref());
        }
        hooks::Hooks::new(repo)?
            .check("pre-rebase", &args, None)
            .map_err(|e| match e {
                Fail::Code(..) => {
                    Fail::Code(1, "error: The pre-rebase hook refused to rebase.".into())
                }
                other => other,
            })?;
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
    fn action(&self) -> &str {
        self.opts.reflog_action.as_deref().unwrap_or("rebase")
    }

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
        refs::cleanup(self.repo, &self.dir)?;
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
        let edited;
        let todo = if self.opts.interactive {
            edited = self.edit_todo(todo, true)?;
            &edited[..]
        } else {
            todo
        };
        self.prepare_updates(todo)?;
        // Reuse the longest unmodified prefix as a single checkout.
        let mut start = self.onto;
        let mut skipped = 0;
        if !self.opts.force && !self.opts.signoff {
            for item in todo {
                match item.action {
                    Action::Noop | Action::Drop => (),
                    Action::Pick
                        if read_commit(repo, &item.id)?.parents.first() == Some(&start) =>
                    {
                        start = item.id
                    }
                    _ => break,
                }
                skipped += 1;
            }
        }
        if skipped > 0 {
            self.write(
                "done",
                todo[..skipped]
                    .iter()
                    .map(Instruction::render)
                    .collect::<String>(),
            )?;
        }
        self.write(
            "git-rebase-todo",
            todo[skipped..]
                .iter()
                .map(Instruction::render)
                .collect::<String>(),
        )?;
        self.write("end", format!("{}\n", todo.len()))?;
        self.write("onto", format!("{}\n", self.onto))?;
        self.write("orig-head", format!("{}\n", self.original))?;
        self.write("interactive", "")?;
        self.write(
            if self.opts.reschedule {
                "reschedule-failed-exec"
            } else {
                "no-reschedule-failed-exec"
            },
            "",
        )?;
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
        if let Some(auto) = self.opts.rerere {
            self.write(
                "allow_rerere_autoupdate",
                if auto {
                    "--rerere-autoupdate\n"
                } else {
                    "--no-rerere-autoupdate\n"
                },
            )?;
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
        let plan = plan_switch(repo, &start, CheckoutMode::Safe)?;
        let mut checks = vec![RefEdit {
            name: "HEAD".into(),
            expected: Expected::Value(repo.head()?),
            change: RefChange::Set(Reference::Direct(start)),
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
            &start,
            &format!("{} (start): checkout {name}", self.action()),
        );
        self.sequence(&todo[skipped..], skipped)
    }

    fn resume(repo: &'a Repository, dir: WorkDir, action: &str) -> CmdResult {
        if dir.kind(b"rebase-merge")? != Some(FileType::Directory) {
            return Err("no rebase in progress".into());
        }
        if action == "--quit" {
            refs::cleanup(repo, &dir)?;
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
            rerere: read("allow_rerere_autoupdate")?.map(|s| s.trim() == "--rerere-autoupdate"),
            reschedule: read("reschedule-failed-exec")?.is_some(),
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
        let data = rb
            .read("git-rebase-todo")?
            .ok_or("missing git-rebase-todo")?;
        let done = rb.read("done")?.unwrap_or_default();
        let count = lossy(&done)
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .count();
        let todo = rb.parse_todo(&data, count > 0)?;
        if action == "--edit-todo" {
            let edited = rb.edit_todo(&todo, false)?;
            rb.prepare_updates(&edited)?;
            return rb.write("end", format!("{}\n", count + edited.len()));
        }
        rb.prepare_updates(&todo)?;
        if action == "--skip" {
            repo.restore_replay_index(&read_commit(repo, &head)?.tree)?;
            rerere::clear(repo)?;
        } else {
            rerere::commit(repo, || rb.continue_commit(head))?;
            if let Some(stopped) = rb.read("stopped-sha")? {
                let id = ObjectId::from_hex(repo.algo(), lossy(&stopped).trim())?;
                let mut rewrites = Rewrites::load(&rb)?;
                rewrites.record(&rb, id, todo.first().is_some_and(|s| s.action.meld()))?;
                rewrites.save(&rb)?;
            }
        }
        for file in ["current-fixups", "message-squash", "message-fixup"] {
            rb.remove(file)?;
        }
        // Git leaves REBASE_HEAD in place until another step starts.
        rb.clear_step(!todo.is_empty())?;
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
        if let Some(state) = repo.merge_state()? {
            return self.continue_merge(head, state);
        }
        if !report.staged.is_empty() {
            let id = self.read("stopped-sha")?.ok_or("missing stopped-sha")?;
            let id = ObjectId::from_hex(repo.algo(), lossy(&id).trim())?;
            let original = read_commit(repo, &id)?;
            let bytes = self.read("message")?.ok_or("missing commit message")?;
            let message = self.edit_message(&bytes)?;
            let tree =
                puregit::tree_builder::write_tree_from_index(repo.objects(), &repo.index()?)?;
            let mut c = original;
            c.tree = tree;
            c.parents = vec![head];
            c.message = message;
            if let Some(amend) = self.read("amend")? {
                if lossy(&amend).trim() != head.to_hex() {
                    return Err("current commit has changed since the edit stop".into());
                }
                let prev = read_commit(repo, &head)?;
                c.parents = prev.parents;
                c.author = prev.author;
            }
            self.publish(head, c, "continue", true)?;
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

    fn clear_step(&self, clear_head: bool) -> CmdResult {
        self.repo.clear_merge_state()?;
        if clear_head {
            self.dir.remove_file(b"REBASE_HEAD")?;
        }
        for name in ["stopped-sha", "message", "author-script", "patch", "amend"] {
            self.remove(name)?;
        }
        Ok(())
    }

    fn sequence(&self, todo: &[Instruction], mut done: usize) -> CmdResult {
        let mut plan = std::borrow::Cow::Borrowed(todo);
        while let Some((edited, count)) = self.run_plan(&plan, done)? {
            self.prepare_updates(&edited)?;
            plan = std::borrow::Cow::Owned(edited);
            done = count;
        }
        Ok(())
    }

    fn run_plan(
        &self,
        todo: &[Instruction],
        done: usize,
    ) -> Result<Option<(Vec<Instruction>, usize)>, Fail> {
        let mut pending = String::new();
        let offsets: Vec<_> = todo
            .iter()
            .map(|item| {
                pending.push_str(&item.render());
                pending.len()
            })
            .collect();
        let mut rewrites = Rewrites::load(self)?;
        let mut past = self.read("done")?.unwrap_or_default();
        for (i, item) in todo.iter().enumerate() {
            let count = done + i + 1;
            let end = done + todo.len();
            if !self.opts.quiet {
                eprint!("Rebasing ({count}/{end})\r");
            }
            self.write("msgnum", format!("{count}\n"))?;
            if item.action == Action::Exec {
                rewrites.save(self)?;
                past.extend_from_slice(item.render().as_bytes());
                self.write("done", &past)?;
                let remaining = &pending[offsets[i]..];
                self.write("git-rebase-todo", remaining)?;
                let result = self.execute(&item.subject);
                let actual = self
                    .read("git-rebase-todo")?
                    .ok_or("missing git-rebase-todo")?;
                if !matches!(result, Ok(Progress::Next)) && self.opts.reschedule {
                    self.write(
                        "git-rebase-todo",
                        [item.render().as_bytes(), &actual].concat(),
                    )?;
                    eprintln!(
                        "hint: The command has been rescheduled. Use git rebase --edit-todo to change it."
                    );
                }
                if result? != Progress::Next {
                    return Err(Fail::Code(1, String::new()));
                }
                if actual != remaining.as_bytes() {
                    return Ok(Some((self.parse_todo(&actual, true)?, count)));
                }
                continue;
            }
            let next_meld = todo.get(i + 1).is_some_and(|s| s.action.meld());
            let step = self.step(item, next_meld);
            if matches!(step, Ok(Progress::Next)) {
                if item.action.writes_commit() && !item.id.is_zero() {
                    rewrites.record(self, item.id, next_meld)?;
                }
            } else {
                rewrites.save(self)?;
            }
            if step.is_err()
                && self.read("stopped-sha")?.is_none()
                && !(item.action.is_merge() && self.repo.merge_state()?.is_some())
            {
                return step.map(|_| None);
            }
            past.extend_from_slice(item.render().as_bytes());
            self.write("done", &past)?;
            self.write("git-rebase-todo", &pending[offsets[i]..])?;
            match step? {
                Progress::Next => (),
                Progress::Stop => return Ok(None),
                Progress::Conflict => return Err(Fail::Code(1, String::new())),
            }
        }
        rewrites.save(self)?;
        self.finish(false)?;
        Ok(None)
    }

    fn fast_forward(&self, head: ObjectId, id: ObjectId) -> CmdResult {
        let repo = self.repo;
        let lock = repo.lock_index()?;
        let tx = repo.refs().prepare(&[RefEdit {
            name: "HEAD".into(),
            expected: head.into(),
            change: RefChange::Set(Reference::Direct(id)),
        }])?;
        lock.apply_switch(plan_switch(repo, &id, CheckoutMode::Safe)?)?;
        tx.commit()?;
        repo.write_reflog(
            "HEAD",
            &head,
            &id,
            &format!("{}: fast-forward", self.action()),
        );
        Ok(())
    }

    fn step(&self, item: &Instruction, next_meld: bool) -> Result<Progress, Fail> {
        let repo = self.repo;
        let id = item.id;
        let action = item.action;
        match action {
            Action::Drop | Action::Noop => return Ok(Progress::Next),
            Action::Label => return self.label(&item.subject),
            Action::Merge | Action::MergeEdit => return self.merge(item),
            Action::Reset => return self.reset(&item.subject),
            Action::UpdateRef => return self.record_update(&item.subject),
            Action::Break => {
                let head = repo.head_id()?;
                eprintln!(
                    "Stopped at {} ({})",
                    abbrev(repo, &head),
                    subject_of(&read_commit(repo, &head)?.message)
                );
                return Ok(Progress::Stop);
            }
            _ => (),
        }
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
        let head = repo.head_id()?;
        if !self.opts.force
            && !self.opts.signoff
            && !action.meld()
            && c.parents.first() == Some(&head)
        {
            self.fast_forward(head, id)?;
            if action == Action::Reword {
                c.message = self.edit_message(&c.message)?;
                self.publish(id, c, "reword", true)?;
            }
            return self.after_step(item);
        }
        let step = repo.stage_replay(&id, &c.message, &options)?;
        if !step.merged.conflicts.is_empty() {
            let msg = if action.meld() {
                let prev = read_commit(repo, &head)?;
                let (msg, _) = self.combine(action, &prev.message, &c.message, true)?;
                self.write("current-fixups", format!("{} {id}", action.name()))?;
                self.write("amend", format!("{head}\n"))?;
                self.dir.write_atomic(b"MERGE_MSG", &msg, 0o666)?;
                msg
            } else {
                self.dir
                    .read_file(b"MERGE_MSG")?
                    .ok_or("missing merge message")?
            };
            self.write("message", &msg)?;
            self.write("stopped-sha", format!("{id}\n"))?;
            self.dir
                .write_atomic(b"REBASE_HEAD", format!("{id}\n").as_bytes(), 0o666)?;
            self.write_author(&c.author)?;
            let patch = self.patch(&c)?;
            self.write("patch", patch)?;
            rerere::record(repo, self.opts.rerere)?;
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
            return Ok(Progress::Conflict);
        }
        let mut edited_squash = false;
        if step.merged.tree == step.before
            && !step.originally_empty
            && !self.opts.keep_redundant
            && !action.meld()
        {
            eprintln!("dropping {id} {subject} -- patch contents already upstream");
        } else {
            let head = step.head.ok_or("missing HEAD")?;
            c.tree = step.merged.tree;
            let mut edit = action == Action::Reword;
            if action.meld() {
                let previous = read_commit(repo, &head)?;
                c.parents = previous.parents;
                c.author = previous.author;
                (c.message, edit) =
                    self.combine(action, &previous.message, &c.message, next_meld)?;
            } else {
                c.parents = vec![head];
            }
            if edit {
                edited_squash = action.meld();
                if edited_squash {
                    self.write("amend", format!("{head}\n"))?;
                }
                self.write("message", &c.message)?;
                self.write_author(&c.author)?;
                self.write("stopped-sha", format!("{id}\n"))?;
                self.dir
                    .write_atomic(b"REBASE_HEAD", format!("{id}\n").as_bytes(), 0o666)?;
                c.message = self.edit_message(&c.message)?;
            }
            self.publish(head, c, action.name(), edit)?;
        }
        let result = self.after_step(item)?;
        if edited_squash {
            self.dir
                .write_atomic(b"REBASE_HEAD", format!("{id}\n").as_bytes(), 0o666)?;
        }
        Ok(result)
    }

    fn after_step(&self, item: &Instruction) -> Result<Progress, Fail> {
        self.clear_step(true)?;
        if item.action != Action::Edit {
            return Ok(Progress::Next);
        }
        let id = item.id;
        let original = read_commit(self.repo, &id)?;
        let head = self.repo.head_id()?;
        let mut message = original.message.clone();
        if head == id {
            message.push(b'\n');
        }
        self.write("message", &message)?;
        self.write("amend", format!("{head}\n"))?;
        self.write("stopped-sha", format!("{id}\n"))?;
        self.dir
            .write_atomic(b"REBASE_HEAD", format!("{id}\n").as_bytes(), 0o666)?;
        self.write_author(&original.author)?;
        self.write("patch", self.patch(&original)?)?;
        eprintln!(
            "Stopped at {}...  # {}\nYou can amend the commit now, with\n\n  git commit --amend \n\nOnce you are satisfied with your changes, run\n\n  git rebase --continue",
            abbrev(self.repo, &id),
            item.subject
        );
        Ok(Progress::Stop)
    }

    fn combine(
        &self,
        action: Action,
        previous: &[u8],
        message: &[u8],
        next_meld: bool,
    ) -> Result<(Vec<u8>, bool), Fail> {
        let ongoing = self.read("message-squash")?;
        let mut counter = 2;
        let mut text = if let Some(text) = ongoing {
            let mut parts = text.splitn(2, |b| *b == b'\n');
            counter = lossy(parts.next().unwrap_or_default())
                .split_whitespace()
                .nth(6)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(2)
                + 1;
            parts.next().unwrap_or_default().to_vec()
        } else {
            self.write("message-fixup", previous)?;
            [
                b"# This is the 1st commit message:\n\n".as_slice(),
                previous,
            ]
            .concat()
        };
        if !text.ends_with(b"\n") {
            text.push(b'\n');
        }
        if action == Action::Squash {
            self.remove("message-fixup")?;
            writeln!(text, "\n# This is the commit message #{counter}:\n")?;
            if message.starts_with(b"squash! ")
                || message.starts_with(b"fixup! ")
                || message.starts_with(b"amend! ")
            {
                text.extend_from_slice(b"# ");
            }
            text.extend_from_slice(message);
        } else if matches!(action, Action::FixupEdit | Action::FixupReplace) {
            let msg = if message.starts_with(b"amend! ") {
                message
                    .splitn(2, |b| *b == b'\n')
                    .nth(1)
                    .unwrap_or_default()
                    .trim_ascii_start()
            } else {
                message
            };
            self.write("message-fixup", msg)?;
            text = msg.to_vec();
        } else {
            writeln!(text, "\n# The commit message #{counter} will be skipped:\n")?;
            for line in message.split_inclusive(|b| *b == b'\n') {
                text.extend_from_slice(if line == b"\n" { b"#" } else { b"# " });
                text.extend_from_slice(line);
            }
        }
        let mut combined = format!("# This is a combination of {counter} commits.\n").into_bytes();
        combined.extend(text);
        if next_meld {
            self.write("message-squash", &combined)?;
            return Ok((combined, false));
        }
        let keep = self.read("message-fixup")?;
        self.remove("message-squash")?;
        self.remove("message-fixup")?;
        Ok(match keep {
            Some(msg) => (msg, action == Action::FixupEdit),
            None => (combined, true),
        })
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

    fn publish(&self, head: ObjectId, mut c: Commit, action: &str, show: bool) -> CmdResult {
        let repo = self.repo;
        let committer = repo.identity(Role::Committer)?;
        c.committer = committer.signature.clone();
        c.extra_headers.clear();
        let id = repo.objects().write(ObjectType::Commit, &c.serialize())?;
        repo.refs()
            .update_if("HEAD", &Reference::Direct(id), &head.into())?;
        if head != id {
            let title = lossy(c.message.split(|b| *b == b'\n').next().unwrap_or_default());
            repo.write_reflog(
                "HEAD",
                &head,
                &id,
                &format!("{} ({action}): {title}", self.action()),
            );
        }
        if show && !self.opts.quiet {
            let show_date = action != "continue" || c.parents.first() != Some(&head);
            let who = commit::identity_notes(repo, &c.author, &committer, show_date)?;
            let parent_tree = c
                .parents
                .first()
                .map(|p| read_commit(repo, p).map(|c| c.tree))
                .transpose()?;
            commit::summary(
                repo,
                &id,
                parent_tree.as_ref(),
                &c.tree,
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
        let mut updates = if abort {
            refs::Updates::new()
        } else {
            self.updates()?
        };
        updates.retain(|_, (_, id)| !id.is_zero());
        let mut edits = Vec::new();
        if abort || attached {
            let reference = if attached {
                Reference::Symbolic(branch.clone())
            } else {
                Reference::Direct(target)
            };
            edits.push(RefEdit {
                name: "HEAD".into(),
                expected: head.into(),
                change: RefChange::Set(reference),
            });
        }
        if attached {
            edits.push(RefEdit {
                name: branch.clone(),
                expected: self.original.into(),
                change: if abort {
                    RefChange::Verify
                } else {
                    RefChange::Set(Reference::Direct(head))
                },
            });
        }
        if !updates.is_empty() {
            let worktrees = repo.worktree_list()?;
            for (name, &(old, new)) in &updates {
                if worktrees.iter().any(|w| w.uses(name)) {
                    return Err(format!("refusing to update checked out branch '{name}'").into());
                }
                edits.push(RefEdit {
                    name: name.clone(),
                    expected: if old.is_zero() {
                        Expected::Missing
                    } else {
                        old.into()
                    },
                    change: RefChange::Set(Reference::Direct(new)),
                });
            }
        }
        let tx = repo.refs().prepare(&edits)?;
        if abort {
            // Rebase starts from a clean index or an autostash. On
            // explicit abort, undo tracked edits left by an exec too,
            // while still protecting obstructing untracked files.
            repo.lock_index()?.apply_switch(plan_switch(
                repo,
                &target,
                CheckoutMode::DiscardChanges,
            )?)?;
            self.clear_step(true)?;
        }
        tx.commit()?;
        if !abort && attached && head != self.original {
            repo.write_reflog_only(
                branch,
                &self.original,
                &head,
                &format!("{} (finish): {branch} onto {}", self.action(), self.onto),
            );
        }
        for (name, (old, new)) in &updates {
            repo.write_reflog(name, old, new, "rewritten during rebase");
        }
        if abort || attached {
            let action = if abort { "abort" } else { "finish" };
            let label = if attached {
                branch.clone()
            } else {
                target.to_hex()
            };
            repo.write_reflog(
                "HEAD",
                &head,
                &target,
                &format!("{} ({action}): returning to {label}", self.action()),
            );
        }
        if abort {
            rerere::clear(repo)?;
        } else {
            Rewrites::load(self)?.publish(self, head);
        }
        self.cleanup(true)?;
        if !abort && !self.opts.quiet {
            eprintln!("Successfully rebased and updated {branch}.");
            if !updates.is_empty() {
                eprintln!("Updated the following refs with --update-refs:");
                for name in updates.keys() {
                    eprintln!("\t{name}");
                }
            }
        }
        Ok(())
    }
}
