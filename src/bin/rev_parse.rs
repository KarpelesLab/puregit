use super::*;

pub(super) fn cmd_rev_parse(args: &[String]) -> CmdResult {
    let mut verify = false;
    let mut quiet = false;
    let mut short: Option<usize> = None;
    let mut abbrev_ref = false;
    let mut full_name = false;
    let mut out = String::new();
    let mut revs = Vec::new();
    let repo = open_here();
    let mut format = PathFormat::Default;
    let mut args = args.iter();

    while let Some(a) = args.next() {
        match a.as_str() {
            "--verify" => verify = true,
            "-q" | "--quiet" => quiet = true,
            "--short" => short = Some(7),
            "--abbrev-ref" => abbrev_ref = true,
            "--symbolic-full-name" => full_name = true,
            "--path-format=absolute" => format = PathFormat::Absolute,
            "--path-format=relative" => format = PathFormat::Relative,
            "--git-dir" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", show_git_dir(r, format)?));
            }
            "--absolute-git-dir" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", show_git_dir(r, PathFormat::Absolute)?));
            }
            "--git-common-dir" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", show_git_path(r, "", format)?));
            }
            "--shared-index-path" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                if r.effective_config()?.get_bool("core", None, "splitIndex") != Some(false)
                    && let Some(id) = r.sparse_index()?.shared_id()
                {
                    out.push_str(&show_git_path(r, &format!("sharedindex.{id}"), format)?);
                    out.push('\n');
                }
            }
            "--git-path" => {
                let name = args.next().ok_or("--git-path requires an argument")?;
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", show_git_path(r, name, format)?));
            }
            "--is-inside-git-dir" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                let real = |p: &Path| discovery::real_path(p);
                let inside = std::env::current_dir()?.starts_with(r.git_dir())
                    || real(Path::new("."))?.starts_with(real(r.git_dir())?);
                out.push_str(if inside { "true\n" } else { "false\n" });
            }
            "--is-inside-work-tree" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(if Cwd::of(r)?.inside {
                    "true\n"
                } else {
                    "false\n"
                });
            }
            "--show-prefix" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                let cwd = Cwd::of(r)?;
                out.push_str(&format!("{}\n", String::from_utf8_lossy(&cwd.prefix)));
            }
            "--show-cdup" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                let cwd = Cwd::of(r)?;
                if cwd.inside {
                    let up = cwd.prefix.iter().filter(|&&b| b == b'/').count();
                    out.push_str(&format!("{}\n", "../".repeat(up)));
                } else if r.work_tree().is_some() {
                    out.push_str(&format!("{}\n", cwd.root_name()));
                }
                // Without a work tree there is no way up to it: git prints
                // nothing at all, not even an empty line.
            }
            "--show-toplevel" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                Cwd::in_work_tree(r)?;
                let root = r.work_tree().unwrap_or(r.git_dir());
                let shown = match format {
                    PathFormat::Relative => relative_path(root)?,
                    _ => absolute_path(root),
                };
                out.push_str(&format!("{shown}\n"));
            }
            "--is-bare-repository" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(if r.is_bare() { "true\n" } else { "false\n" });
            }
            "--show-ref-format" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(if r.refs().is_reftable() {
                    "reftable\n"
                } else {
                    "files\n"
                });
            }
            "--show-object-format" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", r.algo().name()));
            }
            s if s.starts_with("--short=") => {
                let n: usize = s[8..]
                    .parse()
                    .map_err(|_| Fail::Fatal(format!("bad --short value: {}", &s[8..])))?;
                short = Some(n);
            }
            s if s.starts_with("--") => {
                return Err(Fail::Fatal(format!("unknown option {s}")));
            }
            s => revs.push(s.to_string()),
        }
    }
    if short.is_some() && !verify && revs.len() <= 1 {
        // `--short` implies `--verify`.
        verify = true;
    }
    if revs.is_empty() {
        if verify {
            if quiet {
                return Err(Fail::Code(1, String::new()));
            }
            return Err("Needed a single revision".into());
        }
        emit(out.as_bytes());
        return Ok(());
    }
    let repo = repo?;
    if verify && revs.len() > 1 {
        return Err("Needed a single revision".into());
    }
    for spec in &revs {
        if abbrev_ref || full_name {
            let previous = switch::previous(&repo, spec);
            let base = previous.as_deref().unwrap_or(spec);
            if previous.is_some() && ObjectId::from_hex(repo.algo(), base).is_ok() {
                continue;
            }
            let full = if base == "HEAD" || base == "@" {
                // An unborn HEAD does not resolve, so it has no name either.
                match (repo.refs().lookup("HEAD"), repo.head_id()) {
                    (_, Err(_)) => None,
                    (Ok(Reference::Symbolic(t)), _) => Some(t),
                    _ => Some("HEAD".to_string()),
                }
            } else {
                dwim_ref_name(&repo, base)
            };
            match full {
                Some(f) => {
                    let shown = if abbrev_ref {
                        shorten_ref(&f)
                    } else if f == "HEAD" {
                        // A detached HEAD has no symbolic full name.
                        continue;
                    } else {
                        f
                    };
                    out.push_str(&format!("{shown}\n"));
                }
                None => {
                    out.push_str(&format!("{spec}\n"));
                    emit(out.as_bytes());
                    return Err(RevErr::Unknown.rev_message(spec).into());
                }
            }
            continue;
        }
        match resolve(&repo, spec) {
            Ok(id) if !verify || repo.objects().contains(&id) => {
                let shown = match short {
                    Some(n) => abbrev_len(&repo, &id, n),
                    None => id.to_hex(),
                };
                out.push_str(&format!("{shown}\n"));
            }
            Err(RevErr::BadRelativePath(message)) => {
                emit(out.as_bytes());
                return Err(Fail::Fatal(message));
            }
            other => {
                emit(out.as_bytes());
                if verify {
                    if quiet {
                        return Err(Fail::Code(1, String::new()));
                    }
                    return Err("Needed a single revision".into());
                }
                // git echoes the unresolvable argument (taking it for a path).
                println!("{spec}");
                let msg = match other {
                    Err(e) => e.rev_message(spec),
                    Ok(_) => RevErr::Unknown.rev_message(spec),
                };
                return Err(msg.into());
            }
        }
    }
    emit(out.as_bytes());
    Ok(())
}

/// How `rev-parse` prints the path of a directory (`--path-format`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PathFormat {
    /// Whatever git has always printed for it.
    Default,
    Absolute,
    Relative,
}

/// The real path of `path`, with `/` separators.
fn absolute_path(path: &Path) -> String {
    let path = discovery::real_path(path).unwrap_or_else(|_| path.to_path_buf());
    String::from_utf8_lossy(&path_bytes(&path)).into_owned()
}

/// `path` as seen from the current directory.
fn relative_path(path: &Path) -> Result<String, Fail> {
    let here = absolute_path(Path::new(".")) + "/";
    // What does not exist cannot be resolved, but the directory it is in can.
    let there = match (path.exists(), path.parent(), path.file_name()) {
        (false, Some(dir), Some(name)) => {
            format!("{}/{}", absolute_path(dir), name.to_string_lossy())
        }
        _ => absolute_path(path),
    };
    let relative = Cwd::relative_to(there.trim_start_matches('/').as_bytes(), here.as_bytes());
    Ok(String::from_utf8_lossy(&relative).into_owned())
}

/// The git directory as `rev-parse --git-dir` prints it: relative if that is
/// `.git` or `.`, as it was given in `GIT_DIR`, and absolute otherwise.
fn show_git_dir(repo: &Repository, format: PathFormat) -> Result<String, Fail> {
    let dir = repo.git_dir();
    match format {
        PathFormat::Absolute => return Ok(absolute_path(dir)),
        PathFormat::Relative => return relative_path(dir),
        PathFormat::Default => {}
    }
    let location = repo.location();
    if let Some(named) = Environment::from_process().git_dir
        && location.gitfile().is_none()
        && Cwd::of(repo)?.prefix.is_empty()
    {
        return Ok(named.display().to_string());
    }
    let cwd = std::env::current_dir()?;
    Ok(match dir.strip_prefix(&cwd) {
        // A path that a file led to is never abbreviated.
        Ok(rel) if location.gitfile().is_none() => match rel.as_os_str().is_empty() {
            true => ".".into(),
            false => rel.display().to_string(),
        },
        _ => absolute_path(dir),
    })
}

/// Where the file `name` of the git directory is, as `rev-parse --git-path`
/// prints it; for an empty `name`, the common directory (`--git-common-dir`).
fn show_git_path(repo: &Repository, name: &str, format: PathFormat) -> Result<String, Fail> {
    let path = match name {
        "" => repo.common_dir().to_path_buf(),
        _ => repo.git_path(name),
    };
    match format {
        PathFormat::Absolute => return Ok(absolute_path(&path)),
        PathFormat::Relative => return relative_path(&path),
        PathFormat::Default => {}
    }
    // Relative to the git directory, as that is printed, except that in a
    // subdirectory of the work tree `.git` is given relative to there.
    let Ok(rel) = path.strip_prefix(repo.git_dir()) else {
        return Ok(String::from_utf8_lossy(&path_bytes(&path)).into_owned());
    };
    let cwd = Cwd::of(repo)?;
    let ordinary = cwd.inside
        && Environment::from_process().git_dir.is_none()
        && repo.git_dir() == cwd.root.join(".git");
    let base = match ordinary {
        true => {
            let up = cwd.prefix.iter().filter(|&&b| b == b'/').count();
            format!("{}.git", "../".repeat(up))
        }
        false => show_git_dir(repo, format)?,
    };
    let rel = String::from_utf8_lossy(&path_bytes(rel)).into_owned();
    Ok(match (base.as_str(), rel.as_str()) {
        (_, "") => base,
        (".", _) => rel,
        _ => format!("{base}/{rel}"),
    })
}
