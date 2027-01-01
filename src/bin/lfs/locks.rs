use super::*;
use puregit::lfs::json::escape;
use puregit::lfs::transfer::{FileLock, LfsClient, LockPage, LockQuery};

fn json(locks: &[FileLock]) -> String {
    let mut entries = Vec::new();
    for lock in locks {
        let owner = lock
            .owner
            .as_ref()
            .map(|s| format!("\"name\":{}", escape(s)))
            .unwrap_or_default();
        entries.push(format!(
            "{{\"id\":{},\"path\":{},\"owner\":{{{owner}}},\"locked_at\":{}}}",
            escape(&lock.id),
            escape(&lock.path),
            escape(&lock.locked_at)
        ));
    }
    format!("[{}]", entries.join(","))
}

fn print_locks(page: LockPage, verify: bool, as_json: bool) {
    if as_json {
        if verify {
            println!(
                "{{\"ours\":{},\"theirs\":{}}}",
                json(&page.locks),
                json(&page.theirs)
            );
        } else {
            println!("{}", json(&page.locks));
        }
        return;
    }
    let mut widths = (0, 0);
    for lock in page.locks.iter().chain(&page.theirs) {
        widths.0 = widths.0.max(lock.path.chars().count());
        widths.1 = widths
            .1
            .max(lock.owner.as_deref().unwrap_or("").chars().count());
    }
    for (prefix, locks) in [("O ", page.locks), ("  ", page.theirs)] {
        let prefix = if verify { prefix } else { "" };
        for lock in locks {
            let owner = lock.owner.as_deref().unwrap_or("");
            println!(
                "{prefix}{:<w$}\t{owner:<u$}\tID:{}",
                lock.path,
                lock.id,
                w = widths.0,
                u = widths.1
            );
        }
    }
}

pub(super) fn collect(
    client: &LfsClient,
    query: LockQuery<'_>,
    verify: bool,
) -> Result<LockPage, Fail> {
    let mut result = LockPage::default();
    let mut cursor = None;
    let mut seen = BTreeSet::new();
    loop {
        let limit = query
            .limit
            .map(|n| n.saturating_sub(result.locks.len() + result.theirs.len()));
        if limit == Some(0) {
            return Ok(result);
        }
        let page = client.locks(
            LockQuery {
                cursor: cursor.as_deref(),
                limit,
                ..query
            },
            verify,
        )?;
        let matches = |lock: &FileLock| {
            query.id.is_none_or(|s| lock.id == s) && query.path.is_none_or(|s| lock.path == s)
        };
        result.locks.extend(
            page.locks
                .into_iter()
                .filter(&matches)
                .take(limit.unwrap_or(usize::MAX)),
        );
        let remaining = query
            .limit
            .unwrap_or(usize::MAX)
            .saturating_sub(result.locks.len() + result.theirs.len());
        result
            .theirs
            .extend(page.theirs.into_iter().take(remaining));
        let Some(next) = page.next_cursor else {
            return Ok(result);
        };
        if seen.len() >= 1024 || !seen.insert(next.clone()) {
            return Err("lfs locks: invalid pagination".into());
        }
        cursor = Some(next);
    }
}

pub(super) fn run(repo: &Repository, command: &str, args: &[String]) -> CmdResult {
    let mut remote = "origin";
    let (mut force, mut verify, mut as_json) = (false, false, false);
    let mut path = None;
    let mut id = None;
    let mut limit = None;
    let mut args = args.iter();
    let usage = || {
        Fail::Usage(format!(
            "usage: git lfs {command} [--remote=<name>] [--json] [options] [<path>]"
        ))
    };
    let mut options = true;
    while let Some(arg) = args.next() {
        let (key, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        let mut val = || {
            value
                .or_else(|| args.next().map(String::as_str))
                .filter(|s| !s.is_empty())
                .ok_or_else(usage)
        };
        match key {
            "--" if options && value.is_none() => options = false,
            "--remote" | "-r" if options => remote = val()?,
            "--json" if options && value.is_none() => as_json = true,
            "--verify" if options && command == "locks" && value.is_none() => verify = true,
            "--force" | "-f" if options && command == "unlock" && value.is_none() => force = true,
            "--id" | "-i" if options && command != "lock" => id = Some(val()?),
            "--limit" | "-l" if options && command == "locks" => {
                let n = val()?.parse::<usize>().map_err(|_| usage())?;
                limit = (n != 0).then_some(n);
            }
            "--path" | "-p" if options && command == "locks" => path = Some(val()?),
            _ if options && arg.starts_with('-') => return Err(usage()),
            _ if command != "locks" && path.is_none() => path = Some(arg.as_str()),
            _ => return Err(usage()),
        }
    }
    if (path.is_some() && id.is_some()) || (verify && (path.is_some() || id.is_some())) {
        return Err(usage());
    }
    let path = path
        .map(|p| -> Result<_, Fail> {
            let path = Cwd::in_work_tree(repo)?.spec(p)?;
            if !is_trackable(&path) {
                return Err("invalid lock path".into());
            }
            String::from_utf8(path).map_err(|_| "lock path requires UTF-8".into())
        })
        .transpose()?;
    let path = path.as_deref();
    let client = client(repo, remote)?;
    let branch = head_branch(repo);
    let reference = branch.as_deref();
    let query = LockQuery {
        path,
        id,
        reference,
        limit,
        cursor: None,
    };
    match command {
        "locks" => print_locks(collect(&client, query, verify)?, verify, as_json),
        "lock" => {
            let lock = client.lock(path.ok_or_else(usage)?, reference)?;
            update_access(repo, &lock.path, true);
            if as_json {
                println!("{}", json(&[lock]));
            } else {
                println!("Locked {}", lock.path);
            }
        }
        "unlock" => {
            if id.is_none() && path.is_none() {
                return Err(usage());
            }
            let page = collect(&client, query, false)?;
            let [lock] = page.locks.as_slice() else {
                return Err("lfs unlock: expected exactly one matching lock".into());
            };
            client.unlock(&lock.id, reference, force)?;
            update_access(repo, &lock.path, false);
            if as_json {
                let (key, value) = if id.is_some() {
                    ("id", &lock.id)
                } else {
                    ("path", &lock.path)
                };
                println!("[{{\"{key}\":{},\"unlocked\":true}}]", escape(value));
            } else if id.is_some() {
                println!("Unlocked Lock {}", lock.id);
            } else {
                println!("Unlocked {}", lock.path);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn update_access(repo: &Repository, path: &str, held: bool) {
    if let Err(error) = repo.set_lfs_lock_held(path.as_bytes(), held) {
        // The remote operation has already completed.
        eprintln!("warning: cannot update local LFS permissions for '{path}': {error}");
    }
}
