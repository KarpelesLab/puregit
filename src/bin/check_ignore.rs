use super::*;

/// `check-ignore <path>...` — prints each path that the repository's ignore
/// rules (`core.excludesFile`, `info/exclude`, and every `.gitignore`) exclude,
/// and exits 1 when none is. Paths are relative to the current directory and
/// are printed as given (quoted like any other path). They are names, not
/// patterns: of all pathspec magic only `:(top)` has a meaning here. A path
/// that is a directory on disk (or is written with a trailing `/`) is checked
/// as a directory; like git, a symbolic link to a directory is a link, not a
/// directory, and is never followed.
pub(super) fn cmd_check_ignore(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "check-ignore [<options>] <pathname>...";
    let mut paths = Vec::new();
    for a in args {
        match &lossy(a)[..] {
            "--" => {}
            s if s.starts_with('-') => return Err(unknown_option("check-ignore", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    if paths.is_empty() {
        return Err(Fail::Fatal("no path specified".into()));
    }
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let wd = open_work_dir(&cwd.root)?;
    // Every path is checked before anything is printed, as in git.
    let mut specs = Vec::new();
    for (p, item) in paths.iter().zip(cwd.pathspec(&paths)?.items()) {
        let magic = item.magic();
        for (used, name) in [
            (magic.exclude, "'exclude' (mnemonic: '!')"),
            (magic.literal, "'literal'"),
            (magic.glob, "'glob'"),
            (magic.icase, "'icase'"),
        ] {
            if used {
                return Err(format!(
                    "{}: pathspec magic not supported by this command: {name}",
                    lossy(p)
                )
                .into());
            }
        }
        check_beyond_symlink(&wd, &lossy(p), item.path())?;
        specs.push((*p, item.path().to_vec()));
    }
    let ignore = repo.ignore()?;
    let mut any = false;
    for (p, spec) in &specs {
        let is_dir = spec.ends_with(b"/") || spec_kind(&wd, spec) == Some(FileType::Directory);
        if ignore.is_path_ignored(spec, is_dir) {
            println!("{}", quote_path(p));
            any = true;
        }
    }
    if any {
        Ok(())
    } else {
        Err(Fail::Code(1, String::new()))
    }
}
