use super::*;
use puregit::index::{EXT_SKIP_WORKTREE, Index};
use puregit::repository::Stage;

#[derive(Default)]
struct Options {
    messages: Vec<String>,
    trailers: Vec<String>,
    file: Option<String>,
    author: Option<String>,
    date: Option<String>,
    edit: Option<bool>,
    quiet: bool,
    allow_empty: bool,
    empty_message: bool,
    all: bool,
    patch: bool,
    amend: bool,
    no_post_rewrite: bool,
    no_verify: bool,
    reset_author: bool,
    signoff: bool,
    signing: signing::Request,
    include: bool,
    only: bool,
    paths: Vec<Vec<u8>>,
}

fn parse(args: &[Vec<u8>]) -> Result<Options, Fail> {
    const SYN: &str = "[-q] [--amend] [-a] [-s] [-m <msg> | -F <file>] [--] [<pathspec>...]";
    let mut opt = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == b"--" {
            opt.paths.extend(args.cloned());
            break;
        }
        if !arg.starts_with(b"-") {
            opt.paths.push(arg.clone());
            continue;
        }
        let mut next = || {
            let arg = args.next().ok_or_else(|| usage("commit", SYN))?;
            String::from_utf8(arg.clone())
                .map_err(|_| Fail::Fatal("invalid UTF-8 option value".into()))
        };
        let text = std::str::from_utf8(arg).map_err(|_| "invalid commit option")?;
        match text {
            "--message" => opt.messages.push(next()?),
            "--trailer" => opt.trailers.push(next()?),
            s if s.starts_with("--trailer=") => opt.trailers.push(s[10..].into()),
            "--file" => opt.file = Some(next()?),
            "--author" => opt.author = Some(next()?),
            "--date" => opt.date = Some(next()?),
            s if s.starts_with("--message=") => opt.messages.push(s[10..].into()),
            s if s.starts_with("--file=") => opt.file = Some(s[7..].into()),
            s if s.starts_with("--author=") => opt.author = Some(s[9..].into()),
            s if s.starts_with("--date=") => opt.date = Some(s[7..].into()),
            "--quiet" => opt.quiet = true,
            "--allow-empty" => opt.allow_empty = true,
            "--allow-empty-message" => opt.empty_message = true,
            "--no-edit" => opt.edit = Some(false),
            "--edit" => opt.edit = Some(true),
            "--amend" => opt.amend = true,
            "--no-verify" => opt.no_verify = true,
            "--verify" => opt.no_verify = false,
            "--no-post-rewrite" => opt.no_post_rewrite = true,
            "--gpg-sign" => opt.signing = signing::Request::Sign(String::new()),
            "--no-gpg-sign" => opt.signing = signing::Request::Off,
            s if s.starts_with("--gpg-sign=") => {
                opt.signing = signing::Request::Sign(s[11..].into())
            }
            "--signoff" => opt.signoff = true,
            "--no-signoff" => opt.signoff = false,
            "--reset-author" => opt.reset_author = true,
            "--all" => opt.all = true,
            "--patch" => opt.patch = true,
            "--include" => opt.include = true,
            "--only" => opt.only = true,
            s if !s.starts_with("--") && s.len() > 1 => {
                for (pos, ch) in s.char_indices().skip(1) {
                    match ch {
                        'n' => opt.no_verify = true,
                        'a' => opt.all = true,
                        'p' => opt.patch = true,
                        'q' => opt.quiet = true,
                        's' => opt.signoff = true,
                        'S' => {
                            opt.signing = signing::Request::Sign(s[pos + 1..].into());
                            break;
                        }
                        'e' => opt.edit = Some(true),
                        'i' => opt.include = true,
                        'o' => opt.only = true,
                        'm' | 'F' => {
                            let value = if pos + 1 == s.len() {
                                next()?
                            } else {
                                s[pos + 1..].into()
                            };
                            if ch == 'm' {
                                opt.messages.push(value)
                            } else {
                                opt.file = Some(value)
                            }
                            break;
                        }
                        _ => return Err(unknown_option("commit", s, SYN)),
                    }
                }
            }
            s => return Err(unknown_option("commit", s, SYN)),
        }
    }
    if opt.file.is_some() && !opt.messages.is_empty() {
        return Err("options '-m' and '-F' cannot be used together".into());
    }
    if opt.all && !opt.paths.is_empty() {
        return Err("paths '...' with -a does not make sense".into());
    }
    if (opt.all && (opt.only || opt.include)) || (opt.only && opt.include) {
        return Err("Only one of --include/--only/--all can be used.".into());
    }
    if opt.paths.is_empty() && (opt.include || opt.only && !opt.amend) {
        return Err("No paths with --include/--only does not make sense.".into());
    }
    if opt.reset_author && opt.author.is_some() {
        return Err("using both --reset-author and --author does not make sense".into());
    }
    Ok(opt)
}

fn select(
    repo: &Repository,
    opt: &Options,
    tip: Option<&Commit>,
    index: &mut Index,
) -> Result<Option<Index>, Fail> {
    let wd = open_work_dir(&work_tree(repo, "commit")?)?;
    let mut edits = BTreeMap::new();
    if opt.all {
        let options = puregit::status::StatusOptions::new()
            .with_renames(None)
            .with_untracked(puregit::status::UntrackedFiles::No)
            .with_ignore_submodules(Some(IgnoreSubmodules::Dirty));
        let status = puregit::status::status_with(repo, &options)?;
        for (path, now) in tracked_changes(repo, &wd, status.unstaged, status.unmerged) {
            let action = match now {
                Tracked::Submodule => add::gitlink(repo, &path)?,
                _ => Stage::File,
            };
            edits.insert(path, action);
        }
        repo.stage_paths(index, &edits)?;
        return Ok(None);
    }
    if opt.paths.is_empty() && !opt.only {
        return Ok(None);
    }
    let mut base = match tip {
        Some(c) => repo.index_from_tree(&c.tree)?,
        None => Index::new(repo.algo()),
    };
    if opt.paths.is_empty() {
        return Ok(Some(base));
    }
    let spec = Cwd::in_work_tree(repo)?.pathspec(&opt.paths)?;
    let known: BTreeMap<_, _> = base
        .entries
        .iter()
        .chain(&index.entries)
        .map(|e| (&e.path, e))
        .collect();
    for item in spec.included() {
        if !known.keys().any(|p| item.matches(p).is_some()) {
            return Err(Fail::Code(
                1,
                format!(
                    "error: pathspec '{}' did not match any file(s) known to git",
                    lossy(item.original())
                ),
            ));
        }
    }
    for (path, entry) in known {
        if !spec.matches(path) || entry.extended_flags & EXT_SKIP_WORKTREE != 0 {
            continue;
        }
        let action = if entry.mode == 0o160000 && wd.kind(path)? == Some(FileType::Directory) {
            add::gitlink(repo, path)?
        } else {
            Stage::File
        };
        edits.insert(path.clone(), action);
    }
    repo.stage_paths(index, &edits)?;
    if opt.include {
        return Ok(None);
    }
    base.entries.retain(|e| !edits.contains_key(&e.path));
    base.entries.extend(
        index
            .entries
            .iter()
            .filter(|e| edits.contains_key(&e.path))
            .cloned(),
    );
    Ok(Some(base))
}

fn author(repo: &Repository, opt: &Options, tip: Option<&Commit>) -> Result<Signature, Fail> {
    let mut sig = match tip {
        Some(previous) if opt.amend && !opt.reset_author => previous.author.clone(),
        _ => ident(repo, "AUTHOR")?,
    };
    if let Some(name) = &opt.author {
        if let Some((person, email)) = name
            .trim()
            .strip_suffix('>')
            .and_then(|s| s.split_once('<'))
            && !person.trim().is_empty()
            && !email.trim().is_empty()
            && !person.contains(['<', '>', '\n', '\r'])
            && !email.contains(['<', '>', '\n', '\r'])
        {
            sig.name = person.trim().as_bytes().to_vec();
            sig.email = email.trim().as_bytes().to_vec();
        } else {
            return Err(format!(
                "--author '{name}' is not 'Name <email>' and matches no existing author"
            )
            .into());
        }
    }
    if let Some(text) = &opt.date {
        (sig.time, sig.tz) = puregit::repository::identity::parse_git_date(text)
            .ok_or_else(|| format!("invalid date format: {text}"))?;
    }
    Ok(sig)
}

pub(super) fn signoff(message: &mut Vec<u8>, who: &Signature) {
    let line = [
        b"Signed-off-by: ".as_slice(),
        &who.name,
        b" <",
        &who.email,
        b">\n",
    ]
    .concat();
    // Git inserts trailers before any final comment block.
    let suffix = message
        .split_inclusive(|&b| b == b'\n')
        .rev()
        .take_while(|line| line.starts_with(b"#") || line.trim_ascii().is_empty())
        .map(<[u8]>::len)
        .sum::<usize>();
    let comments = message.split_off(message.len() - suffix);
    if message.ends_with(&line) {
        message.extend(comments);
        return;
    }
    let trailer = message
        .trim_ascii_end()
        .rsplit(|b| *b == b'\n')
        .next()
        .is_some_and(|last| {
            last.starts_with(b"(cherry picked from commit ")
                || last.iter().position(|b| *b == b':').is_some_and(|i| {
                    let (key, value) = (&last[..i], &last[i + 1..]);
                    !key.is_empty()
                        && key.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
                        && value.starts_with(b" ")
                })
        });
    if !trailer && !message.is_empty() {
        message.push(b'\n');
    }
    message.extend(line);
    message.extend(comments);
}

impl Options {
    fn editing(&self) -> bool {
        self.edit
            .unwrap_or(self.messages.is_empty() && self.file.is_none())
    }
}

// The path-only snapshot is distinct from both the installed index and
// the index that will be published. A hook may replace it with git add.
struct PartialIndex {
    dir: WorkDir,
    name: String,
}

impl Drop for PartialIndex {
    fn drop(&mut self) {
        let _ = self.dir.remove_file(self.name.as_bytes());
    }
}

fn message(
    repo: &Repository,
    opt: &Options,
    tip: Option<&Commit>,
    committer: &Signature,
    hooks: &hooks::Hooks<'_>,
) -> Result<Vec<u8>, Fail> {
    use std::io::Read;
    let gitdir = WorkDir::open(repo.git_dir())?;
    let editing = opt.editing();
    let raw = if let Some(file) = &opt.file {
        if file == "-" {
            let mut bytes = Vec::new();
            std::io::stdin().read_to_end(&mut bytes)?;
            bytes
        } else {
            let path = Path::new(file);
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let leaf = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("missing message file")?;
            WorkDir::open(parent)?
                .read_file(leaf.as_bytes())?
                .ok_or_else(|| format!("could not read log file '{file}'"))?
        }
    } else if !opt.messages.is_empty() {
        clean_message(&opt.messages)
    } else if opt.amend {
        tip.ok_or("You have nothing to amend.")?.message.clone()
    } else {
        gitdir
            .read_file(b"MERGE_MSG")?
            .or(gitdir.read_file(b"SQUASH_MSG")?)
            .unwrap_or_default()
    };
    let replay = opt.messages.is_empty()
        && opt.file.is_none()
        && (gitdir.kind(b"CHERRY_PICK_HEAD")?.is_some() || gitdir.kind(b"REVERT_HEAD")?.is_some());
    let mut message = clean_prepared(&raw, replay);
    if opt.signoff {
        signoff(&mut message, committer);
    }
    if !opt.trailers.is_empty() {
        message = trailers::append(repo, &message, &opt.trailers)?;
    }
    if editing {
        message.extend_from_slice(b"\n# Please enter the commit message for your changes. Lines starting\n# with '#' will be ignored, and an empty message aborts the commit.\n");
    }
    gitdir.write_file(b"COMMIT_EDITMSG", &message, false)?;
    let path = repo.git_dir().join("COMMIT_EDITMSG");
    let arg = hooks.relative(&path).as_os_str();
    let mut args = vec![arg];
    if !opt.messages.is_empty() || opt.file.is_some() {
        args.push("message".as_ref());
    } else if opt.amend {
        args.push("commit".as_ref());
        args.push("HEAD".as_ref());
    } else if gitdir.kind(b"MERGE_MSG")?.is_some() {
        args.push("merge".as_ref());
    } else if gitdir.kind(b"SQUASH_MSG")?.is_some() {
        args.push("squash".as_ref());
    } else if replay {
        args.push("commit".as_ref());
        args.push("CHERRY_PICK_HEAD".as_ref());
    }
    let prepared = hooks.check("prepare-commit-msg", &args, None)?;
    if editing {
        super::editor::run(Some(repo), &path)?;
    }
    let verified = !opt.no_verify && hooks.check("commit-msg", &[arg], None)?;
    if editing || prepared || verified {
        let edited = gitdir
            .read_file(b"COMMIT_EDITMSG")?
            .ok_or("commit message file missing")?;
        message = clean_prepared(&edited, editing);
    }
    if message.contains(&0) {
        return Err("a NUL byte in commit log message not allowed.".into());
    }
    if message.is_empty() && !opt.empty_message {
        return Err(Fail::Code(
            1,
            "Aborting commit due to empty commit message.".into(),
        ));
    }
    Ok(message)
}

pub(super) fn cmd_commit(args: &[Vec<u8>]) -> CmdResult {
    let mut opt = parse(args)?;
    let repo = open_here()?;
    work_tree(&repo, "commit")?;
    let merging = repo.merge_state()?.is_some();
    let picking = WorkDir::open(repo.git_dir())?
        .read_file(b"CHERRY_PICK_HEAD")?
        .map(|data| ObjectId::from_hex(repo.algo(), lossy(&data).trim()))
        .transpose()?;
    if picking.is_some() && opt.amend {
        return Err("You are in the middle of a cherry-pick -- cannot amend.".into());
    }
    if picking.is_some() && !opt.paths.is_empty() && !opt.include {
        return Err("cannot do a partial commit during a cherry-pick.".into());
    }
    if merging && opt.amend {
        return Err("You are in the middle of a merge -- cannot amend.".into());
    }
    if merging && !opt.paths.is_empty() && !opt.include {
        return Err("cannot do a partial commit during a merge.".into());
    }
    if opt.patch && (opt.all || opt.include || opt.only) {
        return Err("cannot combine --patch with --all, --include or --only".into());
    }
    let mut lock = (opt.patch || opt.all || !opt.paths.is_empty())
        .then(|| repo.lock_index())
        .transpose()?;
    let initial = repo.index()?;
    if !opt.all {
        refuse_unmerged(&repo, &initial)?;
    }
    let parent = match repo.head_id() {
        Ok(id) => Some(id),
        Err(puregit::Error::NotFound(_)) => None,
        Err(e) => return Err(e.into()),
    };
    let tip = parent
        .as_ref()
        .map(|id| read_commit(&repo, id))
        .transpose()?;
    if opt.amend && tip.is_none() {
        return Err("You have nothing to amend.".into());
    }
    let mut author = author(&repo, &opt, tip.as_ref())?;
    if let Some(id) = picking
        && !opt.reset_author
    {
        let original = read_commit(&repo, &id)?.author;
        if opt.author.is_none() {
            author.name = original.name;
            author.email = original.email;
        }
        if opt.date.is_none() {
            author.time = original.time;
            author.tz = original.tz;
        }
    }
    let committer = repo.identity(Role::Committer)?;
    let mut index = if opt.patch {
        let mut selection = vec![b"-p".to_vec(), b"--".to_vec()];
        selection.append(&mut opt.paths);
        match interactive::prepare(&repo, "add", &selection)? {
            Some(index) => index,
            None => initial,
        }
    } else {
        initial
    };
    let mut selected = select(&repo, &opt, tip.as_ref(), &mut index)?;
    let mut hooks = hooks::Hooks::new(&repo)?;
    hooks.commit(&author, opt.editing());
    let index_path = repo.git_path("index");
    let mut hook_path = index_path.clone();
    let mut partial = None;
    if let Some(lock) = lock.as_mut() {
        lock.prepare(&index)?;
        if let Some(snapshot) = selected.as_ref() {
            if (!opt.no_verify
                && (hooks.installed("pre-commit")? || hooks.installed("commit-msg")?))
                || hooks.installed("prepare-commit-msg")?
            {
                let dir = WorkDir::open(repo.git_dir())?;
                let name = format!("next-index-{}", std::process::id());
                let mut file = dir.create_new(name.as_bytes(), &[], false)?;
                hook_path = repo.git_dir().join(&name);
                partial = Some(PartialIndex { dir, name });
                file.write_all(&snapshot.serialize())?;
            }
        } else {
            hook_path.as_mut_os_string().push(".lock");
        }
    }
    hooks.index(&hook_path);
    if !opt.no_verify && hooks.check("pre-commit", &[], None)? {
        // Re-read only after running a hook. In particular a failed or
        // missing temporary index must never turn into an empty tree.
        let dir = WorkDir::open(hook_path.parent().ok_or("invalid index path")?)?;
        let name = path_bytes(Path::new(
            hook_path.file_name().ok_or("invalid index path")?,
        ));
        let data = dir.read_file(&name)?;
        if let Some(data) = data {
            selected = Some(repo.expand_index(repo.parse_index(&data)?)?);
        } else if lock.is_some() || !index.entries.is_empty() {
            return Err("index disappeared during pre-commit hook".into());
        }
    }
    let snapshot = selected.as_ref().unwrap_or(&index);
    let tree = puregit::tree_builder::write_tree_from_index(repo.objects(), snapshot)?;
    let parent_tree = if opt.amend {
        tip.as_ref()
            .and_then(|t| t.parents.first())
            .map(|p| read_commit(&repo, p).map(|c| c.tree))
            .transpose()?
    } else {
        tip.as_ref().map(|t| t.tree)
    };
    let multiple = merging || opt.amend && tip.as_ref().is_some_and(|t| t.parents.len() > 1);
    if !multiple
        && !opt.allow_empty
        && (parent_tree == Some(tree) || (parent_tree.is_none() && snapshot.entries.is_empty()))
    {
        let config = StatusConfig::load(&repo);
        let options = config.options()?;
        let report = puregit::status::status_with(&repo, &options)?;
        let mut view = config.view(&repo)?;
        view.commit = true;
        emit(&view.long(&repo, &report, options.untracked)?);
        return Err(Fail::Code(1, String::new()));
    }
    let message = message(&repo, &opt, tip.as_ref(), &committer.signature, &hooks)?;
    drop(partial);
    let who = identity_notes(
        &repo,
        &author,
        &committer,
        opt.date.is_some() || (opt.amend || picking.is_some()) && !opt.reset_author,
    )?;
    let cfg = repo.effective_config()?;
    let key = opt.signing.key(&cfg, "commit")?;
    let id = rerere::commit(&repo, || {
        repo.commit_snapshot_with_signer(
            tree,
            parent,
            opt.amend,
            &message,
            (author, committer.signature),
            |commit| {
                key.as_ref()
                    .map(|k| signing::sign(&repo, &cfg, k, &commit.committer, &commit.serialize()))
                    .transpose()
            },
        )
    })?;
    if let Some(lock) = lock {
        lock.publish()?;
    }
    hooks.index(&index_path);
    hooks.notify("post-commit", &[], None);
    if opt.amend
        && !opt.no_post_rewrite
        && let Some(old) = parent
    {
        notes::after_rewrite(&repo, "amend", &[(old, id)]);
    }
    stash::finish_auto(&repo, true, false)?;
    if !opt.quiet {
        summary(
            &repo,
            &id,
            parent_tree.as_ref(),
            &tree,
            &message,
            &who,
            multiple,
        )?;
    }
    Ok(())
}

pub(super) fn summary(
    repo: &Repository,
    id: &ObjectId,
    parent_tree: Option<&ObjectId>,
    tree: &ObjectId,
    message: &[u8],
    who: &[u8],
    multiple: bool,
) -> CmdResult {
    let label = match head_branch(repo) {
        Some(b) => b.strip_prefix("refs/heads/").unwrap_or(&b).to_string(),
        None => "detached HEAD".to_string(),
    };
    let root = if parent_tree.is_none() {
        " (root-commit)"
    } else {
        ""
    };
    let subject = subject_of(message);
    let mut out = format!("[{label}{root} {}] {subject}\n", abbrev(repo, id)).into_bytes();
    out.extend_from_slice(who);
    if !multiple {
        let formats = Formats {
            shortstat: true,
            summary: true,
            ..Formats::NONE
        };
        out.extend(tree_stat(repo, parent_tree, tree, formats)?);
    }
    emit(&out);
    Ok(())
}

/// Fails, listing them, if there are unresolved conflicts to commit.
fn refuse_unmerged(repo: &Repository, index: &Index) -> CmdResult {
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
pub(super) fn identity_notes(
    repo: &Repository,
    author: &Signature,
    committer: &puregit::repository::identity::Identity,
    show_date: bool,
) -> Result<Vec<u8>, Fail> {
    let mut out = Vec::new();
    let note = |out: &mut Vec<u8>, what: &str, who: &Signature| {
        out.extend_from_slice(what.as_bytes());
        out.extend_from_slice(&[&who.name[..], b" <", &who.email, b">\n"].concat());
    };
    let who = &committer.signature;
    if (&author.name, &author.email) != (&who.name, &who.email) {
        note(&mut out, " Author: ", author);
    }
    if show_date {
        out.extend_from_slice(format!(" Date: {}\n", fmt_date(author)).as_bytes());
    }
    if committer.explicit {
        return Ok(out);
    }
    note(&mut out, " Committer: ", who);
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
