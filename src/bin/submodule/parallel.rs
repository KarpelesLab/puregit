//! Clone independent module stores concurrently. Worktree updates, branch
//! integration and descent into nested modules remain in index order.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn limit(cfg: &Config, opts: &Options) -> Result<usize, Fail> {
    let n = if let Some(n) = opts.jobs {
        n
    } else {
        cfg.get("submodule", None, "fetchJobs")
            .or_else(|| cfg.get("fetch", None, "parallel"))
            .unwrap_or("1")
            .parse()
            .map_err(|_| "invalid parallel submodule job count")?
    };
    Ok(if n == 0 {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    } else {
        n
    })
}

pub(super) fn prepare(
    repo: &Repository,
    wd: &WorkDir,
    modules: &[Module],
    cfg: &Config,
    opts: &Options,
) -> Result<BTreeSet<String>, Fail> {
    let jobs = limit(cfg, opts)?;
    if modules.len() < 2 || jobs == 1 {
        return Ok(BTreeSet::new());
    }
    let git = repo.git_dir();
    let root = work_tree(repo, "submodule")?;
    let admin = WorkDir::open(git)?;
    let mut tasks = Vec::new();
    let names: BTreeSet<_> = modules.iter().map(|m| m.name.as_bytes()).collect();
    for m in modules {
        let section = Some(m.name.as_str());
        let Some(url) = cfg.get("submodule", section, "url") else {
            continue;
        };
        if m.conflict
            || cfg.get_bool("submodule", section, "active") == Some(false)
            || update::strategy(cfg, m, opts)? == "none"
            || wd.kind(format!("{}/.git", m.path).as_bytes())?.is_some()
            || admin
                .kind(format!("modules/{}", m.name).as_bytes())?
                .is_some()
        {
            continue;
        }
        if parents(m.name.as_bytes()).any(|parent| names.contains(parent)) {
            return Err("submodule git directory overlaps another repository".into());
        }
        tasks.push((m, url));
    }
    if tasks.len() < 2 {
        return Ok(BTreeSet::new());
    }
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| -> CmdResult {
        let mut handles = Vec::new();
        for _ in 0..jobs.min(tasks.len()).min(64) {
            handles.push(
                std::thread::Builder::new().spawn_scoped(scope, || -> CmdResult {
                    let wd = WorkDir::open(&root)?;
                    while let Some(&(m, url)) = tasks.get(next.fetch_add(1, Ordering::Relaxed)) {
                        clone_into(git, &root, m, url, &wd, opts)?;
                    }
                    Ok(())
                })?,
            );
        }
        for handle in handles {
            handle
                .join()
                .map_err(|_| "submodule clone worker failed")??;
        }
        Ok(())
    })?;
    Ok(tasks.into_iter().map(|(m, _)| m.name.clone()).collect())
}
