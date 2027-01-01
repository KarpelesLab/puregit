use super::*;

pub(super) fn cmd_init(args: &[String]) -> CmdResult {
    const SYN: &str = "init [-q | --quiet] [--bare] [--separate-git-dir <git-dir>] [--object-format=<format>] [--ref-format=<format>] [-b <branch-name> | --initial-branch=<branch-name>] [<directory>]";
    let mut quiet = false;
    let mut storage = None;
    let mut bare = false;
    let mut algo = HashAlgo::Sha1;
    let mut branch: Option<String> = None;
    let mut separate: Option<String> = None;
    let mut dir: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-q" | "--quiet" => quiet = true,
            "--bare" => bare = true,
            "-b" | "--initial-branch" => {
                i += 1;
                branch = Some(args.get(i).ok_or_else(|| usage("init", SYN))?.clone());
            }
            "--separate-git-dir" => {
                i += 1;
                separate = Some(args.get(i).ok_or_else(|| usage("init", SYN))?.clone());
            }
            _ if a.starts_with("--separate-git-dir=") => {
                separate = Some(a["--separate-git-dir=".len()..].to_string());
            }
            _ if a.starts_with("--initial-branch=") => {
                branch = Some(a["--initial-branch=".len()..].to_string());
            }
            _ if a.starts_with("--ref-format=") => {
                storage = Some(match &a["--ref-format=".len()..] {
                    "reftable" => true,
                    "files" => false,
                    other => return Err(format!("unknown ref storage format '{other}'").into()),
                });
            }
            _ if a.starts_with("--object-format=") => {
                algo = match &a["--object-format=".len()..] {
                    "sha1" => HashAlgo::Sha1,
                    "sha256" => HashAlgo::Sha256,
                    other => return Err(format!("unknown hash algorithm '{other}'").into()),
                };
            }
            _ if a.starts_with('-') => return Err(unknown_option("init", a, SYN)),
            _ => {
                if dir.is_some() {
                    return Err(usage("init", SYN));
                }
                dir = Some(a.to_string());
            }
        }
        i += 1;
    }
    let cwd = std::env::current_dir()?;
    let target = match &dir {
        Some(d) => cwd.join(d),
        None => cwd.clone(),
    };
    let env = Environment::from_process();
    if bare && separate.is_some() {
        return Err("options '--separate-git-dir' and '--bare' cannot be used together".into());
    }
    if env.work_tree.is_some() && (env.git_dir.is_none() || bare) {
        return Err(
            "GIT_WORK_TREE (or --work-tree=<directory>) not allowed without specifying \
             GIT_DIR (or --git-dir=<directory>)"
                .into(),
        );
    }
    // `GIT_DIR` is relative to the directory to initialize.
    let named = env.git_dir.as_ref().filter(|_| !bare || dir.is_none());
    let dot_git = target.join(".git");
    let mut git_dir = match (named, &separate) {
        (Some(named), _) => target.join(named),
        (None, _) if bare => target.clone(),
        // A `.git` file: this is the work tree of a repository elsewhere. One
        // that leads nowhere is an error, rather than something to replace.
        (None, _) if dot_git.is_file() => match Location::at(&target).map_err(plain)? {
            Some(location) => location.git_dir().to_path_buf(),
            None => dot_git.clone(),
        },
        (None, Some(path)) if !dot_git.exists() => cwd.join(path),
        (None, _) => dot_git.clone(),
    };
    let shown = |git_dir: &Path| {
        let dir = discovery::real_path(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
        format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR)
    };

    if git_dir.join("HEAD").is_file() {
        if let Some(path) = &separate {
            if named.is_some() {
                return Err("cannot separate an explicit GIT_DIR".into());
            }
            if dot_git.exists() {
                let location = Location::at(&target)?.ok_or("not a git repository")?;
                check_owner(&location, &target)?;
                git_dir = cwd.join(path);
                Repository::open_at(location)?
                    .separate_git_dir(&git_dir)
                    .map_err(plain)?;
            } else {
                let location = Location::at(&git_dir)?.ok_or("not a git repository")?;
                check_owner(&location, &git_dir)?;
                write_gitfile(&target, &git_dir)?;
            }
        }
        if !quiet {
            println!(
                "Reinitialized existing Git repository in {}",
                shown(&git_dir)
            );
        }
        return Ok(());
    }
    if let Some(b) = &branch
        && !puregit::refs::is_valid_ref_name(&format!("refs/heads/{b}"))
    {
        return Err(format!("invalid initial branch name: '{b}'").into());
    }
    // A git directory by another name than `.git` is taken for a bare
    // repository, unless it is said where the work tree is.
    let work = match (&env.work_tree, named) {
        _ if bare => None,
        (Some(work), _) => Some(cwd.join(work)),
        (None, Some(_)) if !git_dir.ends_with(".git") => None,
        _ => Some(target.clone()),
    };
    let tables = storage
        .unwrap_or_else(|| std::env::var("GIT_DEFAULT_REF_FORMAT").as_deref() == Ok("reftable"));
    let repo = Repository::init_with_refs(&git_dir, work, algo, tables)?;
    if env.work_tree.is_some()
        && let Some(work) = repo.work_tree()
    {
        let work = discovery::real_path(work)?;
        let mut cfg = repo.config()?;
        cfg.set(
            "core",
            None,
            "worktree",
            &String::from_utf8_lossy(&path_bytes(&work)),
        );
        repo.write_config(&cfg)?;
    }
    let b = branch.unwrap_or_else(|| "main".into());
    if b != "main" {
        repo.refs()
            .update("HEAD", &Reference::Symbolic(format!("refs/heads/{b}")))?;
    }
    if separate.is_some() && named.is_none() {
        write_gitfile(&target, &git_dir)?;
    }
    if !quiet {
        println!("Initialized empty Git repository in {}", shown(&git_dir));
    }
    Ok(())
}

fn write_gitfile(target: &Path, git_dir: &Path) -> CmdResult {
    let path = path_bytes(&discovery::real_path(git_dir)?);
    if path.contains(&b'\n') || path.contains(&b'\r') {
        return Err("invalid separate git directory".into());
    }
    std::fs::create_dir_all(target)?;
    let work = WorkDir::open(target)?;
    if work.kind(b".git")?.is_some() {
        return Err("destination .git already exists".into());
    }
    work.write_atomic(
        b".git",
        &[b"gitdir: ".as_slice(), &path, b"\n"].concat(),
        0o666,
    )?;
    Ok(())
}
