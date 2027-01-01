//! Apply mailbox messages one commit at a time. The queue is worktree-local
//! and uses Git's rebase-apply files so a failed patch can be inspected.
use super::*;
use puregit::refs::{RefChange, RefEdit};
use puregit::tree_builder::write_tree_from_index;

const SYN: &str = "[<options>] [<mbox>...] | --continue | --skip | --abort | --quit | --retry";
const STATE: &[u8] = b"rebase-apply";
const LOCK: &[u8] = b"puregit-am.lock";
const NO_SESSION: &str = "Resolve operation not in progress, we are not resuming.";

#[derive(Default)]
struct Options {
    mail: mail::Options,
    quiet: bool,
    threeway: bool,
    rerere: Option<bool>,
    sign: bool,
    ignore_date: bool,
    same_date: bool,
    keep_cr: bool,
    rd: bool,
    empty: String,
    apply: Vec<String>,
}

fn head(repo: &Repository) -> Result<Option<ObjectId>, Fail> {
    match repo.head_id() {
        Ok(id) => Ok(Some(id)),
        Err(puregit::Error::NotFound(_)) if head_branch(repo).is_some() => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn tree(repo: &Repository, id: Option<ObjectId>) -> Result<ObjectId, Fail> {
    match id {
        Some(id) => Ok(read_commit(repo, &id)?.tree),
        None => Ok(repo.write_object(ObjectType::Tree, b"")?),
    }
}
fn oid(id: Option<ObjectId>) -> String {
    id.map_or(String::new(), |id| id.to_hex())
}
fn branch(repo: &Repository) -> String {
    head_branch(repo).unwrap_or_else(|| "HEAD".into())
}

fn stopped(reason: Fail, n: usize, subject: &str) -> Fail {
    let message = match reason {
        Fail::Usage(s) | Fail::Code(_, s) | Fail::Fatal(s) => s,
    };
    eprintln!("{message}");
    println!("Patch failed at {n:04} {subject}");
    Fail::Code(128,"hint: Use 'git am --show-current-patch=diff' to see the failed patch\nhint: When you have resolved this problem, run \"git am --continue\".\nhint: If you prefer to skip this patch, run \"git am --skip\" instead.\nhint: To restore the original branch and stop patching, run \"git am --abort\".".into())
}

struct Session<'a> {
    repo: &'a Repository,
    admin: &'a WorkDir,
    dir: WorkDir,
}

impl Session<'_> {
    fn read(&self, name: &str) -> Result<Vec<u8>, Fail> {
        self.dir
            .read_file(name.as_bytes())?
            .ok_or_else(|| format!("missing mail state: {name}").into())
    }
    fn value(&self, name: &str) -> Result<String, Fail> {
        let data = self.dir.read_file(name.as_bytes())?.unwrap_or_default();
        Ok(lossy(&data).trim_end().to_owned())
    }
    fn write(&self, name: &str, value: impl AsRef<[u8]>) -> CmdResult {
        self.dir
            .write_atomic(name.as_bytes(), value.as_ref(), 0o666)?;
        Ok(())
    }
    fn finish(self) -> CmdResult {
        drop(self.dir);
        self.admin.remove_dir_all(STATE)?;
        Ok(())
    }
    fn init(&self, names: &[&str], tip: Option<ObjectId>, opts: &Options) -> Result<usize, Fail> {
        let mut last = 0usize;
        mail::messages(names, true, opts.keep_cr, opts.rd, |raw| {
            last += 1;
            self.dir
                .create_new(format!("{last:04}").as_bytes(), raw, false)?;
            Ok(())
        })?;
        if last == 0 {
            return Ok(0);
        }
        self.write("applying", "")?;
        self.write("puregit-branch", branch(self.repo))?;
        self.write("puregit-original", oid(tip))?;
        self.write("abort-safety", format!("{}\n", oid(tip)))?;
        self.write("last", format!("{last}\n"))?;
        self.write("next", "1\n")?;
        for (key, flag) in [
            ("sign", opts.sign),
            ("quiet", opts.quiet),
            ("messageid", opts.mail.message_id),
            ("utf8", true),
            ("threeway", opts.threeway),
            ("ignore-date", opts.ignore_date),
            ("committer-date-is-author-date", opts.same_date),
        ] {
            self.write(key, if flag { "t\n" } else { "f\n" })?;
        }
        self.write(
            "keep",
            if opts.mail.keep {
                "t\n"
            } else if opts.mail.non_patch {
                "b\n"
            } else {
                "f\n"
            },
        )?;
        self.write("scissors", if opts.mail.scissors { "t\n" } else { "" })?;
        self.write("quoted-cr", "")?;
        self.write("apply-opt", "")?;
        self.write("puregit-apply", opts.apply.join("\0"))?;
        self.write("puregit-empty", &opts.empty)?;
        if let Some(auto) = opts.rerere {
            self.write(
                "allow_rerere_autoupdate",
                if auto {
                    "--rerere-autoupdate\n"
                } else {
                    "--no-rerere-autoupdate\n"
                },
            )?;
        }
        if let Some(id) = tip {
            self.admin
                .write_atomic(b"ORIG_HEAD", format!("{id}\n").as_bytes(), 0o666)?;
        } else {
            self.admin.remove_file(b"ORIG_HEAD")?;
            if !opts.quiet {
                eprintln!("applying to an empty history");
            }
        }
        Ok(last)
    }
    fn load(&self, opts: &mut Options) -> CmdResult {
        opts.threeway |= self.value("threeway")? == "t";
        if opts.rerere.is_none() {
            opts.rerere = match self.value("allow_rerere_autoupdate")?.as_str() {
                "--rerere-autoupdate" => Some(true),
                "--no-rerere-autoupdate" => Some(false),
                _ => None,
            };
        }
        opts.sign |= self.value("sign")? == "t";
        opts.quiet |= self.value("quiet")? == "t";
        opts.ignore_date |= self.value("ignore-date")? == "t";
        opts.same_date |= self.value("committer-date-is-author-date")? == "t";
        opts.mail.keep |= self.value("keep")? == "t";
        opts.mail.non_patch |= self.value("keep")? == "b";
        opts.mail.message_id |= self.value("messageid")? == "t";
        opts.mail.scissors |= self.value("scissors")? == "t";
        if opts.empty.is_empty() {
            opts.empty = self.value("puregit-empty")?;
        }
        let mut apply = self
            .value("puregit-apply")?
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        apply.append(&mut opts.apply);
        opts.apply = apply;
        Ok(())
    }
    fn current(&self) -> Result<Option<ObjectId>, Fail> {
        let tip = head(self.repo)?;
        let expected = self.value("puregit-branch")?;
        if (!expected.is_empty() && expected != branch(self.repo))
            || self.read("abort-safety")?.trim_ascii() != oid(tip).as_bytes()
        {
            return Err("HEAD has moved since the last patch. Use 'git am --quit' to leave the new checkout intact.".into());
        }
        Ok(tip)
    }
    // Reserve the expected checkout and branch before touching any files.
    // Merge reset checks untracked paths and preserves unrelated local edits.
    fn reset(&self, tip: Option<ObjectId>, abort: bool) -> CmdResult {
        let repo = self.repo;
        let dest = if abort {
            let raw = match self.dir.read_file(b"puregit-original")? {
                Some(data) => data,
                None => self
                    .admin
                    .read_file(b"ORIG_HEAD")?
                    .ok_or("missing ORIG_HEAD")?,
            };
            let s = lossy(raw.trim_ascii());
            if s.is_empty() {
                None
            } else {
                Some(ObjectId::from_hex(repo.algo(), &s)?)
            }
        } else {
            tip
        };
        let lock = repo.lock_index()?;
        let plan = repo.plan_reset_merge(&tree(repo, dest)?)?;
        let name = branch(repo);
        let mut edits = vec![RefEdit {
            name: name.clone(),
            expected: tip.map_or(Expected::Missing, Expected::from),
            change: if tip == dest {
                RefChange::Verify
            } else if let Some(id) = dest {
                RefChange::Set(Reference::Direct(id))
            } else {
                RefChange::Delete
            },
        }];
        if name != "HEAD" {
            edits.push(RefEdit {
                name: "HEAD".into(),
                expected: Expected::Value(Reference::Symbolic(name.clone())),
                change: RefChange::Verify,
            });
        } else if dest.is_none() {
            return Err("cannot restore an unborn detached HEAD".into());
        }
        let transaction = repo.refs().prepare(&edits)?;
        self.current()?;
        lock.apply_switch(plan)?;
        transaction.commit()?;
        if tip != dest
            && let (Some(old), Some(new)) = (tip, dest)
        {
            repo.write_reflog("HEAD", &old, &new, "am --abort");
            if name != "HEAD" {
                repo.write_reflog(&name, &old, &new, "am --abort");
            }
        }
        Ok(())
    }
    fn step(&self, n: usize, opts: &Options, action: &str) -> Result<Option<ObjectId>, Fail> {
        let repo = self.repo;
        let tip = self.current()?;
        let base = tree(repo, tip)?;
        let raw = self.read(&format!("{n:04}"))?;
        let mail = mail::Message::parse(&raw, &opts.mail)?;
        let continuing = matches!(action, "--continue" | "--allow-empty");
        let mut message = if continuing {
            self.read("final-commit")?
        } else {
            clean_prepared(
                &[mail.subject.as_bytes(), b"\n\n", &mail.body].concat(),
                false,
            )
        };
        let mut who = ident(repo, "COMMITTER")?;
        let mut author = if opts.ignore_date || mail.date.is_empty() {
            repo.signature_now()
        } else {
            who.clone()
        };
        if mail.email.is_empty() || mail.name.is_empty() {
            return Err("missing author identity in mail".into());
        }
        author.name = mail.name.as_bytes().to_vec();
        author.email = mail.email.as_bytes().to_vec();
        if !opts.ignore_date && !mail.date.is_empty() {
            (author.time, author.tz) = puregit::repository::identity::parse_git_date(&mail.date)
                .ok_or_else(|| format!("invalid date format: {}", mail.date))?;
        }
        if opts.same_date {
            who.time = author.time;
            who.tz = author.tz.clone();
        }
        if opts.sign {
            commit::signoff(&mut message, &who);
        }
        if !continuing {
            self.write("info", mail.info())?;
            self.write("msg", &mail.body)?;
            self.write("patch", &mail.patch)?;
            self.write("final-commit", &message)?;
            let quote = |s: &str| s.replace('\'', "'\\''");
            let script = format!(
                "GIT_AUTHOR_NAME='{}'\nGIT_AUTHOR_EMAIL='{}'\nGIT_AUTHOR_DATE='{}'\n",
                quote(&mail.name),
                quote(&mail.email),
                quote(&mail.date)
            );
            self.write("author-script", script)?;
        }
        if mail.patch.is_empty() && !continuing {
            match opts.empty.as_str() {
                "drop" => return Ok(tip),
                "keep" => (),
                _ => return Err(stopped("Patch is empty.".into(), n, &mail.subject)),
            }
        }
        let subject = subject_of(&message);
        if !opts.quiet {
            println!("Applying: {subject}");
        }
        let snapshot = if continuing || mail.patch.is_empty() {
            let _lock = repo.lock_index()?;
            let index = repo.index()?;
            if index.entries.iter().any(|e| e.stage != 0) {
                return Err(unresolved(repo, "Applying")?);
            }
            let tree = write_tree_from_index(repo.objects(), &index)?;
            if tree == base && action == "--continue" {
                println!("No changes - did you forget to use 'git add'?");
                return Err(Fail::Code(
                    128,
                    "hint: Use 'git am --skip' to skip this patch.".into(),
                ));
            }
            if !continuing && tree != base {
                return Err("Dirty index: cannot apply patches".into());
            }
            tree
        } else {
            apply::mail(
                repo,
                &mail.patch,
                base,
                &opts.apply,
                opts.threeway.then_some(&subject),
                opts.quiet,
                opts.rerere,
            )
            .map_err(|e| stopped(e, n, &subject))?
        };
        if opts.threeway && !continuing && !mail.patch.is_empty() && snapshot == base {
            if !opts.quiet {
                println!("No changes -- Patch already applied.");
            }
            return Ok(tip);
        }
        self.current()?;
        let id = rerere::commit(repo, || {
            Ok(repo.commit_snapshot(snapshot, tip, false, &message, author, who)?)
        })?;
        Ok(Some(id))
    }
    fn process(self, opts: &Options, mut next: usize, last: usize, mut action: &str) -> CmdResult {
        if next == 0 || next > last {
            return Err(NO_SESSION.into());
        }
        match action {
            "--show-current-patch" | "--show-current-patch=raw" => {
                emit(&self.read(&format!("{next:04}"))?);
                return Ok(());
            }
            "--show-current-patch=diff" => {
                emit(&self.read("patch")?);
                return Ok(());
            }
            "--abort" => {
                self.reset(self.current()?, true)?;
                return self.finish();
            }
            _ => (),
        }
        while next <= last {
            let tip = if action == "--skip" {
                let tip = self.current()?;
                self.reset(tip, false)?;
                tip
            } else {
                self.step(next, opts, action)?
            };
            next = next.checked_add(1).ok_or("invalid mail count")?;
            self.write("next", format!("{next}\n"))?;
            self.write("abort-safety", format!("{}\n", oid(tip)))?;
            action = "";
        }
        self.finish()
    }
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    work_tree(&repo, "am")?;
    let admin = WorkDir::open(repo.git_dir())?;
    let config = repo.effective_config()?;
    let mut opts = Options {
        threeway: config.get_bool("am", None, "threeway") == Some(true),
        keep_cr: config.get_bool("am", None, "keepcr") == Some(true),
        ..Options::default()
    };
    opts.mail.message_id = config.get_bool("am", None, "messageid") == Some(true);
    let mut action = "";
    let mut names = Vec::new();
    let bad = || usage("am", SYN);
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--" => {
                names.extend(args);
                break;
            }
            "--continue"
            | "-r"
            | "--resolved"
            | "--skip"
            | "--abort"
            | "--quit"
            | "--retry"
            | "--allow-empty"
            | "--show-current-patch"
            | "--show-current-patch=raw"
            | "--show-current-patch=diff"
                if action.is_empty() =>
            {
                action = if matches!(arg, "-r" | "--resolved") {
                    "--continue"
                } else {
                    arg
                };
            }
            "-k" | "--keep" => opts.mail.keep = true,
            "-b" | "--keep-non-patch" => opts.mail.non_patch = true,
            "-m" | "--message-id" => opts.mail.message_id = true,
            "--no-message-id" => opts.mail.message_id = false,
            "--scissors" => opts.mail.scissors = true,
            "--no-scissors" => opts.mail.scissors = false,
            "-q" | "--quiet" => opts.quiet = true,
            "-s" | "--signoff" => opts.sign = true,
            "--keep-cr" => opts.keep_cr = true,
            "--no-keep-cr" => opts.keep_cr = false,
            "--ignore-date" => opts.ignore_date = true,
            "--committer-date-is-author-date" => opts.same_date = true,
            "--patch-format=mboxrd" => opts.rd = true,
            "--rerere-autoupdate" => opts.rerere = Some(true),
            "--no-rerere-autoupdate" => opts.rerere = Some(false),
            "--3way" | "-3" => opts.threeway = true,
            "--no-3way" => opts.threeway = false,
            "--patch-format=mbox" | "-u" | "--utf8" => (),
            "--empty=drop" | "--empty=keep" | "--empty=stop" => opts.empty = arg[8..].to_owned(),
            _ if arg.starts_with("--whitespace=")
                || arg.starts_with("--directory=")
                || arg.starts_with("--include=")
                || arg.starts_with("--exclude=")
                || arg.starts_with("-p") && arg.len() > 2 =>
            {
                opts.apply.push(arg.to_owned())
            }
            _ if arg.starts_with('-') && arg != "-" => return Err(unknown_option("am", arg, SYN)),
            _ => names.push(arg),
        }
    }
    if !action.is_empty() && !names.is_empty() {
        return Err(bad());
    }
    let lock = admin.create_new(LOCK, b"", false)?;
    let result = (|| {
        if !action.is_empty() {
            let dir = admin
                .subdir(STATE)
                .map_err(|_| Fail::Fatal(NO_SESSION.into()))?;
            if dir.kind(b"applying")?.is_none() || dir.kind(b"rebasing")?.is_some() {
                return Err(NO_SESSION.into());
            }
            let session = Session {
                repo: &repo,
                admin: &admin,
                dir,
            };
            if action == "--quit" {
                return session.finish();
            }
            if session.dir.kind(b"dirtyindex")?.is_some() {
                return if action == "--abort" {
                    session.finish()
                } else {
                    Err("Dirty index: cannot apply patches".into())
                };
            }
            session.load(&mut opts)?;
            let next = session.value("next")?.parse().map_err(|_| bad())?;
            let last = session.value("last")?.parse().map_err(|_| bad())?;
            return session.process(&opts, next, last, action);
        }
        for name in [
            "rebase-merge",
            "rebase-apply",
            "MERGE_HEAD",
            "REVERT_HEAD",
            "CHERRY_PICK_HEAD",
            "sequencer",
        ] {
            if admin.kind(name.as_bytes())?.is_some() {
                return Err(format!("finish the operation in {name} before applying mail").into());
            }
        }
        let tip = head(&repo)?;
        let index = repo.index()?;
        if index.entries.iter().any(|e| e.stage != 0)
            || write_tree_from_index(repo.objects(), &index)? != tree(&repo, tip)?
        {
            return Err("Dirty index: cannot apply patches".into());
        }
        ident(&repo, "COMMITTER")?;
        admin.create_dir(STATE)?;
        let session = Session {
            repo: &repo,
            admin: &admin,
            dir: admin.subdir(STATE)?,
        };
        let last = match session.init(&names, tip, &opts) {
            Ok(0) => return session.finish(),
            Ok(last) => last,
            Err(e) => {
                session.finish()?;
                return Err(e);
            }
        };
        session.process(&opts, 1, last, action)
    })();
    drop(lock);
    admin.remove_file(LOCK)?;
    result
}
