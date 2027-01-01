use super::*;

pub(super) fn cmd_clone(args: &[String]) -> CmdResult {
    const SYN: &str = "clone [<options>] [--] <repo> [<dir>]";
    let mut quiet = false;
    let mut bare = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "-q" | "--quiet" => quiet = true,
            "--bare" => bare = true,
            "--" => {}
            s if s.starts_with('-') => return Err(unknown_option("clone", s, SYN)),
            s => positional.push(s.to_string()),
        }
    }
    let url = positional.first().ok_or_else(|| {
        Fail::Usage(format!(
            "fatal: You must specify a repository to clone.\n\nusage: git {SYN}"
        ))
    })?;
    let dir = match positional.get(1) {
        Some(d) => d.clone(),
        None => {
            let name = dir_from_url(url);
            if bare { format!("{name}.git") } else { name }
        }
    };

    if let Some(path) = local_clone_source(url) {
        return clone_local(url, &path, &dir, bare, quiet);
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return clone_http(url, &dir);
    }
    if url.starts_with("ssh://") || is_scp_like(url) {
        return clone_ssh(url, &dir);
    }
    Err(format!("repository '{url}' does not exist").into())
}

/// The local repository path a clone URL names (`file://` or a plain path to
/// an existing repository), if any.
pub(super) fn local_clone_source(url: &str) -> Option<PathBuf> {
    let path = match url.strip_prefix("file://") {
        Some(rest) => {
            // `file:///C:/x` on Windows: drop the slash before the drive letter.
            let b = rest.as_bytes();
            if cfg!(windows) && b.len() > 2 && b[0] == b'/' && b[2] == b':' {
                PathBuf::from(&rest[1..])
            } else {
                PathBuf::from(rest)
            }
        }
        None => PathBuf::from(url),
    };
    matches!(Location::at(&path), Ok(Some(_))).then_some(path)
}

/// Copies every file under `src` into `dst` (creating directories).
fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        let ty = e.file_type()?;
        if ty.is_dir() {
            copy_tree(&e.path(), &to)?;
        } else if ty.is_file() {
            std::fs::copy(e.path(), &to)?;
        }
    }
    Ok(())
}

/// Clones a repository on the local filesystem: copies the object store,
/// maps the source's branches to `refs/remotes/origin/*` (or mirrors them for
/// `--bare`), copies tags, records the origin, and checks out the source's
/// current branch.
fn clone_local(url: &str, src: &Path, dir: &str, bare: bool, quiet: bool) -> CmdResult {
    let location = Location::at(src)
        .map_err(plain)?
        .ok_or_else(|| format!("repository '{url}' does not exist"))?;
    check_owner(&location, location.git_dir())?;
    let source = Repository::open_at(location)?;
    let dest = std::env::current_dir()?.join(dir);
    if dest.exists()
        && std::fs::read_dir(&dest)
            .map(|mut d| d.next().is_some())
            .unwrap_or(true)
    {
        return Err(format!(
            "destination path '{dir}' already exists and is not an empty directory."
        )
        .into());
    }
    if !quiet {
        eprintln!(
            "Cloning into {}'{dir}'...",
            if bare { "bare repository " } else { "" }
        );
    }
    let git_dir = if bare {
        init_bare(&dest, source.algo())?;
        dest.clone()
    } else {
        Repository::init_with(&dest, source.algo())?;
        dest.join(".git")
    };
    copy_tree(&source.git_path("objects"), &git_dir.join("objects"))?;
    let mut repo = Repository::open(&dest)?;
    print_notices(&mut repo, true);

    let src_head = match source.refs().lookup("HEAD") {
        Ok(Reference::Symbolic(t)) => Some(t),
        _ => None,
    };
    let refs = source.refs().list()?;
    for (name, id) in &refs {
        let target = if let Some(b) = name.strip_prefix("refs/heads/") {
            if bare {
                name.clone()
            } else {
                format!("refs/remotes/origin/{b}")
            }
        } else if name.starts_with("refs/tags/") {
            name.clone()
        } else {
            continue;
        };
        repo.refs().update(&target, &Reference::Direct(*id))?;
    }

    // Like git, record a plain local path as an absolute path. Git for
    // Windows keeps the platform's `\` separators here.
    let stored_url = if url.starts_with("file://") {
        url.to_string()
    } else {
        std::env::current_dir()?.join(src).display().to_string()
    };
    let mut cfg = repo.config()?;
    cfg.set("remote", Some("origin"), "url", &stored_url);
    if !bare {
        cfg.set(
            "remote",
            Some("origin"),
            "fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        );
    }
    let branch = src_head
        .as_deref()
        .and_then(|h| h.strip_prefix("refs/heads/"))
        .filter(|b| refs.contains_key(&format!("refs/heads/{b}")))
        .map(String::from);
    if let Some(b) = &branch {
        std::fs::write(git_dir.join("HEAD"), format!("ref: refs/heads/{b}\n"))?;
        if !bare {
            cfg.set("branch", Some(b), "remote", "origin");
            cfg.set("branch", Some(b), "merge", &format!("refs/heads/{b}"));
            repo.refs().update(
                "refs/remotes/origin/HEAD",
                &Reference::Symbolic(format!("refs/remotes/origin/{b}")),
            )?;
        }
    }
    repo.write_config(&cfg)?;

    if let Some(b) = &branch
        && !bare
    {
        let id = refs[&format!("refs/heads/{b}")];
        repo.refs()
            .update(&format!("refs/heads/{b}"), &Reference::Direct(id))?;
        let commit = read_commit(&repo, &id)?;
        puregit::worktree::checkout_tree(&repo, &commit.tree, &dest)?;
        repo.read_tree(&commit.tree)?;
    }
    Ok(())
}

/// Whether `url` looks like an scp-style SSH target (`user@host:path`) rather
/// than a local path — i.e. it has a `:` before any `/`.
pub(super) fn is_scp_like(url: &str) -> bool {
    match (url.find(':'), url.find('/')) {
        (Some(colon), Some(slash)) => colon < slash,
        (Some(_), None) => true,
        _ => false,
    }
}

#[cfg(feature = "ssh")]
fn clone_ssh(url: &str, dir: &str) -> CmdResult {
    use puregit::transport::ssh::SshTransport;
    let mut transport = SshTransport::from_url(url, HashAlgo::Sha1)?;
    if let Ok(pw) = std::env::var("GIT_SSH_PASSWORD") {
        transport = transport.with_password(pw);
    } else if let Ok(key) = std::env::var("GIT_SSH_KEY") {
        transport = transport.with_key(key, std::env::var("GIT_SSH_KEY_PASSPHRASE").ok());
    }
    let repo = puregit::client::clone(dir, &mut transport)?;
    println!(
        "Cloned into '{}' (HEAD {})",
        dir,
        repo.head_id()
            .map(|h| h.to_hex_short(8))
            .unwrap_or_else(|_| "unborn".into())
    );
    write_origin_config(&repo, url)?;
    Ok(())
}

/// Records `[remote "origin"]` (URL + default fetch refspec) in a freshly cloned
/// repository's config, so later fetches and `git lfs pull` know the origin.
#[cfg(any(feature = "http", feature = "ssh"))]
fn write_origin_config(repo: &Repository, url: &str) -> CmdResult {
    let mut cfg = repo.config()?;
    cfg.set("remote", Some("origin"), "url", url);
    cfg.set(
        "remote",
        Some("origin"),
        "fetch",
        &puregit::remote::Remote::default_fetch("origin").to_string_form(),
    );
    // Set the checked-out branch to track origin's matching branch.
    if let Ok(Reference::Symbolic(head_ref)) = repo.head()
        && let Some(branch) = head_ref.strip_prefix("refs/heads/")
    {
        cfg.set("branch", Some(branch), "remote", "origin");
        cfg.set("branch", Some(branch), "merge", &head_ref);
    }
    repo.write_config(&cfg)?;
    Ok(())
}

#[cfg(not(feature = "ssh"))]
fn clone_ssh(_url: &str, _dir: &str) -> CmdResult {
    Err("clone: this build lacks the `ssh` feature".into())
}

#[cfg(feature = "http")]
fn clone_http(url: &str, dir: &str) -> CmdResult {
    use puregit::transport::http::HttpTransport;
    let mut transport = HttpTransport::new(url.to_string(), HashAlgo::Sha1);
    let repo = puregit::client::clone(dir, &mut transport)?;
    println!(
        "Cloned into '{}' (HEAD {})",
        dir,
        repo.head_id()
            .map(|h| h.to_hex_short(8))
            .unwrap_or_else(|_| "unborn".into())
    );

    // Record the origin URL + default fetch refspec so `git lfs pull` and
    // future fetches know the origin.
    write_origin_config(&repo, url)?;

    // Best-effort: fetch any LFS objects the checkout left as pointers.
    match lfs::cmd_lfs_pull(&repo) {
        Ok(()) => {}
        Err(Fail::Fatal(e) | Fail::Usage(e) | Fail::Code(_, e)) => {
            eprintln!("warning: lfs pull skipped: {e}")
        }
    }
    Ok(())
}

#[cfg(not(feature = "http"))]
fn clone_http(_url: &str, _dir: &str) -> CmdResult {
    Err("clone: this build lacks the `http` feature".into())
}

/// Derives a directory name from a clone URL (last path segment, sans `.git`).
fn dir_from_url(url: &str) -> String {
    let trimmed = url.trim_end_matches(['/', '\\']);
    let trimmed = trimmed.strip_suffix("/.git").unwrap_or(trimmed);
    let last = trimmed.rsplit(['/', '\\']).next().unwrap_or("repo");
    last.strip_suffix(".git").unwrap_or(last).to_string()
}
