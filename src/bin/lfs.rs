pub(super) mod verify;
use super::*;

#[cfg(feature = "http")]
mod fetch;
#[cfg(feature = "http")]
mod locks;
#[cfg(feature = "http")]
mod push;

#[cfg(feature = "http")]
fn client(repo: &Repository, remote: &str) -> Result<puregit::lfs::transfer::LfsClient, Fail> {
    transfer_client(repo, remote, false)
}

#[cfg(feature = "http")]
fn transfer_client(
    repo: &Repository,
    remote: &str,
    push: bool,
) -> Result<puregit::lfs::transfer::LfsClient, Fail> {
    use puregit::lfs::transfer::LfsClient;
    let cfg = repo.effective_config()?;
    let endpoint = if let Some(url) = configured_endpoint(&cfg, remote, push) {
        url.to_owned()
    } else {
        let url = network::urls(&cfg, remote, push)
            .into_iter()
            .next()
            .ok_or_else(|| format!("lfs: no remote.{remote}.url configured"))?;
        LfsClient::endpoint_from_remote(&url)
    };
    Ok(LfsClient::new(endpoint).with_config(&cfg, Some(remote))?)
}

fn configured_endpoint<'a>(
    cfg: &'a puregit::config::Config,
    remote: &str,
    push: bool,
) -> Option<&'a str> {
    let push_url = if push {
        cfg.get("lfs", None, "pushurl")
            .or_else(|| cfg.get("remote", Some(remote), "lfspushurl"))
    } else {
        None
    };
    push_url
        .or_else(|| cfg.get("lfs", None, "url"))
        .or_else(|| cfg.get("remote", Some(remote), "lfsurl"))
}

fn read_pointer(
    db: &impl ObjectDatabase,
    id: &ObjectId,
) -> puregit::Result<Option<puregit::lfs::Pointer>> {
    let stream = db.open_stream(id)?;
    if stream.object_type() != ObjectType::Blob {
        return Err(puregit::Error::UnexpectedType {
            expected: ObjectType::Blob,
            actual: stream.object_type(),
        });
    }
    Ok(stream
        .read_if_small(puregit::lfs::MAX_POINTER_LEN - 1)?
        .and_then(|data| puregit::lfs::Pointer::parse(&data).ok()))
}

pub(super) fn cmd_lfs(args: &[String]) -> CmdResult {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let repo = open_here()?;
    match sub {
        "track" => {
            let mut lockable = None;
            let mut patterns = Vec::new();
            let mut options = true;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--" if options => options = false,
                    "--lockable" | "-l" if options => lockable = Some(true),
                    "--not-lockable" if options => lockable = Some(false),
                    s if options && s.starts_with('-') => return Err(usage("lfs track", "[--lockable | --not-lockable] <pattern>...")),
                    s => patterns.push(s),
                }
            }
            if patterns.is_empty() {
                return Err("lfs track: missing <pattern>".into());
            }
            for pattern in patterns {
                if repo.lfs_track_with_lockable(pattern, lockable)? {
                    println!("Tracking \"{pattern}\"");
                } else {
                    println!("\"{pattern}\" already supported");
                }
            }
            Ok(())
        }
        "ls-files" => {
            let index = repo.index()?;
            for entry in &index.entries {
                if entry.stage != 0 {
                    continue;
                }
                if let Ok(Some(ptr)) = read_pointer(repo.objects(), &entry.id)
                {
                    println!(
                        "{} * {}",
                        &ptr.oid[..10],
                        String::from_utf8_lossy(&entry.path)
                    );
                }
            }
            Ok(())
        }
        "checkout" => {
            let paths = &args[1..];
            let paths = if paths.first().is_some_and(|s| s == "--") {
                &paths[1..]
            } else {
                paths
            };
            let spec = Cwd::in_work_tree(&repo)?.pathspec(paths)?;
            repo.lfs_checkout(&spec)?;
            Ok(())
        }
        "pointer" => pointer(&repo, &args[1..]),
        "pull" => cmd_lfs_pull(&repo),
        #[cfg(feature = "http")]
        "push" => push::run(&repo, &args[1..]),
        #[cfg(not(feature = "http"))]
        "push" => Err("lfs push requires the `http` feature".into()),
        #[cfg(feature = "http")]
        "fetch" => fetch::run(&repo, &args[1..]),
        #[cfg(not(feature = "http"))]
        "fetch" => Err("lfs fetch requires the `http` feature".into()),
        #[cfg(feature = "http")]
        "lock" | "unlock" | "locks" => locks::run(&repo, sub, &args[1..]),
        #[cfg(not(feature = "http"))]
        "lock" | "unlock" | "locks" => Err("lfs locking requires the `http` feature".into()),
        other => Err(format!(
            "lfs: unknown subcommand '{other}' (try track|ls-files|checkout|pointer|fetch|pull|push|lock|locks|unlock)"
        )
        .into()),
    }
}

#[cfg(feature = "http")]
pub(super) fn cmd_lfs_pull(repo: &Repository) -> CmdResult {
    let client = client(repo, "origin")?;
    let n = repo.lfs_checkout_with_fetch(&puregit::pathspec::Pathspec::default(), |pointers| {
        fetch::download(repo, &client, pointers)
    })?;
    println!("Downloaded {n} LFS object(s).");
    Ok(())
}

#[cfg(not(feature = "http"))]
pub(super) fn cmd_lfs_pull(_repo: &Repository) -> CmdResult {
    Err("lfs pull: this build lacks the `http` feature".into())
}

fn pointer(repo: &Repository, args: &[String]) -> CmdResult {
    use puregit::lfs::Pointer;
    use std::io::Read;
    let mut file = None;
    let (mut stdin, mut check, mut strict) = (false, false, false);
    let bad = || {
        usage(
            "lfs pointer",
            "--file=<path> | --check [--strict] (--stdin | --file=<path>)",
        )
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--strict" => strict = true,
            "--no-strict" => strict = false,
            "--stdin" => stdin = true,
            "--file" => file = Some(args.next().ok_or_else(bad)?.as_str()),
            _ => file = Some(arg.strip_prefix("--file=").ok_or_else(bad)?),
        }
    }
    if file.is_some() == stdin || !check && (strict || stdin) {
        return Err(bad());
    }
    let mut input: Box<dyn Read> = if let Some(name) = file {
        let cwd = Cwd::in_work_tree(repo)?;
        Box::new(WorkDir::open(&cwd.root)?.open_file(&cwd.spec(name)?)?)
    } else {
        Box::new(std::io::stdin().lock())
    };
    if check {
        let mut buf = Vec::new();
        input
            .take(puregit::lfs::MAX_POINTER_LEN as u64)
            .read_to_end(&mut buf)?;
        if buf.is_empty() {
            return Ok(());
        }
        let (pointer, steps) =
            Pointer::parse_with_extensions(&buf).map_err(|_| Fail::Code(1, String::new()))?;
        if strict && (pointer.size == 0 || pointer.serialize_with_extensions(&steps)? != buf) {
            return Err(Fail::Code(2, String::new()));
        }
    } else {
        let pointer = Pointer::from_reader(&mut input)?;
        eprintln!("Git LFS pointer for {}\n", file.ok_or_else(bad)?);
        if pointer.size > 0 {
            std::io::stdout().lock().write_all(&pointer.serialize())?;
        }
    }
    Ok(())
}
