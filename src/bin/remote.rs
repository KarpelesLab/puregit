use super::*;
use puregit::config::Config;
use puregit::remote::{Refspec, Remote};

const SYN: &str = "[-v] [add|remove|rename|set-url|get-url|show] [<name>] [<url>]";

fn validate(name: &str) -> CmdResult {
    if name.starts_with('-') || !puregit::refs::is_valid_ref_name(&format!("refs/remotes/{name}/x"))
    {
        return Err(format!("'{name}' is not a valid remote name").into());
    }
    Ok(())
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let before = repo.config()?;
    let mut cfg = before.clone();
    let effective = repo.effective_config()?;
    let mut names = effective.subsections("remote");
    names.sort_unstable();
    let mut verbose = false;
    let mut push = false;
    let mut all = false;
    let mut add = false;
    let mut offline = false;
    let mut args = Vec::from_iter(args.iter().map(String::as_str));
    let end = args.iter().position(|&s| s == "--").unwrap_or(args.len());
    for i in (0..end).rev() {
        match args[i] {
            "-v" | "--verbose" => verbose = true,
            "--push" => push = true,
            "--add" => add = true,
            "--all" => all = true,
            "-n" => offline = true,
            s if s.starts_with('-') => return Err(unknown_option("remote", s, SYN)),
            _ => continue,
        }
        args.remove(i);
    }
    args.retain(|s| *s != "--");
    if args.is_empty() || args == ["show"] {
        for name in names {
            if !verbose {
                println!("{name}");
                continue;
            }
            println!("{name}\t{} (fetch)", network::url(&effective, name, false));
            for url in network::urls(&effective, name, true) {
                println!("{name}\t{url} (push)");
            }
        }
        return Ok(());
    }
    let bad = || usage("remote", SYN);
    let name = *args.get(1).ok_or_else(bad)?;
    let check_new = |new: &str| -> CmdResult {
        validate(new)?;
        if names.contains(&new) {
            return Err(Fail::Code(
                3,
                format!("error: remote {new} already exists."),
            ));
        }
        Ok(())
    };
    if args[0] != "add" && !names.contains(&name) {
        let colon = if args[0] == "get-url" { "" } else { ":" };
        return Err(Fail::Code(
            2,
            format!("error: No such remote{colon} '{name}'"),
        ));
    }
    match args.as_slice() {
        ["add", _, url] => {
            check_new(name)?;
            cfg.set("remote", Some(name), "url", url);
            cfg.set(
                "remote",
                Some(name),
                "fetch",
                &Remote::default_fetch(name).to_string_form(),
            );
        }
        ["get-url", _] => {
            let urls = network::urls(&effective, name, push);
            for url in urls.iter().take(if all { usize::MAX } else { 1 }) {
                println!("{url}");
            }
            return Ok(());
        }
        ["set-url", _, url] => {
            let key = if push { "pushurl" } else { "url" };
            let previous = before.get_all("remote", Some(name), key);
            if add {
                cfg.add("remote", Some(name), key, url);
            } else {
                cfg.set("remote", Some(name), key, url);
                for value in previous.into_iter().skip(1) {
                    cfg.add("remote", Some(name), key, value);
                }
            }
        }
        ["rename", _, new] => {
            check_new(new)?;
            return rename(&repo, &before, name, Some(new));
        }
        ["remove" | "rm", _] => return rename(&repo, &before, name, None),
        ["show", _] => return show(&repo, &effective, name, offline),
        _ => return Err(bad()),
    }
    config::save(&repo, &before, &cfg)
}

fn rename(repo: &Repository, before: &Config, old: &str, new: Option<&str>) -> CmdResult {
    validate(old)?;
    let mut cfg = before.clone();
    let from = format!("refs/remotes/{old}/");
    let to = new.map(|n| format!("refs/remotes/{n}/"));
    if !before.subsections("remote").contains(&old) {
        return Err("remote is not defined in this repository".into());
    }
    cfg.rename_subsection("remote", old, new);
    if let (Some(name), Some(to)) = (new, &to) {
        cfg.unset("remote", Some(name), "fetch");
        for rule in before.get_all("remote", Some(old), "fetch") {
            let mut spec = Refspec::parse(rule)?;
            if let Some(rest) = spec.dst.strip_prefix(&from) {
                spec.dst = format!("{to}{rest}");
            }
            cfg.add("remote", Some(name), "fetch", &spec.to_string_form());
        }
    }
    for branch in before.subsections("branch") {
        for key in ["remote", "pushremote"] {
            if before.get("branch", Some(branch), key) != Some(old) {
                continue;
            }
            if let Some(new) = new {
                cfg.set("branch", Some(branch), key, new);
            } else {
                cfg.unset("branch", Some(branch), key);
                if key == "remote" {
                    cfg.unset("branch", Some(branch), "merge");
                }
            }
        }
    }
    if before.get("remote", None, "pushdefault") == Some(old) {
        cfg.unset("remote", None, "pushdefault");
        if let Some(new) = new {
            cfg.set("remote", None, "pushdefault", new);
        }
    }
    // Create every destination before removing any source. Existing refs
    // outside this remote must never be clobbered, even when packed.
    let mut changes = Vec::new();
    let mut refs = repo.refs().list()?.into_keys().collect::<BTreeSet<_>>();
    if repo.refs().lookup(&format!("{from}HEAD")).is_ok() {
        refs.insert(format!("{from}HEAD"));
    }
    // Another remote can share a tracking destination, particularly with
    // nested remote names. Removing one must leave the other one's refs.
    let rules = |remote: &str| {
        before
            .get_all("remote", Some(remote), "fetch")
            .into_iter()
            .filter_map(|r| Refspec::parse(r).ok())
            .filter(|r| !r.dst.is_empty())
            .collect::<Vec<_>>()
    };
    let owned = rules(old);
    let shared = before
        .subsections("remote")
        .into_iter()
        .filter(|&n| n != old)
        .flat_map(rules)
        .collect::<Vec<_>>();
    for name in refs {
        let Some(short) = name.strip_prefix(&from) else {
            continue;
        };
        if short != "HEAD"
            && (!owned.iter().any(|s| s.src_for(&name).is_some())
                || shared.iter().any(|s| s.src_for(&name).is_some()))
        {
            continue;
        }
        let value = repo.refs().lookup(&name)?;
        let dst = to.as_ref().map(|prefix| format!("{prefix}{short}"));
        let rewritten = match (&value, &to) {
            (Reference::Symbolic(target), Some(to)) if target.starts_with(&from) => {
                Reference::Symbolic(target.replacen(&from, to, 1))
            }
            _ => value.clone(),
        };
        if let Some(dst) = &dst
            && repo.refs().lookup(dst).is_ok()
        {
            return Err(format!("ref '{dst}' already exists").into());
        }
        changes.push((name, value, dst, rewritten));
    }
    let mut created = Vec::new();
    let result = (|| -> CmdResult {
        for (_, _, dst, value) in &changes {
            if let Some(dst) = dst {
                repo.refs().update_if(dst, value, &Expected::Missing)?;
                created.push((dst, value));
            }
        }
        config::save(repo, before, &cfg)
    })();
    if let Err(error) = result {
        for (dst, value) in created {
            let _ = repo.refs().delete_if(dst, &Expected::Value(value.clone()));
        }
        return Err(error);
    }
    for (name, value, dst, _) in changes {
        repo.refs().delete_if(&name, &Expected::Value(value))?;
        if let Some(dst) = dst {
            let dir = WorkDir::open(repo.common_dir())?;
            let log = format!("logs/{name}");
            let dest = format!("logs/{dst}");
            if dir.kind(log.as_bytes())? == Some(FileType::File)
                && dir.kind(dest.as_bytes())?.is_none()
            {
                dir.rename(log.as_bytes(), dest.as_bytes())?;
            }
        }
    }
    Ok(())
}

pub(super) fn set_tracking(
    repo: &Repository,
    branch: &str,
    remote: &str,
    source: &str,
    quiet: bool,
) -> CmdResult {
    let before = repo.config()?;
    let mut cfg = before.clone();
    cfg.set("branch", Some(branch), "remote", remote);
    cfg.set("branch", Some(branch), "merge", source);
    config::save(repo, &before, &cfg)?;
    if !quiet {
        let name = source.strip_prefix("refs/heads/").unwrap_or(source);
        let prefix = if remote == "." {
            String::new()
        } else {
            format!("{remote}/")
        };
        println!("branch '{branch}' set up to track '{prefix}{name}'.");
    }
    Ok(())
}

pub(super) fn upstream(args: &[String]) -> CmdResult {
    let mut target = None;
    let mut unset = false;
    let mut branch = None;
    let mut args = args.iter().map(String::as_str);
    let bad = || {
        usage(
            "branch",
            "(--set-upstream-to=<upstream> | --unset-upstream) [<branch>]",
        )
    };
    while let Some(s) = args.next() {
        match s {
            "--unset-upstream" => unset = true,
            "-u" | "--set-upstream-to" => target = Some(args.next().ok_or_else(bad)?),
            s if s.starts_with("--set-upstream-to=") => {
                target = s.strip_prefix("--set-upstream-to=")
            }
            s if s.starts_with("-u") => target = Some(&s[2..]),
            s if !s.starts_with('-') && branch.is_none() => branch = Some(s),
            _ => return Err(bad()),
        }
    }
    let repo = open_here()?;
    let current = head_branch(&repo);
    let branch = branch
        .or_else(|| current.as_deref()?.strip_prefix("refs/heads/"))
        .ok_or("could not set upstream of HEAD to a branch when it does not point to any branch")?;
    let full = format!("refs/heads/{branch}");
    if repo.refs().resolve(&full).is_err() {
        return Err(format!("branch '{branch}' does not exist").into());
    }
    if unset {
        let before = repo.config()?;
        if before.get("branch", Some(branch), "merge").is_none() {
            return Err(format!("branch '{branch}' has no upstream information").into());
        }
        let mut cfg = before.clone();
        for key in ["remote", "merge"] {
            cfg.unset("branch", Some(branch), key);
        }
        return config::save(&repo, &before, &cfg);
    }
    let upstream = target.ok_or_else(bad)?;
    let name = dwim_ref_name(&repo, upstream)
        .ok_or_else(|| format!("the requested upstream branch '{upstream}' does not exist"))?;
    let name = repo.refs().follow(&name)?;
    if name == full {
        eprintln!("warning: not setting branch '{branch}' as its own upstream");
        return Ok(());
    }
    if name.starts_with("refs/heads/") {
        return set_tracking(&repo, branch, ".", &name, false);
    }
    let config = repo.effective_config()?;
    for remote in config.subsections("remote") {
        for rule in config.get_all("remote", Some(remote), "fetch") {
            if let Some(source) = Refspec::parse(rule)?.src_for(&name) {
                return set_tracking(&repo, branch, remote, &source, false);
            }
        }
    }
    Err(
        format!("cannot set up tracking information; starting point '{upstream}' is not a branch")
            .into(),
    )
}

fn show(repo: &Repository, cfg: &Config, name: &str, offline: bool) -> CmdResult {
    let url = network::url(cfg, name, false);
    let advert = (!offline)
        .then(|| network::advertisement(&url, repo.algo(), cfg, name))
        .transpose()?;
    println!("* remote {name}\n  Fetch URL: {url}");
    for push in network::urls(cfg, name, true) {
        println!("  Push  URL: {push}");
    }
    let head = advert
        .as_ref()
        .and_then(|ad| ad.capabilities.get("symref"))
        .and_then(|s| s.strip_prefix("HEAD:refs/heads/"))
        .unwrap_or(if offline {
            "(not queried)"
        } else {
            "(unknown)"
        });
    println!("  HEAD branch: {head}");
    let prefix = format!("refs/remotes/{name}/");
    let mut branches = BTreeMap::new();
    let refs = repo.refs().list()?;
    let mut pushes = Vec::new();
    if let Some(ad) = advert {
        for r in ad.refs {
            let Some(b) = r.name.strip_prefix("refs/heads/") else {
                continue;
            };
            let tracking = format!("{prefix}{b}");
            let status = if refs.contains_key(&tracking) {
                "tracked".into()
            } else {
                format!("new (next fetch will store in remotes/{name})")
            };
            branches.insert(b.to_string(), status);
            if let Some(local) = refs.get(&r.name) {
                let state = if *local == r.id {
                    "up to date"
                } else if puregit::walk::is_ancestor(repo.objects(), &r.id, local).unwrap_or(false)
                {
                    "fast-forwardable"
                } else {
                    "local out of date"
                };
                pushes.push((b.to_string(), state));
            }
        }
    } else {
        for key in refs.keys() {
            if let Some(b) = key.strip_prefix(&prefix)
                && b != "HEAD"
            {
                branches.insert(b.to_owned(), String::new());
            }
        }
    }
    if !branches.is_empty() {
        let width = branches.keys().map(String::len).max().unwrap_or(0);
        println!(
            "  Remote branch{}:{}",
            if branches.len() > 1 { "es" } else { "" },
            if offline { " (status not queried)" } else { "" }
        );
        for (branch, status) in branches {
            if offline {
                println!("    {branch}");
            } else {
                println!("    {branch:width$} {status}");
            }
        }
    }
    let pulls = cfg
        .subsections("branch")
        .into_iter()
        .filter_map(|b| {
            let (remote, source) = puregit::remote::branch_tracking(cfg, b)?;
            (remote == name).then_some((b, source))
        })
        .collect::<BTreeMap<_, _>>();
    if !pulls.is_empty() {
        println!(
            "  Local branch{} configured for 'git pull':",
            if pulls.len() > 1 { "es" } else { "" }
        );
        let width = pulls.keys().map(|b| b.len()).max().unwrap_or(0);
        for (b, source) in pulls {
            println!(
                "    {b:width$} merges with remote {}",
                source.strip_prefix("refs/heads/").unwrap_or(&source)
            );
        }
    }
    if offline {
        println!(
            "  Local ref configured for 'git push' (status not queried):\n    (matching) pushes to (matching)"
        );
    } else if !pushes.is_empty() {
        println!(
            "  Local ref{} configured for 'git push':",
            if pushes.len() > 1 { "s" } else { "" }
        );
        let width = pushes.iter().map(|(b, _)| b.len()).max().unwrap_or(0);
        for (b, state) in pushes {
            println!("    {b:width$} pushes to {b:width$} ({state})");
        }
    }
    Ok(())
}
