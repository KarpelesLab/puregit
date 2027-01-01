//! Git-compatible bisection state, scoped to the current worktree.
use super::*;
use puregit::refs::{RefChange, RefEdit};
use std::io::Read;

#[path = "bisect/rank.rs"]
mod rank;
pub(super) use rank::rev_list;

const SYN: &str = "(start|good|bad|skip|next|reset|terms|log|replay|visualize|run) [<options>]";
const SWITCH: SwitchOpts = SwitchOpts {
    quiet: true,
    mode: CheckoutMode::Safe,
    ignore_worktrees: false,
};

fn error(s: impl AsRef<str>) -> Fail {
    Fail::Code(1, format!("error: {}", s.as_ref()))
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''").replace('!', "'\\!'"))
}
fn quoted(args: &[String]) -> String {
    args.iter().map(|s| format!(" {}", quote(s))).collect()
}
fn title(repo: &Repository, id: &ObjectId) -> Result<String, Fail> {
    Ok(format!(
        "[{id}] {}",
        subject_of(&read_commit(repo, id)?.message)
    ))
}

#[derive(Clone)]
struct Terms {
    new: String,
    old: String,
}
impl Terms {
    fn standard() -> Self {
        Self {
            new: "bad".into(),
            old: "good".into(),
        }
    }
    fn check(&self) -> CmdResult {
        for term in [&self.new, &self.old] {
            if self.new == self.old
                || !puregit::refs::is_valid_ref_name(&format!("refs/bisect/{term}"))
                || term.contains('/')
                || term.starts_with('-')
                || matches!(
                    term.as_str(),
                    "start"
                        | "skip"
                        | "terms"
                        | "next"
                        | "reset"
                        | "visualize"
                        | "view"
                        | "replay"
                        | "log"
                        | "run"
                        | "help"
                )
            {
                return Err(error(format!("invalid bisect term '{term}'")));
            }
        }
        Ok(())
    }
}

type Endpoints = (Option<ObjectId>, Vec<ObjectId>, BTreeSet<ObjectId>);

struct State<'r> {
    repo: &'r Repository,
    wd: WorkDir,
    terms: Terms,
}

impl<'r> State<'r> {
    fn open(repo: &'r Repository) -> Result<Self, Fail> {
        let wd = WorkDir::open(repo.git_dir())?;
        let mut state = Self {
            repo,
            wd,
            terms: Terms::standard(),
        };
        if let Some(s) = state.read("TERMS")? {
            let mut lines = s.lines();
            let new = lines.next().ok_or("missing new term")?.into();
            let old = lines.next().ok_or("missing old term")?.into();
            state.terms = Terms { new, old };
            state.terms.check()?;
        }
        Ok(state)
    }
    fn read(&self, key: &str) -> Result<Option<String>, Fail> {
        self.wd
            .read_file(format!("BISECT_{key}").as_bytes())?
            .map(|data| {
                String::from_utf8(data).map_err(|_| Fail::Fatal("invalid bisect state".into()))
            })
            .transpose()
    }
    fn write(&self, key: &str, value: &str) -> CmdResult {
        self.wd
            .write_atomic(format!("BISECT_{key}").as_bytes(), value.as_bytes(), 0o666)?;
        Ok(())
    }
    fn log(&self, more: &str) -> CmdResult {
        let mut log = self.read("LOG")?.unwrap_or_default();
        log.push_str(more);
        self.write("LOG", &log)
    }
    fn current(&self) -> Result<ObjectId, Fail> {
        if let Some(head) = self.read("HEAD")? {
            return Ok(ObjectId::from_hex(self.repo.algo(), head.trim())?);
        }
        Ok(self.repo.head_id()?)
    }
    fn refs(&self) -> Result<BTreeMap<String, ObjectId>, Fail> {
        Ok(self
            .repo
            .refs()
            .list()?
            .into_iter()
            .filter(|(name, _)| name.starts_with("refs/bisect/"))
            .collect())
    }
    fn reset(&self, target: Option<&str>) -> CmdResult {
        let Some(original) = self.read("START")? else {
            return Ok(());
        };
        let target = target.unwrap_or(original.trim());
        if self.read("HEAD")?.is_none() {
            if self
                .repo
                .refs()
                .lookup(&format!("refs/heads/{target}"))
                .is_ok()
            {
                switch_branch(self.repo, target, SWITCH)?;
            } else {
                switch_detached(self.repo, target, SWITCH)?;
            }
        }
        let edits: Vec<_> = self
            .refs()?
            .into_iter()
            .map(|(name, id)| RefEdit {
                name,
                expected: id.into(),
                change: RefChange::Delete,
            })
            .collect();
        if !edits.is_empty() {
            self.repo.refs().prepare(&edits)?.commit()?;
        }
        for name in [
            "HEAD",
            "LOG",
            "NAMES",
            "TERMS",
            "EXPECTED_REV",
            "ANCESTORS_OK",
            "FIRST_PARENT",
            "RUN",
            "START",
        ] {
            self.wd.remove_file(format!("BISECT_{name}").as_bytes())?;
        }
        Ok(())
    }

    fn record(&self, items: &[(String, ObjectId)], start: Option<&[String]>) -> CmdResult {
        let mut log = String::new();
        let mut updates = BTreeMap::new();
        let refs = self.refs()?;
        for (term, id) in items {
            let name = if term == &self.terms.new {
                format!("refs/bisect/{term}")
            } else {
                format!("refs/bisect/{term}-{id}")
            };
            updates.insert(name, *id);
            log.push_str(&format!("# {term}: {}\n", title(self.repo, id)?));
            if start.is_none() {
                log.push_str(&format!("git bisect {term} {id}\n"));
            }
        }
        let edits: Vec<_> = updates
            .into_iter()
            .map(|(name, id)| RefEdit {
                expected: refs
                    .get(&name)
                    .copied()
                    .map_or(Expected::Missing, Expected::from),
                name,
                change: RefChange::Set(Reference::Direct(id)),
            })
            .collect();
        if !edits.is_empty() {
            self.repo.refs().prepare(&edits)?.commit()?;
        }
        if let Some(args) = start {
            log.push_str(&format!("git bisect start{}\n", quoted(args)));
        }
        if !items.is_empty() || self.terms.new != "bad" || self.terms.old != "good" {
            self.write(
                "TERMS",
                &format!("{}\n{}\n", self.terms.new, self.terms.old),
            )?;
        }
        self.log(&log)
    }

    fn start(&mut self, args: &[String]) -> CmdResult {
        let mut no_checkout = self.repo.work_tree().is_none();
        let mut first = false;
        let mut terms = Terms::standard();
        let mut revisions = Vec::new();
        let mut paths = &args[args.len()..];
        let mut iter = args.iter().enumerate();
        while let Some((i, arg)) = iter.next() {
            let (key, v) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            let mut term = || {
                v.or_else(|| iter.next().map(|(_, s)| s.as_str()))
                    .map(str::to_owned)
                    .ok_or_else(|| usage("bisect", SYN))
            };
            match key {
                "--no-checkout" => no_checkout = true,
                "--first-parent" => first = true,
                "--term-new" | "--term-bad" => terms.new = term()?,
                "--term-old" | "--term-good" => terms.old = term()?,
                "--" => {
                    paths = &args[i..];
                    break;
                }
                _ if arg.starts_with('-') => return Err(unknown_option("bisect", arg, SYN)),
                _ => revisions.push(resolve_commit(self.repo, arg)?),
            }
        }
        terms.check()?;
        if !paths.is_empty() {
            Cwd::of(self.repo)?.pathspec(&paths[1..])?;
        }
        self.reset(None)?;
        self.terms = terms;
        let head = self.repo.head_id()?;
        let original = head_branch(self.repo)
            .and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned))
            .unwrap_or_else(|| head.to_hex());
        self.write("START", &format!("{original}\n"))?;
        self.write("NAMES", &format!("{}\n", quoted(paths)))?;
        if no_checkout {
            self.write("HEAD", &format!("{head}\n"))?;
        }
        if first {
            self.write("FIRST_PARENT", "\n")?;
        }
        let items: Vec<_> = revisions
            .into_iter()
            .enumerate()
            .map(|(i, id)| {
                (
                    if i == 0 {
                        self.terms.new.clone()
                    } else {
                        self.terms.old.clone()
                    },
                    id,
                )
            })
            .collect();
        self.record(&items, Some(args))
    }

    fn mark(&mut self, term: &str, args: &[String]) -> CmdResult {
        if self.read("TERMS")?.is_none() && matches!(term, "old" | "new") {
            self.terms = Terms {
                new: "new".into(),
                old: "old".into(),
            };
        }
        if term != self.terms.new && term != self.terms.old && term != "skip" {
            return Err(error(format!("unknown command: '{term}'")));
        }
        if term == self.terms.new && args.len() > 1 {
            return Err(error("only one new commit can be marked at a time"));
        }
        let mut ids = Vec::new();
        if args.is_empty() {
            ids.push(self.current()?);
        }
        for arg in args {
            if let Some((a, b)) = arg.split_once("..")
                && term == "skip"
            {
                let except = log::ancestors(self.repo, &[resolve_commit(self.repo, a)?])?;
                let mut walk = LogWalk::new(
                    self.repo,
                    &[resolve_commit(self.repo, b)?],
                    &Pathspec::default(),
                )?;
                while let Some((id, _)) = walk.next()? {
                    if !except.contains(&id) {
                        ids.push(id);
                    }
                }
            } else {
                ids.push(resolve_commit(self.repo, arg)?);
            }
        }
        let expected = self.read("EXPECTED_REV")?;
        if ids
            .iter()
            .any(|id| !expected.as_ref().is_some_and(|s| s.trim() == id.to_hex()))
        {
            self.wd.remove_file(b"BISECT_ANCESTORS_OK")?;
        }
        let items: Vec<_> = ids.into_iter().map(|id| (term.to_owned(), id)).collect();
        self.record(&items, None)
    }

    fn paths(&self) -> Result<Vec<String>, Fail> {
        let mut names = editor::words(&self.read("NAMES")?.unwrap_or_default())?;
        if names.first().is_some_and(|s| s == "--") {
            names.remove(0);
        }
        Ok(names)
    }

    fn endpoints(&self) -> Result<Endpoints, Fail> {
        let mut good = Vec::new();
        let mut skip = BTreeSet::new();
        let mut bad = None;
        let newer = format!("refs/bisect/{}", self.terms.new);
        let older = format!("refs/bisect/{}-", self.terms.old);
        for (name, id) in self.refs()? {
            if name == newer {
                bad = Some(id);
            } else if name.starts_with(&older) {
                good.push(id);
            } else if name.starts_with("refs/bisect/skip-") {
                skip.insert(id);
            }
        }
        Ok((bad, good, skip))
    }

    fn checkout(&self, id: ObjectId) -> CmdResult {
        if self.read("HEAD")?.is_some() {
            self.write("HEAD", &format!("{id}\n"))?;
        } else {
            switch_detached(self.repo, &id.to_hex(), SWITCH)?;
        }
        self.write("EXPECTED_REV", &format!("{id}\n"))?;
        println!("{}", title(self.repo, &id)?);
        Ok(())
    }

    fn advance(&self, explicit: bool) -> Result<bool, Fail> {
        let (bad, good, skip) = self.endpoints()?;
        let Terms { new, old } = &self.terms;
        if bad.is_none() || (good.is_empty() && !explicit) {
            let status = match (bad.is_some(), good.len()) {
                (false, 0) => format!("waiting for both '{old}' and '{new}' commits"),
                (false, n) => format!(
                    "waiting for '{new}' commit, {n} '{old}' commit{} known",
                    if n == 1 { "" } else { "s" }
                ),
                (true, _) => format!("waiting for '{old}' commit(s), '{new}' commit known"),
            };
            if explicit {
                return Err(error(status));
            }
            println!("status: {status}");
            self.log(&format!("# status: {status}\n"))?;
            return Ok(false);
        }
        let bad = bad.unwrap();
        if self.read("ANCESTORS_OK")?.is_none() {
            for &other in &good {
                if puregit::walk::is_ancestor(self.repo.history(), &other, &bad)? {
                    continue;
                }
                for base in puregit::walk::merge_bases(self.repo.history(), &bad, &other)? {
                    if base == bad {
                        return Err(Fail::Code(
                            1,
                            format!(
                                "Some '{old}' revs are not ancestors of the '{new}' rev.\ngit bisect cannot work properly in this case.\nMaybe you mistook '{old}' and '{new}' revs?"
                            ),
                        ));
                    }
                    if !skip.contains(&base) && !good.contains(&base) {
                        println!("Bisecting: a merge base must be tested");
                        self.checkout(base)?;
                        return Ok(false);
                    }
                }
            }
            self.write("ANCESTORS_OK", "")?;
        }
        let spec = Cwd::of(self.repo)?.pathspec(&self.paths()?)?;
        let first = self.read("FIRST_PARENT")?.is_some();
        let mut ranks = rank::candidates(self.repo, &[bad], &good, &spec, first)?;
        let count = ranks.len();
        if count == 0 {
            return Err(Fail::Code(
                4,
                "No testable commit found.\nMaybe you started with bad path arguments?".into(),
            ));
        }
        let id = rank::unskipped(&mut ranks, &skip, bad).unwrap_or(bad);
        if id == bad {
            let ambiguous: Vec<_> = ranks
                .iter()
                .filter(|r| skip.contains(&r.id))
                .map(|r| r.id)
                .collect();
            if !ambiguous.is_empty() {
                println!(
                    "There are only 'skip'ped commits left to test.\nThe first '{new}' commit could be any of:"
                );
                let mut msg = "# only skipped commits left to test\n".to_owned();
                for possible in std::iter::once(&bad).chain(ambiguous.iter()) {
                    msg.push_str(&format!(
                        "# possible first '{new}' commit: {}\n",
                        title(self.repo, possible)?
                    ));
                }
                self.log(&msg)?;
                for possible in ambiguous {
                    println!("{possible}");
                }
                println!("{bad}\nWe cannot bisect more!");
                return Err(Fail::Code(2, String::new()));
            }
            println!("{bad} is the first '{new}' commit");
            show::cmd_show(&["--stat".into(), "--summary".into(), bad.to_hex()])?;
            self.log(&format!(
                "# first '{new}' commit: {}\n",
                title(self.repo, &bad)?
            ))?;
            return Ok(true);
        }
        // Git estimates remaining work from the best-ranked revision,
        // even if a nearby candidate must be substituted for a skip.
        let reaches = if skip.is_empty() {
            ranks.iter().find(|r| r.id == id).unwrap().weight
        } else {
            ranks[0].weight
        };
        let left = count.saturating_sub(reaches + 1);
        let steps = rank::steps(count);
        println!(
            "Bisecting: {left} revision{} left to test after this (roughly {steps} step{})",
            if left == 1 { "" } else { "s" },
            if steps == 1 { "" } else { "s" }
        );
        self.checkout(id)?;
        Ok(false)
    }

    fn test_command(&mut self, args: &[String]) -> CmdResult {
        use oscall::process::{Command, find_program_vec};
        let (program, rest) = args.split_first().ok_or_else(|| usage("bisect", SYN))?;
        let (bad, good, _) = self.endpoints()?;
        if bad.is_none() || good.is_empty() {
            return Err(error("bisect run needs good and bad commits"));
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let command = find_program_vec(program.as_str(), path.as_os_str())
            .map_err(|_| error(format!("cannot run {program}")))?;
        let argv: Vec<_> = rest.iter().map(std::ffi::OsStr::new).collect();
        let mut attempted = BTreeSet::new();
        loop {
            let id = self.current()?;
            if !attempted.insert(id) {
                return Err(error("bisect run made no progress"));
            }
            println!("running{}", quoted(args));
            std::io::stdout().flush()?;
            let mut child = Command::new(os_path(&command).as_path())
                .args(&argv)
                .spawn()
                .map_err(|e| error(e.to_string()))?;
            let status = child.wait().map_err(|e| error(e.to_string()))?.code();
            let term = match status {
                Some(0) => self.terms.old.clone(),
                Some(125) => "skip".to_owned(),
                Some(1..=124) => self.terms.new.clone(),
                _ => {
                    return Err(error(format!(
                        "bisect run failed: {program} exited with status {}",
                        status.unwrap_or(-1)
                    )));
                }
            };
            if self.current()? != id {
                return Err(error("test command changed the revision"));
            }
            self.mark(&term, &[])?;
            if self.advance(false)? {
                println!("bisect found first '{}' commit", self.terms.new);
                return Ok(());
            }
        }
    }

    fn replay(&mut self, file: &str) -> CmdResult {
        let mut text = String::new();
        bundle::input(Path::new(file))?.read_to_string(&mut text)?;
        // Parse data only. Never interpret a recorded line as a program.
        let commands: Vec<_> = text
            .lines()
            .filter_map(|s| {
                s.strip_prefix("git bisect ")
                    .or_else(|| s.strip_prefix("git-bisect "))
            })
            .map(editor::words)
            .collect::<Result<_, _>>()?;
        let (start, rest) = commands.split_first().ok_or("empty bisect log")?;
        if start.first().is_none_or(|s| s != "start") {
            return Err(error("bisect log has no start command"));
        }
        self.start(&start[1..])?;
        self.advance(false)?;
        for command in rest {
            let (term, args) = command.split_first().ok_or("invalid bisect log")?;
            self.mark(term, args)?;
        }
        if !rest.is_empty() {
            self.advance(false)?;
        }
        Ok(())
    }
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let (action, args) = args.split_first().ok_or_else(|| usage("bisect", SYN))?;
    let repo = open_here()?;
    let mut state = State::open(&repo)?;
    let active = state.read("START")?.is_some();
    match action.as_str() {
        "start" => {
            state.start(args)?;
            state.advance(false)?;
        }
        "reset" if args.len() <= 1 => return state.reset(args.first().map(String::as_str)),
        "log" if args.is_empty() => emit(
            state
                .read("LOG")?
                .ok_or_else(|| error("We are not bisecting."))?
                .as_bytes(),
        ),
        "replay" if args.len() == 1 => return state.replay(&args[0]),
        "terms" => {
            if state.read("TERMS")?.is_none() {
                return Err(error("no terms defined"));
            }
            let Terms { new, old } = &state.terms;
            match args.first().map(String::as_str) {
                Some("--term-new" | "--term-bad") => println!("{new}"),
                Some("--term-old" | "--term-good") => println!("{old}"),
                None => println!(
                    "Your current terms are '{old}' for the old state\nand '{new}' for the new state."
                ),
                _ => return Err(usage("bisect", SYN)),
            }
        }
        _ if !active => {
            return Err(Fail::Code(
                1,
                "You need to start by \"git bisect start\"".into(),
            ));
        }
        "run" => return state.test_command(args),
        "next" => {
            state.advance(true)?;
        }
        "visualize" | "view" => {
            let (bad, good, _) = state.endpoints()?;
            let mut log = args.to_vec();
            log.push(bad.ok_or("no new commit")?.to_hex());
            log.extend(good.iter().map(|id| format!("^{id}")));
            log.push("--".to_owned());
            return log::cmd_log(&log);
        }
        action => {
            state.mark(action, args)?;
            state.advance(false)?;
        }
    }
    Ok(())
}
