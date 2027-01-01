use super::*;

/// `add [-A | -u | --renormalize] [-f] [-n] [-N] [-v] <pathspec>...` — stages files, or their
/// deletion. Pathspecs are relative to the current directory; `-A` and `-u`
/// without any stage the whole work tree, wherever they are run from.
///
/// - `-u` touches tracked files only;
/// - `--renormalize` does so as well, and stages them all as if they were new,
///   for when the settings or attributes about line endings have changed;
/// - `-f` also adds ignored files;
/// - `-N` records only that new files will be added, not their content;
/// - `-n` stages nothing and, like `-v`, prints what is (or would be) done.
///
/// A pathspec that matches nothing is an error, and then nothing is staged.
/// Naming an ignored file is one as well (exit 1), but the other files are
/// staged all the same.
pub(super) fn cmd_add(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "add [<options>] [--] <pathspec>...";
    let (mut all, mut update, mut force) = (false, false, false);
    let (mut dry_run, mut verbose, mut intent) = (false, false, false);
    let mut renormalize = false;
    let mut only_paths = false;
    let mut paths = Vec::new();
    let args = split_flags(args, "AufnvN");
    for a in &args {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "-A" | "--all" => all = true,
            "-u" | "--update" => update = true,
            "--renormalize" => renormalize = true,
            "-f" | "--force" => force = true,
            "-n" | "--dry-run" => dry_run = true,
            "-v" | "--verbose" => verbose = true,
            "-N" | "--intent-to-add" => intent = true,
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("add", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    if all && update {
        return Err("options '-u/--update' and '-A/--all' cannot be used together".into());
    }
    let update = update || renormalize;
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let spec = cwd.pathspec(&paths)?;
    if paths.is_empty() && !all && !update {
        eprintln!("Nothing specified, nothing added.");
        if advice(&repo, "addEmptyPathspec")? {
            eprintln!(
                "hint: Maybe you wanted to say 'git add .'?\n\
                 hint: Disable this message with \
                 \"git config set advice.addEmptyPathspec false\""
            );
        }
        return Ok(());
    }
    let wd = open_work_dir(&cwd.root)?;
    let index = repo.index()?;
    let tracked: BTreeMap<&[u8], u32> = index
        .entries
        .iter()
        .map(|e| (&e.path[..], e.mode))
        .collect();
    let is_gitlink = |mode: u32| mode & 0o170000 == 0o160000;

    // Of a submodule only the commit it is at can be staged.
    let mut options = puregit::status::StatusOptions::new()
        .with_renames(None)
        .with_ignore_submodules(Some(IgnoreSubmodules::Dirty));
    options.untracked = if update {
        puregit::status::UntrackedFiles::No
    } else {
        puregit::status::UntrackedFiles::All
    };
    let status = puregit::status::status_with(&repo, &options)?;
    // What is there to add: files, and other repositories (ending in `/`).
    let mut untracked: BTreeSet<Vec<u8>> = status.untracked.into_iter().collect();
    if force && !update {
        list_untracked(&wd, b"", &spec, &tracked, &mut untracked)?;
    }

    // Everything is looked at before anything is staged.
    let ignore = repo.ignore()?;
    let mut ignored = BTreeSet::new();
    let mut unchanged = Vec::new();
    for item in spec.included() {
        let arg = String::from_utf8_lossy(item.original());
        let found = item.path().is_empty()
            || tracked.keys().any(|p| item.matches(p).is_some())
            || untracked.iter().any(|p| item.matches(p).is_some());
        let mut on_disk = None;
        if item.is_plain() {
            let path = item.path().strip_suffix(b"/").unwrap_or(item.path());
            check_beyond_symlink(&wd, &arg, path)?;
            if let Some(module) =
                parents(path).find(|d| tracked.get(d).is_some_and(|m| is_gitlink(*m)))
            {
                let module = String::from_utf8_lossy(module);
                return Err(format!("Pathspec '{arg}' is in submodule '{module}'").into());
            }
            // Looked up without following links, as git's `lstat`. Resolving
            // `..` in `:(top)` paths is not for us, so there is none to find.
            let plain = item.path().is_empty()
                || pathspec::normalize(b"", item.path()).is_some_and(|(p, _)| p == item.path());
            on_disk = if plain {
                spec_kind(&wd, item.path())
            } else {
                None
            };
        }
        if let Some(kind) = on_disk
            && !force
        {
            // The outermost ignored directory on the way counts, if any.
            let path = item.path().strip_suffix(b"/").unwrap_or(item.path());
            let hit = (parents(path).map(|d| (d, true)))
                .chain([(path, kind == FileType::Directory)])
                .find(|(p, is_dir)| ignore.is_path_ignored(p, *is_dir))
                .filter(|(p, _)| !tracked.contains_key(p));
            if let Some((hit, _)) = hit {
                ignored.insert(hit.to_vec());
            }
        }
        if !found && update && on_disk.is_some() {
            return Err(Fail::Code(
                128,
                format!("error: pathspec '{arg}' did not match any file(s) known to git"),
            ));
        }
        if !found && on_disk.is_none() {
            return Err(format!("pathspec '{arg}' did not match any files").into());
        }
        if matches!(on_disk, Some(FileType::File | FileType::Symlink))
            && tracked.contains_key(item.path())
        {
            unchanged.push(item.path().to_vec());
        }
    }

    // The tracked files first, then the new ones, as git goes about it.
    let mut changed = tracked_changes(&repo, &wd, status.unstaged, status.unmerged);
    if renormalize {
        for e in index.entries.iter().filter(|e| e.stage == 0) {
            let kind = spec_kind(&wd, &e.path);
            if matches!(kind, Some(FileType::File | FileType::Symlink)) {
                changed.entry(e.path.clone()).or_insert(Tracked::File);
            }
        }
    }
    changed.retain(|p, _| spec.matches(p));
    untracked.retain(|p| spec.matches(p) && !tracked.contains_key(&p[..]));

    let mut out = Vec::new();
    let mut say = |verb: &str, path: &[u8]| {
        if verbose || dry_run {
            out.extend_from_slice(format!("{verb} '").as_bytes());
            out.extend_from_slice(path);
            out.extend_from_slice(b"'\n");
        }
    };
    let mut stage = || -> CmdResult {
        for (path, now) in &changed {
            let gone = *now == Tracked::Gone;
            say(if gone { "remove" } else { "add" }, path);
            // With `-N`, the changes to a file already tracked are left alone.
            if !dry_run && (gone || !intent) {
                match now {
                    Tracked::Submodule => add_repository(&repo, path)?,
                    Tracked::File if renormalize => {
                        repo.renormalize_path(path)?;
                    }
                    _ => add_file(&repo, path)?,
                }
            }
        }
        for path in &unchanged {
            // Nothing to stage, but the file's times are recorded anew.
            if !dry_run && !intent && !changed.contains_key(path) && spec.matches(path) {
                add_file(&repo, path)?;
            }
        }
        for path in &untracked {
            say("add", path);
            if dry_run {
                continue;
            }
            // A file cannot be tracked along with files beneath it.
            let above = parents(path).filter(|d| tracked.contains_key(d));
            let mut dir = path.strip_suffix(b"/").unwrap_or(path).to_vec();
            dir.push(b'/');
            let beneath = tracked
                .range::<[u8], _>((Bound::Included(&dir[..]), Bound::Unbounded))
                .map(|(p, _)| *p)
                .take_while(|p| p.starts_with(&dir));
            for other in above.chain(beneath) {
                drop_entry(&repo, other)?;
            }
            match path.strip_suffix(b"/") {
                Some(module) => {
                    add_repository(&repo, module)?;
                    eprintln!(
                        "warning: adding embedded git repository: {}",
                        String::from_utf8_lossy(module)
                    );
                }
                None if intent => add_intent(&repo, path)?,
                None => add_file(&repo, path)?,
            }
        }
        Ok(())
    };
    let result = stage();
    if result.is_err() && !dry_run {
        // As if nothing had been staged before the file that cannot be.
        repo.write_index(&index)?;
    }
    emit(&out);
    result?;
    if ignored.is_empty() {
        return Ok(());
    }
    let mut msg = b"The following paths are ignored by one of your .gitignore files:\n".to_vec();
    for path in &ignored {
        msg.extend_from_slice(path);
        msg.push(b'\n');
    }
    if advice(&repo, "addIgnoredFile")? {
        msg.extend_from_slice(
            b"hint: Use -f if you really want to add them.\n\
              hint: Disable this message with \"git config set advice.addIgnoredFile false\"\n",
        );
    }
    emit_err(&msg);
    Err(Fail::Code(1, String::new()))
}

/// What there is now where a file or submodule was tracked, and changed.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Tracked {
    File,
    Submodule,
    Gone,
}

/// What `add` and `commit -a` are to stage of the tracked files, given what
/// `status` has found: a conflict is resolved with whatever is there now.
pub(super) fn tracked_changes(
    repo: &Repository,
    wd: &WorkDir,
    unstaged: Vec<puregit::status::FileChange>,
    unmerged: Vec<puregit::status::UnmergedPath>,
) -> BTreeMap<Vec<u8>, Tracked> {
    let mut changed = BTreeMap::new();
    for change in unstaged {
        let now = if change.kind == puregit::status::ChangeKind::Deleted {
            Tracked::Gone
        } else if change.submodule.is_some() {
            Tracked::Submodule
        } else {
            // An intent-to-add file counts as added in the work tree.
            Tracked::File
        };
        changed.insert(change.path, now);
    }
    for path in unmerged.into_iter().map(|u| u.path) {
        let now = match spec_kind(wd, &path) {
            Some(FileType::File | FileType::Symlink) => Tracked::File,
            Some(FileType::Directory) if submodule_head(repo, &path).is_some() => {
                Tracked::Submodule
            }
            _ => Tracked::Gone,
        };
        changed.insert(path, now);
    }
    changed
}

/// Collects the files beneath the directory `dir` that are not tracked, ignored
/// or not, as far as `spec` could select them. A directory with a repository of
/// its own is one entry, ending in `/`.
fn list_untracked(
    wd: &WorkDir,
    dir: &[u8],
    spec: &Pathspec,
    tracked: &BTreeMap<&[u8], u32>,
    out: &mut BTreeSet<Vec<u8>>,
) -> CmdResult {
    let entries = if dir.is_empty() {
        wd.list_root()?
    } else {
        wd.list_dir(dir)?
    };
    for (name, kind) in entries {
        if name.eq_ignore_ascii_case(b".git") {
            continue;
        }
        let mut path = dir.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&name);
        match kind {
            FileType::Directory if tracked.contains_key(&path[..]) => {}
            FileType::Directory if wd.kind(&[&path[..], b"/.git"].concat())?.is_some() => {
                path.push(b'/');
                out.insert(path);
            }
            FileType::Directory if spec.may_match_beneath(&path) => {
                list_untracked(wd, &path, spec, tracked, out)?;
            }
            FileType::File | FileType::Symlink if !tracked.contains_key(&path[..]) => {
                out.insert(path);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Stages the file `path` as it is in the work tree, or its deletion.
pub(super) fn add_file(repo: &Repository, path: &[u8]) -> CmdResult {
    check_trackable(path)?;
    repo.add_path_bytes(path)?;
    Ok(())
}

/// Fails, as `add` does, for a path that cannot be in the index.
fn check_trackable(path: &[u8]) -> CmdResult {
    if !is_trackable(path) {
        let name = lossy(path);
        return Err(Fail::Code(
            128,
            format!(
                "error: invalid path '{name}'\n\
                 error: unable to add '{name}' to index\n\
                 fatal: adding files failed"
            ),
        ));
    }
    Ok(())
}

/// Whether `path` may be in the index at all (see
/// [`puregit::object::tree::is_safe_path_component`]).
pub(super) fn is_trackable(path: &[u8]) -> bool {
    path.split(|&b| b == b'/')
        .all(puregit::object::tree::is_safe_path_component)
}

/// Removes `path` from the index, whatever the work tree has there.
fn drop_entry(repo: &Repository, path: &[u8]) -> CmdResult {
    let mut index = repo.index()?;
    index.entries.retain(|e| e.path != path);
    repo.write_index(&index)?;
    Ok(())
}

/// Replaces the index entry for `path` by one with this mode, id and extended
/// flags that says nothing about the file in the work tree.
fn set_entry(repo: &Repository, path: &[u8], mode: u32, id: ObjectId, flags: u16) -> CmdResult {
    let mut index = repo.index()?;
    index.entries.retain(|e| e.path != path);
    index.entries.push(puregit::index::IndexEntry {
        ctime: (0, 0),
        mtime: (0, 0),
        dev: 0,
        ino: 0,
        mode,
        uid: 0,
        gid: 0,
        size: 0,
        id,
        stage: 0,
        assume_valid: false,
        extended_flags: flags,
        path: path.to_vec(),
    });
    repo.write_index(&index)?;
    Ok(())
}

/// Records that the new file `path` will be added later (`add -N`): an entry
/// with its mode and the id of the empty blob, flagged as intent-to-add.
fn add_intent(repo: &Repository, path: &[u8]) -> CmdResult {
    check_trackable(path)?;
    // Only the mode of the file matters, not whether its content can be stored.
    let Some(file) = open_work_dir(&work_tree(repo, "add")?)?.read(path)? else {
        return Ok(());
    };
    let empty = puregit::hash::hash_object(repo.algo(), ObjectType::Blob, b"");
    let flags = puregit::index::EXT_INTENT_TO_ADD;
    set_entry(repo, path, mode_num(file.mode), empty, flags)
}

/// The commit checked out in the repository at the work-tree directory `path`.
/// `None` if there is no repository right there, or it has no commit.
fn submodule_head(repo: &Repository, path: &[u8]) -> Option<ObjectId> {
    repo.submodule(path)?.head_id().ok()
}

/// Stages the repository at `path` as a submodule: the commit it is at, not its
/// files.
pub(super) fn add_repository(repo: &Repository, path: &[u8]) -> CmdResult {
    let Some(head) = submodule_head(repo, path) else {
        let shown = String::from_utf8_lossy(path);
        return Err(Fail::Code(
            128,
            format!(
                "error: '{shown}/' does not have a commit checked out\n\
                 error: unable to index file '{shown}/'\n\
                 fatal: adding files failed"
            ),
        ));
    };
    set_entry(repo, path, 0o160000, head, 0)
}
