//! Remove selected untracked paths. Build the complete removal list first.
//! A collapsed directory in the output is removed only after its individual
//! children, so entries that appear after the walk are left alone.
use super::*;

#[derive(Default)]
struct Options {
    dry: bool,
    force: usize,
    quiet: bool,
    dirs: bool,
    ignored: bool,
    all: bool,
    excludes: Vec<Vec<u8>>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    File,
    Directory,
    Repository,
    Skip,
}

pub(super) fn run(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "[-d] [-f] [-n] [-q] [-e <pattern>] [-x | -X] [--] [<pathspec>...]";
    let args = split_flags(args, "dfnqxX");
    let mut args = args.iter();
    let mut opts = Options::default();
    let mut paths = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_slice() {
            b"--" => {
                paths.extend(args);
                break;
            }
            b"-f" | b"--force" => opts.force += 1,
            b"-n" | b"--dry-run" => opts.dry = true,
            b"-q" | b"--quiet" => opts.quiet = true,
            b"-d" => opts.dirs = true,
            b"-x" => opts.all = true,
            b"-X" => opts.ignored = true,
            b"-e" | b"--exclude" => opts
                .excludes
                .push(args.next().ok_or_else(|| usage("clean", SYN))?.clone()),
            s if s.starts_with(b"--exclude=") => opts.excludes.push(s[10..].to_vec()),
            s if s.starts_with(b"-e") => opts.excludes.push(s[2..].to_vec()),
            s if s.starts_with(b"-") => return Err(unknown_option("clean", &lossy(s), SYN)),
            _ => paths.push(arg),
        }
    }
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let config = repo.effective_config()?;
    if opts.all && opts.ignored {
        return Err("options '-x' and '-X' cannot be used together".into());
    }
    if !opts.dry && opts.force == 0 && config.get_bool("clean", None, "requireforce") != Some(false)
    {
        return Err("clean.requireForce is true and -f not given: refusing to clean".into());
    }
    let spec = cwd.pathspec(&paths)?.or_beneath(&cwd.prefix);
    opts.dirs |= !paths.is_empty();
    let wd = WorkDir::open(&cwd.root)?;
    // Hold the index stable while deciding which paths can be removed.
    let _lock = (!opts.dry).then(|| repo.lock_index()).transpose()?;
    let actions = plan(&repo, &cwd, &wd, &spec, &opts)?;
    let mut failed = false;
    if !opts.dry {
        for (path, action) in actions.iter().rev() {
            let result = match action {
                Action::Skip => continue,
                Action::File => wd.remove_file(path).map(|_| true),
                Action::Directory => wd.remove_empty_dir(path),
                Action::Repository => wd.remove_dir_all(path).map(|_| true),
            };
            if !matches!(result, Ok(true)) {
                eprintln!(
                    "warning: failed to remove {}",
                    quote_path(&cwd.relative(path))
                );
                failed = true;
            }
        }
    }
    if !opts.quiet && !failed {
        let mut lines = BTreeMap::new();
        for (path, action) in &actions {
            if parents(path).any(|dir| actions.get(dir) == Some(&Action::Directory)) {
                continue;
            }
            let verb = match (opts.dry, action) {
                (true, Action::Skip) => "Would skip repository",
                (false, Action::Skip) => "Skipping repository",
                (true, _) => "Would remove",
                (false, _) => "Removing",
            };
            let mut name = cwd.relative(path);
            let mut key = path.clone();
            if matches!(action, Action::Directory | Action::Repository) {
                name.push(b'/');
                key.push(b'/');
            }
            lines.insert(key, format!("{verb} {}\n", quote_path(&name)));
        }
        for line in lines.into_values() {
            emit(line.as_bytes());
        }
    }
    if failed {
        return Err(Fail::Code(1, String::new()));
    }
    Ok(())
}

fn plan(
    repo: &Repository,
    cwd: &Cwd,
    wd: &WorkDir,
    spec: &Pathspec,
    opts: &Options,
) -> Result<BTreeMap<Vec<u8>, Action>, Fail> {
    let fold = repo
        .effective_config()?
        .get_bool("core", None, "ignorecase")
        == Some(true);
    let key = |path: &[u8]| {
        if fold {
            path.to_ascii_lowercase()
        } else {
            path.to_vec()
        }
    };
    let index = repo.index()?;
    let tracked: BTreeSet<_> = index.entries.iter().map(|e| key(&e.path)).collect();
    let ancestors: BTreeSet<_> = tracked.iter().flat_map(|p| parents(p)).collect();
    let mut ignore = if opts.all {
        puregit::ignore::Ignore::new()
    } else {
        repo.ignore()?
    };
    for pattern in &opts.excludes {
        ignore.add_bytes(pattern);
    }
    let mut actions = BTreeMap::new();
    let mut dirs = Vec::new();
    let mut keep = BTreeSet::new();
    let mut stack = vec![Vec::new()];
    let gitdirs = [repo.git_dir(), repo.common_dir()]
        .into_iter()
        .filter_map(|p| p.strip_prefix(&cwd.root).ok())
        .map(|p| key(&path_bytes(p)))
        .collect::<BTreeSet<_>>();
    while let Some(dir) = stack.pop() {
        let contents = if dir.is_empty() {
            wd.list_root()?
        } else {
            wd.list_dir(&dir)?
        };
        if opts.ignored && contents.is_empty() && !ignore.is_ignored_dir(&dir) {
            keep.insert(dir.clone());
        }
        for (name, kind) in contents {
            let mut path = dir.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend(name);
            let file = key(&path);
            let directory = kind == FileType::Directory;
            let leads = ancestors.contains(&file[..]);
            if !is_trackable(&path)
                || gitdirs.contains(&file)
                || tracked.contains(&file)
                || (!directory && leads)
                || spec.excludes(&path)
            {
                keep.insert(dir.clone());
                continue;
            }
            let ignored = ignore.is_path_ignored(&path, directory);
            if ignored && (!opts.ignored || (directory && !opts.dirs)) {
                keep.insert(dir.clone());
                continue;
            }
            let matches = spec.matches(&path) && ignored == opts.ignored;
            if !directory {
                if matches && matches!(kind, FileType::File | FileType::Symlink) {
                    actions.insert(path, Action::File);
                } else {
                    keep.insert(dir.clone());
                }
                continue;
            }
            if !spec.may_match_beneath(&path) || (!leads && !opts.dirs && !opts.ignored) {
                keep.insert(dir.clone());
                continue;
            }
            let inside = cwd.prefix.starts_with(&[path.as_slice(), b"/"].concat());
            let removable = !leads && !inside && matches && opts.dirs;
            if wd.kind(&[path.as_slice(), b"/.git"].concat())?.is_some() {
                if removable
                    && opts.force >= 2
                    && opts.excludes.is_empty()
                    && !spec.items().iter().any(|i| i.magic().exclude)
                {
                    actions.insert(path, Action::Repository);
                } else {
                    if removable && !dir.is_empty() && !ancestors.contains(&key(&dir)[..]) {
                        actions.insert(path, Action::Skip);
                    }
                    keep.insert(dir.clone());
                }
                continue;
            }
            // With -dX a directory need not itself be ignored if every
            // descendant is ignored. Empty unignored directories are kept.
            if !removable
                && !(opts.ignored && opts.dirs && !leads && !inside && spec.matches(&path))
            {
                keep.insert(path.clone());
            }
            dirs.push(path.clone());
            stack.push(path);
        }
    }
    // A kept descendant prevents collapsing every parent above it.
    for dir in dirs.into_iter().rev() {
        if keep.contains(&dir) {
            if let Some(parent) = parents(&dir).last() {
                keep.insert(parent.to_vec());
            }
        } else {
            actions.insert(dir, Action::Directory);
        }
    }
    Ok(actions)
}
