//! Select remote refs, transfer the requested objects and update tracking refs.
use super::*;
use puregit::config::Config;
use puregit::protocol::AdvertisedRef;
use puregit::remote::Refspec;
use puregit::transport::Service;
use puregit::vfs::{StdFs, Vfs};

#[derive(Default)]
struct Options {
    quiet: bool,
    progress: bool,
    tags: Option<bool>,
    prune: Option<bool>,
    force: bool,
    append: bool,
    no_write: bool,
    dry: bool,
    all: bool,
    depth: Option<u32>,
    filter: Option<String>,
    args: Vec<String>,
    merge: Vec<String>,
}

fn parse(args: &[String], pull: bool) -> Result<Options, Fail> {
    let mut opts = Options::default();
    let mut args = args.iter();
    let cmd = if pull { "pull" } else { "fetch" };
    let syn = "[<options>] [<repository> [<refspec>...]]";
    while let Some(s) = args.next() {
        let (key, value) = s.split_once('=').unwrap_or((s, ""));
        let mut value = || {
            if !value.is_empty() {
                Ok(value.to_string())
            } else {
                args.next().cloned().ok_or_else(|| usage(cmd, syn))
            }
        };
        match key {
            "-q" | "--quiet" => opts.quiet = true,
            "-v" | "--verbose" | "--progress" => opts.progress = true,
            "--no-progress" => opts.progress = false,
            "-t" | "--tags" => opts.tags = Some(true),
            "-n" | "--no-tags" => opts.tags = Some(false),
            "-p" | "--prune" => opts.prune = Some(true),
            "--no-prune" => opts.prune = Some(false),
            "--all" if !pull => opts.all = true,
            "-f" | "--force" => opts.force = true,
            "-a" | "--append" => opts.append = true,
            "--no-write-fetch-head" if !pull => opts.no_write = true,
            "--dry-run" => opts.dry = true,
            "--depth" => {
                opts.depth = Some(
                    value()?
                        .parse()
                        .ok()
                        .filter(|d| *d > 0)
                        .ok_or("invalid depth")?,
                )
            }
            "--filter" => opts.filter = Some(value()?),
            "--unshallow" => opts.depth = Some(i32::MAX as u32),
            "--no-rebase" if pull => (),
            "--ff-only"
            | "--ff"
            | "--no-ff"
            | "--no-edit"
            | "--no-commit"
            | "--allow-unrelated-histories"
                if pull =>
            {
                opts.merge.push(s.clone())
            }
            "--" => {
                opts.args.extend(args.cloned());
                break;
            }
            _ if s.starts_with('-') => return Err(unknown_option(cmd, s, syn)),
            _ => opts.args.push(s.clone()),
        }
    }
    if opts.all && !opts.args.is_empty() {
        return Err("fetch --all does not take a repository argument".into());
    }
    Ok(opts)
}

struct Selected {
    source: AdvertisedRef,
    merge: bool,
    automatic: bool,
}

fn destination(name: &str) -> Result<String, Fail> {
    let full = if name.starts_with("refs/") {
        name.into()
    } else if name.starts_with("heads/")
        || name.starts_with("tags/")
        || name.starts_with("remotes/")
    {
        format!("refs/{name}")
    } else {
        format!("refs/heads/{name}")
    };
    if !puregit::refs::is_valid_ref_name(&full) {
        return Err(format!("invalid destination ref '{full}'").into());
    }
    Ok(full)
}

fn description(name: &str, url: &str) -> String {
    let url = url
        .trim_end_matches('/')
        .strip_suffix(".git")
        .unwrap_or(url.trim_end_matches('/'));
    // FETCH_HEAD is recorded in the repository. Omit URL userinfo.
    let mut url = url.replace('\n', "\\n");
    if let Some((scheme, rest)) = url.split_once("://") {
        let authority = rest.split('/').next().unwrap_or(rest);
        if let Some(at) = authority.rfind('@') {
            url = format!("{scheme}://{}", &rest[at + 1..]);
        }
    }
    if name == "HEAD" {
        return url;
    }
    let kind = if let Some(branch) = name.strip_prefix("refs/heads/") {
        format!("branch '{branch}'")
    } else if let Some(tag) = name.strip_prefix("refs/tags/") {
        format!("tag '{tag}'")
    } else {
        format!("'{name}'")
    };
    format!("{kind} of {url}")
}

fn fetch_one(
    repo: &mut Repository,
    cfg: &Config,
    name: &str,
    opts: &Options,
    append: bool,
) -> Result<Vec<ObjectId>, Fail> {
    let url = network::url(cfg, name, false);
    let tracking = cfg
        .get_all("remote", Some(name), "fetch")
        .into_iter()
        .map(Refspec::parse)
        .collect::<puregit::Result<Vec<_>>>()?;
    let explicit = opts.args.len() > 1;
    let upstream = head_branch(repo)
        .and_then(|head| puregit::remote::branch_tracking(cfg, head.strip_prefix("refs/heads/")?))
        .filter(|(remote, _)| remote == name)
        .map(|(_, src)| src);
    let mut specs = if explicit {
        opts.args[1..]
            .iter()
            .map(|s| Refspec::parse(s))
            .collect::<puregit::Result<Vec<_>>>()?
    } else {
        tracking.clone()
    };
    if specs.is_empty() {
        specs.push(Refspec::parse("HEAD")?);
    }
    let tags = opts
        .tags
        .or_else(|| match cfg.get("remote", Some(name), "tagopt") {
            Some("--no-tags") => Some(false),
            Some("--tags") => Some(true),
            _ => None,
        });
    let prune = opts
        .prune
        .or_else(|| cfg.get_bool("remote", Some(name), "prune"))
        .or_else(|| cfg.get_bool("fetch", None, "prune"))
        .unwrap_or(false);
    let users = repo.worktree_list()?;
    let existing = repo.refs().list()?;
    let mut updates = BTreeMap::<String, (ObjectId, bool)>::new();
    let mut selected = Vec::new();
    let mut stale = Vec::new();
    if !opts.dry && !opts.no_write && !append {
        StdFs::new(repo.git_dir()).write("FETCH_HEAD", b"")?;
    }
    network::connect(&url, repo.algo(), |transport, local| {
        let mut ad = transport.discover(Service::UploadPack)?;
        let names: BTreeSet<_> = ad.refs.iter().map(|r| r.name.as_str()).collect();
        let mut negative = Vec::new();
        specs.retain_mut(|spec| {
            if let Some(neg) = spec.src.strip_prefix('^') {
                negative.push(Refspec {
                    force: false,
                    src: neg.into(),
                    dst: String::new(),
                });
                return false;
            }
            true
        });
        let excluded = |name: &str| negative.iter().any(|s| s.dst_for(name).is_some());
        for spec in &mut specs {
            if spec.src.is_empty() {
                spec.src = "HEAD".into();
            }
            if !spec.src.contains('*') && !names.contains(spec.src.as_str()) {
                let branch = format!("refs/heads/{}", spec.src);
                let tag = format!("refs/tags/{}", spec.src);
                if names.contains(branch.as_str()) {
                    spec.src = branch;
                } else if names.contains(tag.as_str()) {
                    spec.src = tag;
                } else if explicit {
                    return Err(format!("couldn't find remote ref {}", spec.src).into());
                }
            }
        }
        if prune {
            for (dst, id) in &existing {
                if !dst.starts_with("refs/") {
                    continue;
                }
                for rule in &specs {
                    if rule.dst.is_empty() || !rule.dst.contains('*') {
                        continue;
                    }
                    if let Some(src) = rule.src_for(dst)
                        && !excluded(&src)
                        && !names.contains(src.as_str())
                        && !users.iter().any(|w| w.uses(dst))
                        && matches!(repo.refs().lookup(dst)?, Reference::Direct(_))
                    {
                        stale.push((dst.clone(), *id));
                        break;
                    }
                }
            }
        }
        let mut auto = Vec::new();
        for r in &ad.refs {
            if r.id.is_zero() || excluded(&r.name) {
                continue;
            }
            if r.name != "HEAD"
                && (!r.name.starts_with("refs/") || !puregit::refs::is_valid_ref_name(&r.name))
            {
                return Err("invalid advertised ref".into());
            }
            let tag = r.name.starts_with("refs/tags/");
            let mut matched = false;
            let mut merge = false;
            let mut add = |dst: &str, force: bool| -> CmdResult {
                let dst = destination(dst)?;
                if users.iter().any(|w| w.uses(&dst)) {
                    return Err(format!(
                        "refusing to fetch into branch '{dst}' checked out in a worktree"
                    )
                    .into());
                }
                if let Some((old, _)) = updates.insert(dst.clone(), (r.id, force || opts.force))
                    && old != r.id
                {
                    return Err(format!("cannot fetch two refs to '{dst}'").into());
                }
                Ok(())
            };
            for rule in &specs {
                if let Some(dst) = rule.dst_for(&r.name) {
                    matched = true;
                    merge |= explicit
                        || upstream.as_ref() == Some(&r.name)
                        || (tracking.is_empty() && r.name == "HEAD");
                    if !rule.dst.is_empty() {
                        add(&dst, rule.force)?;
                    }
                }
            }
            if explicit && matched {
                for rule in &tracking {
                    if !rule.dst.is_empty()
                        && let Some(dst) = rule.dst_for(&r.name)
                    {
                        add(&dst, rule.force)?;
                    }
                }
            }
            if tag && tags == Some(true) {
                matched = true;
                add(&r.name, false)?;
            }
            if matched {
                selected.push(Selected {
                    source: r.clone(),
                    merge,
                    automatic: false,
                });
            } else if tag && tags.is_none() && !existing.contains_key(&r.name) {
                auto.push(r.clone());
            }
        }
        // Auto-follow tags only when they point into the requested history.
        // A local source can peel annotated tags before the transfer.
        if !updates.is_empty() && !auto.is_empty() {
            let mut wanted: BTreeSet<_> = selected.iter().map(|s| s.source.id).collect();
            let candidates = auto
                .into_iter()
                .map(|r| {
                    let target = local
                        .and_then(|src| peel_tags(src, r.id).ok())
                        .unwrap_or(r.id);
                    (r, target)
                })
                .collect::<Vec<_>>();
            if let Some(src) = local {
                let mut missing: BTreeSet<_> = candidates
                    .iter()
                    .map(|(_, id)| *id)
                    .filter(|id| !wanted.contains(id) && !repo.objects().contains(id))
                    .collect();
                if !missing.is_empty() && opts.depth.is_none() {
                    let tips: Vec<_> = selected
                        .iter()
                        .filter(|s| {
                            s.source.name.starts_with("refs/heads/") || s.source.name == "HEAD"
                        })
                        .map(|s| s.source.id)
                        .collect();
                    // Walk all tips once. Repeating an ancestry query per tag
                    // makes a fresh fetch quadratic in long histories.
                    for entry in puregit::walk::RevWalk::new(src.objects(), &tips) {
                        let (id, _) = entry?;
                        if missing.remove(&id) {
                            wanted.insert(id);
                        }
                        if missing.is_empty() {
                            break;
                        }
                    }
                }
            }
            for (r, target) in candidates {
                if repo.objects().contains(&target) || wanted.contains(&target) {
                    updates.insert(r.name.clone(), (r.id, false));
                    selected.push(Selected {
                        source: r,
                        merge: false,
                        automatic: true,
                    });
                }
            }
        }
        if opts.dry {
            return Ok(());
        }
        ad.refs = selected.iter().map(|s| s.source.clone()).collect();
        let outcome = puregit::client::fetch_advertised(
            repo,
            transport,
            ad,
            opts.depth,
            opts.filter.clone(),
        )?;
        if opts.progress && !opts.quiet {
            eprintln!("Received {} objects", outcome.received_objects);
        }
        Ok(())
    })?;
    if opts.dry {
        return Ok(Vec::new());
    }
    for (dst, (new, force)) in &updates {
        if !repo.objects().contains(new) {
            return Err(format!("remote did not send {new}").into());
        }
        if dst.starts_with("refs/heads/") && !matches!(repo.read_object(new)?, Object::Commit(_)) {
            return Err(format!("refusing non-commit for '{dst}'").into());
        }
        if let Some(old) = existing.get(dst)
            && old != new
            && !force
            && (dst.starts_with("refs/tags/")
                || dst.starts_with("refs/heads/")
                    && !puregit::walk::is_ancestor(repo.objects(), old, new)?)
        {
            return Err(Fail::Code(
                1,
                format!(" ! [rejected] {dst} (non-fast-forward)"),
            ));
        }
    }
    let zero = ObjectId::zero(repo.algo());
    for (dst, (id, _)) in &updates {
        let old = existing.get(dst);
        if old == Some(id) {
            continue;
        }
        let expected = old.copied().map_or(Expected::Missing, Expected::from);
        repo.refs()
            .update_if(dst, &Reference::Direct(*id), &expected)?;
        repo.write_reflog(
            dst,
            old.unwrap_or(&zero),
            id,
            &format!(
                "fetch {name}: {}",
                if old.is_some() {
                    "fast-forward"
                } else {
                    "storing ref"
                }
            ),
        );
        if !opts.quiet {
            eprintln!("   {} -> {dst}", id.to_hex_short(7));
        }
    }
    for (dst, id) in &stale {
        repo.refs().delete_if(dst, &Expected::from(*id))?;
        if !opts.quiet {
            eprintln!(" - [deleted] -> {dst}");
        }
    }
    selected.sort_by_key(|s| (!s.merge, s.automatic));
    if !opts.no_write {
        let fs = StdFs::new(repo.git_dir());
        let mut data = if append && fs.exists("FETCH_HEAD") {
            fs.read("FETCH_HEAD")?
        } else {
            Vec::new()
        };
        for s in &selected {
            let marker = if s.merge { "" } else { "not-for-merge" };
            let desc = description(&s.source.name, &url);
            data.extend_from_slice(format!("{}\t{marker}\t{desc}\n", s.source.id).as_bytes());
        }
        fs.write("FETCH_HEAD", &data)?;
    }
    Ok(selected
        .into_iter()
        .filter(|s| s.merge)
        .map(|s| s.source.id)
        .collect())
}

pub(super) fn run(args: &[String], pull: bool) -> CmdResult {
    let mut opts = parse(args, pull)?;
    let mut repo = open_here()?;
    let cfg = repo.effective_config()?;
    if pull {
        work_tree(&repo, "pull")?;
        if repo.merge_state()?.is_some() {
            return Err("You have not concluded your merge (MERGE_HEAD exists).".into());
        }
        if repo.index()?.entries.iter().any(|e| e.stage != 0) {
            return Err(unresolved(&repo, "Pulling")?);
        }
    }
    if opts.all {
        for (i, name) in cfg.subsections("remote").into_iter().enumerate() {
            fetch_one(&mut repo, &cfg, name, &opts, opts.append || i > 0)?;
        }
        return Ok(());
    }
    let name = opts
        .args
        .first()
        .cloned()
        .unwrap_or_else(|| network::default_remote(&repo, &cfg));
    let heads = fetch_one(&mut repo, &cfg, &name, &opts, opts.append)?;
    if pull && !opts.dry {
        let [id] = heads.as_slice() else {
            return Err(Fail::Code(
                1,
                "There is no single branch to merge. Specify a branch to pull.".into(),
            ));
        };
        if opts.quiet {
            opts.merge.push("--quiet".into());
        }
        if !opts
            .merge
            .iter()
            .any(|s| matches!(s.as_str(), "--ff" | "--no-ff" | "--ff-only"))
        {
            match cfg.get("pull", None, "ff") {
                Some("only") => opts.merge.push("--ff-only".into()),
                Some(v) if is_false(v) => opts.merge.push("--no-ff".into()),
                _ => (),
            }
        }
        opts.merge.push(id.to_hex());
        cmd_merge(&opts.merge)?;
    }
    Ok(())
}
