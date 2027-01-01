use super::*;

/// `mv [-f] [-k] [-n] [-v] <source>... <destination>` — renames a tracked file
/// or directory, or moves several into a directory, in the index and the work
/// tree. All are relative to the current directory; messages name them from the
/// work-tree root, as git's do.
///
/// The index keeps the entries as they are, so changes that were not staged are
/// not staged by this either. Every move is checked before any is made.
///
/// - `-f` overwrites an existing file;
/// - `-k` skips the moves that would fail;
/// - `-n` only prints what would be done, `-v` prints what is done.
pub(super) fn cmd_mv(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "mv [-v] [-f] [-n] [-k] <source> <destination>\n   \
                       or: git mv [-v] [-f] [-n] [-k] <source>... <destination-directory>";
    let (mut force, mut skip, mut dry_run, mut verbose) = (false, false, false, false);
    let mut only_paths = false;
    let mut paths = Vec::new();
    let args = split_flags(args, "fknv");
    for a in &args {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "-f" | "--force" => force = true,
            "-k" => skip = true,
            "-n" | "--dry-run" => dry_run = true,
            "-v" | "--verbose" => verbose = true,
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("mv", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    let Some((dst_arg, sources)) = paths.split_last().filter(|(_, s)| !s.is_empty()) else {
        return Err(usage("mv", SYN));
    };
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let locate = |arg: &[u8]| -> Result<Vec<u8>, Fail> {
        Ok(cwd.locate(arg).ok_or_else(|| cwd.outside(arg))?)
    };
    let text = |path: &[u8]| String::from_utf8_lossy(path).into_owned();
    // Existence checks look paths up without following links (as git's
    // `lstat`): `mv f link-to-dir` finds the link in the way rather than
    // moving `f` through it into the directory it points at.
    let wd = open_work_dir(&cwd.root)?;
    let index = repo.index()?;
    let dst = locate(dst_arg)?;
    let into_dir = spec_kind(&wd, &dst) == Some(FileType::Directory);
    if !into_dir && sources.len() > 1 {
        return Err(format!("destination '{}' is not a directory", lossy(dst_arg)).into());
    }

    // The sources as given, with their destinations, then the tracked files in
    // those that are directories: they move along with it, but are printed too.
    let mut moves: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for arg in sources {
        let mut src = locate(arg)?;
        let separator = |b: &u8| [b'/', std::path::MAIN_SEPARATOR as u8].contains(b);
        if arg.last().is_some_and(separator) && src.ends_with(b"/") {
            src.pop();
        }
        let to = if into_dir {
            let name = src.rsplit(|&b| b == b'/').next().unwrap_or(b"");
            let dir = dst.strip_suffix(b"/").unwrap_or(&dst);
            let slash = if dir.is_empty() { &b""[..] } else { b"/" };
            [dir, slash, name].concat()
        } else {
            dst.clone()
        };
        moves.push((src, to));
    }

    let mut out = Vec::new();
    let say_checking = |out: &mut Vec<u8>, src: &[u8], to: &[u8]| {
        out.extend_from_slice(&[b"Checking rename of '", src, b"' to '", to, b"'\n"].concat());
    };
    let mut listed: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut inside: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut warnings = Vec::new();
    let mut taken = BTreeSet::new();
    // Keeps the order in which git goes through them, for what `-n` prints.
    for (src, to) in moves {
        if dry_run {
            say_checking(&mut out, &src, &to);
        }
        let kind = spec_kind(&wd, &src).filter(|_| !src.is_empty());
        let is_dir = kind == Some(FileType::Directory);
        // What is there; a trailing `/` stands for a directory.
        let there = spec_kind(&wd, to.strip_suffix(b"/").filter(|_| is_dir).unwrap_or(&to));
        let entries = || index.entries.iter().filter(|e| e.path == src);
        let within = || {
            let dir = [&src[..], b"/"].concat();
            (index.entries.iter()).filter_map(move |e| e.path.strip_prefix(&dir[..]))
        };
        let gitlink = entries().find(|e| e.mode & 0o170000 == 0o160000);
        let mut overwrites = false;
        let why = if kind.is_none() {
            Some("bad source")
        } else if to == src || (to.starts_with(&src) && to[src.len()] == b'/') {
            Some("can not move directory into itself")
        } else if is_dir && gitlink.is_none() {
            if there.is_some() {
                Some("destination already exists")
            } else if within().next().is_none() {
                Some("source directory is empty")
            } else {
                None
            }
        } else if entries().next().is_none() {
            Some("not under version control")
        } else if entries().any(|e| e.stage != 0) {
            Some("conflicted")
        } else if let Some(there) = there {
            overwrites = force && there != FileType::Directory && gitlink.is_none();
            (!overwrites).then_some("destination exists")
        } else if !is_dir && to.ends_with(b"/") {
            Some("destination directory does not exist")
        } else {
            None
        };
        let to = match to.strip_suffix(b"/") {
            Some(t) if why.is_none() => t.to_vec(),
            _ => to,
        };
        let why = why.or_else(|| {
            (!taken.insert(to.clone())).then_some("multiple sources for the same target")
        });
        if let Some(why) = why {
            if skip {
                continue;
            }
            emit(&out);
            return Err(format!("{why}, source={}, destination={}", text(&src), text(&to)).into());
        }
        if !is_trackable(&to) {
            emit(&out);
            return Err(format!("invalid path '{}'", text(&to)).into());
        }
        if !can_move_repositories(&wd, &index, &src) {
            emit(&out);
            return Err(format!(
                "cannot move '{}': moving a submodule set up in .gitmodules is not supported",
                text(&src)
            )
            .into());
        }
        if overwrites && verbose {
            warnings.push(format!("warning: overwriting '{}'", text(&to)));
        }
        if is_dir && gitlink.is_none() {
            // Conflicted files have several entries.
            let names: BTreeSet<&[u8]> = within().collect();
            for name in names {
                inside.push((
                    [&src[..], b"/", name].concat(),
                    [&to[..], b"/", name].concat(),
                ));
            }
        }
        listed.push((src, to));
    }
    if dry_run {
        for (src, to) in &inside {
            say_checking(&mut out, src, to);
        }
    }
    for (src, _) in &listed {
        if let Some((dir, _)) =
            (listed.iter()).find(|(dir, _)| dir != src && parents(src).any(|p| p == dir))
        {
            emit(&out);
            return Err(format!(
                "cannot move both '{}' and its parent directory '{}'",
                text(src),
                text(dir)
            )
            .into());
        }
    }
    for w in warnings {
        eprintln!("{w}");
    }

    // Nothing makes the missing directories on the way to the destination, and
    // a symbolic link among them is not a way.
    const MISSING: &str = "destination directory does not exist";
    const NOT_DIR: &str = "destination is not a directory";
    let mut failed = None;
    let mut doable = Vec::new();
    for (src, to) in listed {
        let parent = parents(&to).last().unwrap_or(b"");
        let problem = match spec_kind(&wd, parent) {
            Some(FileType::Directory) => None,
            Some(_) => Some(NOT_DIR),
            None if check_beyond_symlink(&wd, "", &to).is_err() => {
                Some("the destination is beyond a symbolic link")
            }
            None if parents(&to)
                .any(|p| spec_kind(&wd, p).is_some_and(|k| k != FileType::Directory)) =>
            {
                Some(NOT_DIR)
            }
            None => Some(MISSING),
        };
        match problem {
            // Only the attempt itself fails in git, which `-n` does not make.
            Some(why) if !dry_run => {
                if !skip {
                    failed = Some(if why == MISSING || why == NOT_DIR {
                        format!("{why}, source={}, destination={}", text(&src), text(&to))
                    } else {
                        format!("renaming '{}' failed: {why}", text(&src))
                    });
                    break;
                }
                inside.retain(|(s, _)| !parents(s).any(|p| p == src));
            }
            _ => doable.push((src, to)),
        }
    }
    if let Some(why) = failed {
        emit(&out);
        return Err(why.into());
    }
    if verbose || dry_run {
        for (src, to) in doable.iter().chain(&inside) {
            out.extend_from_slice(&[b"Renaming ", &src[..], b" to ", to, b"\n"].concat());
        }
    }
    emit(&out);
    if !dry_run {
        // The source's directory stays, even when this empties it (as in git).
        // Whatever is at a destination was judged above; an index entry left there
        // by a file that is gone is no obstacle.
        repo.mv_all(&doable, true)?;
    }
    Ok(())
}

/// Whether the repositories tracked at or beneath `path` can simply be moved.
/// Not so if `.gitmodules` may record where they are, or if a `.git` file in
/// one points at its repository, which in turn points back.
fn can_move_repositories(wd: &WorkDir, index: &puregit::index::Index, path: &[u8]) -> bool {
    let mut modules = (index.entries.iter())
        .filter(|e| e.mode & 0o170000 == 0o160000 && under(&e.path, path))
        .peekable();
    if modules.peek().is_none() {
        return true;
    }
    spec_kind(wd, b".gitmodules").is_none()
        && modules.all(|e| spec_kind(wd, [&e.path[..], b"/.git"].concat()) != Some(FileType::File))
}
