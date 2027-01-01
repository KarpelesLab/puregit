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
    verbose: bool,
    porcelain: bool,
    atomic: bool,
    show_forced: Option<bool>,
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
    rebase: Option<PullMode>,
    autostash: Option<bool>,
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
            "-v" | "--verbose" => {
                opts.verbose = true;
                opts.quiet = false;
            }
            "--progress" => opts.progress = true,
            "--porcelain" if !pull => opts.porcelain = true,
            "--atomic" => opts.atomic = true,
            "--no-atomic" => opts.atomic = false,
            "--show-forced-updates" => opts.show_forced = Some(true),
            "--no-show-forced-updates" => opts.show_forced = Some(false),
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
            "-r" | "--rebase" if pull => {
                opts.rebase = Some(if s.contains('=') {
                    pull_mode(s.split_once('=').unwrap().1, "--rebase")?
                } else {
                    PullMode::Rebase
                })
            }
            "--no-rebase" if pull => opts.rebase = Some(PullMode::Merge),
            "--autostash" if pull => opts.autostash = Some(true),
            "--no-autostash" if pull => opts.autostash = Some(false),
            "--ff-only"
            | "--ff"
            | "--no-ff"
            | "--no-edit"
            | "--no-verify"
            | "--verify"
            | "--no-commit"
            | "--squash"
            | "--signoff"
            | "-Xours"
            | "-Xtheirs"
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
    let url = network::display_url(url);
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

mod report;
use report::Update;

fn fetch_one(
    repo: &mut Repository,
    cfg: &Config,
    name: &str,
    opts: &Options,
    append: bool,
) -> Result<Vec<(ObjectId, String)>, Fail> {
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
    let mut updates = BTreeMap::<String, Update>::new();
    let mut heads = Vec::new();
    let mut order = BTreeMap::new();
    let mut selected = Vec::new();
    let mut stale = Vec::new();
    let mut follow = network::TagCandidates::new();
    if !opts.dry && !opts.no_write && !append {
        StdFs::new(repo.git_dir()).write("FETCH_HEAD", b"")?;
    }
    let previewed = network::connect(&url, repo.algo(), cfg, name, |transport, local| {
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
            let mut add = |dst: &str, force: bool, rank: usize| -> CmdResult {
                let dst = destination(dst)?;
                if let Some(w) = users.iter().find(|w| w.uses(&dst)) {
                    return Err(format!(
                        "refusing to fetch into branch '{dst}' checked out at '{}'",
                        w.path.display()
                    )
                    .into());
                }
                let update = updates
                    .entry(dst.clone())
                    .or_insert_with(|| Update::new(r, dst.clone(), rank));
                if update.new != r.id {
                    return Err(format!("cannot fetch two refs to '{dst}'").into());
                }
                update.force |= force || opts.force;
                Ok(())
            };
            for (rank, rule) in specs.iter().enumerate() {
                if let Some(dst) = rule.dst_for(&r.name) {
                    matched = true;
                    order.entry(r.name.clone()).or_insert(rank);
                    merge |= explicit
                        || upstream.as_ref() == Some(&r.name)
                        || (tracking.is_empty() && r.name == "HEAD");
                    if !rule.dst.is_empty() {
                        add(
                            &dst,
                            rule.force,
                            if merge { rank } else { specs.len() + rank },
                        )?;
                    } else if !opts.no_write || opts.dry {
                        heads.push(Update::new(r, "FETCH_HEAD".into(), rank));
                    }
                }
            }
            if explicit && matched {
                for rule in &tracking {
                    if !rule.dst.is_empty()
                        && let Some(dst) = rule.dst_for(&r.name)
                    {
                        add(&dst, rule.force, specs.len() + 1 + order[&r.name])?;
                    }
                }
            }
            if tag && tags == Some(true) {
                matched = true;
                add(&r.name, false, specs.len() * 2)?;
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
        // Network transports can ask the server to include tag objects
        // for the selected history. Check actual targets after ingestion.
        if local.is_none() && !updates.is_empty() {
            for r in auto.drain(..) {
                let target = ad.peeled.get(&r.name).copied().unwrap_or(r.id);
                follow.insert(r.name, (r.id, target));
            }
        }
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
                    updates.insert(r.name.clone(), Update::new(&r, r.name.clone(), usize::MAX));
                    selected.push(Selected {
                        source: r,
                        merge: false,
                        automatic: true,
                    });
                }
            }
        }
        // Dry runs need the actual ancestry for force checks. For local
        // transfers the source is already available for inspection.
        if opts.dry
            && let Some(src) = local
        {
            return report::finish(
                repo, src, cfg, opts, &url, name, &existing, &updates, &heads, &stale,
            )
            .map(|_| true);
        }
        ad.refs = selected.iter().map(|s| s.source.clone()).collect();
        let filter = opts.filter.clone().or_else(|| {
            cfg.get("remote", Some(name), "partialclonefilter")
                .map(str::to_owned)
        });
        if !opts.dry
            && opts.depth.is_none()
            && !opts.atomic
            && !append
            && repo.shallow()?.is_empty()
        {
            clone::seed::refresh(repo, cfg, filter.as_deref());
        }
        let outcome = puregit::client::fetch_advertised_with_tags(
            repo,
            transport,
            ad,
            opts.depth.filter(|_| !opts.dry),
            filter,
            !follow.is_empty(),
        )?;
        if opts.progress && !opts.quiet && outcome.received_objects > 0 {
            eprintln!("Received {} objects", outcome.received_objects);
        }
        Ok(false)
    })?;
    if previewed {
        return Ok(Vec::new());
    }
    for source in network::follow_tags(repo, &url, follow, cfg, name)? {
        if updates.contains_key(&source.name) {
            continue;
        }
        updates.insert(
            source.name.clone(),
            Update::new(&source, source.name.clone(), usize::MAX),
        );
        selected.push(Selected {
            source,
            merge: false,
            automatic: true,
        });
    }
    let result = report::finish(
        repo, repo, cfg, opts, &url, name, &existing, &updates, &heads, &stale,
    );
    if opts.dry || opts.atomic && result.is_err() {
        return result.map(|_| Vec::new());
    }
    selected.sort_by_key(|s| {
        (
            !s.merge,
            s.automatic,
            order.get(&s.source.name).copied().unwrap_or(usize::MAX),
        )
    });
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
    result?;
    Ok(selected
        .into_iter()
        .filter(|s| s.merge)
        .map(|s| (s.source.id, description(&s.source.name, &url)))
        .collect())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PullMode {
    Merge,
    Rebase,
    RebaseMerges,
    Interactive,
}

fn pull_mode(value: &str, key: &str) -> Result<PullMode, Fail> {
    match value {
        "i" | "interactive" => Ok(PullMode::Interactive),
        "m" | "merges" => Ok(PullMode::RebaseMerges),
        _ => match status_bool(value) {
            Some(true) => Ok(PullMode::Rebase),
            Some(false) => Ok(PullMode::Merge),
            None => Err(format!("invalid value for '{key}': '{value}'").into()),
        },
    }
}

impl Options {
    fn configure_pull(&mut self, repo: &Repository, cfg: &Config) -> CmdResult {
        if !self
            .merge
            .iter()
            .any(|s| matches!(s.as_str(), "--ff" | "--ff-only" | "--no-ff"))
            && let Some(value) = cfg.get("pull", None, "ff")
        {
            let flag = match value {
                "only" if self.rebase.is_some() => "--ff",
                "only" => "--ff-only",
                _ => match status_bool(value) {
                    Some(true) => "--ff",
                    Some(false) => "--no-ff",
                    None => return Err(format!("invalid value for 'pull.ff': '{value}'").into()),
                },
            };
            self.merge.push(flag.into());
        }
        if self.rebase.is_none() {
            let branch = head_branch(repo);
            let branch = branch
                .as_deref()
                .and_then(|b| b.strip_prefix("refs/heads/"));
            self.rebase = if let Some(name) = branch
                && let Some(v) = cfg.get("branch", Some(name), "rebase")
            {
                Some(pull_mode(v, &format!("branch.{name}.rebase"))?)
            } else {
                cfg.get("pull", None, "rebase")
                    .map(|v| pull_mode(v, "pull.rebase"))
                    .transpose()?
            };
        }
        let rebasing = self.rebase.is_some_and(|mode| mode != PullMode::Merge);
        self.autostash = self
            .autostash
            .or_else(|| cfg.get_bool("pull", None, "autoStash"))
            .or_else(|| cfg.get_bool(if rebasing { "rebase" } else { "merge" }, None, "autoStash"));
        if rebasing && self.autostash != Some(true) {
            rebase::require_clean(repo, true)?;
        }
        Ok(())
    }

    fn integrate(
        mut self,
        repo: &Repository,
        args: &[String],
        heads: &[(ObjectId, String)],
        previous: Option<ObjectId>,
    ) -> CmdResult {
        let [(id, source)] = heads else {
            return Err(Fail::Code(
                1,
                "There is no single branch to merge. Specify a branch to pull.".into(),
            ));
        };
        let target =
            peel_to(repo, *id, ObjectType::Commit).map_err(|_| "expected a commit to pull")?;
        let head = match repo.head_id() {
            Ok(id) => Some(id),
            Err(puregit::Error::NotFound(_)) => None,
            Err(e) => return Err(e.into()),
        };
        let ff = self
            .merge
            .iter()
            .rev()
            .find(|s| matches!(s.as_str(), "--ff" | "--no-ff" | "--ff-only"))
            .map(String::as_str);
        let can_ff = match head {
            Some(ours) => puregit::walk::is_ancestor(repo.history(), &ours, &target)?,
            None => true,
        };
        if (ff == Some("--ff-only") || ff.is_none() && self.rebase.is_none())
            && !can_ff
            && let Some(ours) = head
            && !puregit::walk::is_ancestor(repo.history(), &target, &ours)?
        {
            if ff == Some("--ff-only") {
                return merge::not_fast_forward(repo);
            }
            eprintln!(
                r#"hint: You have divergent branches and need to specify how to reconcile them.
hint: You can do so by running one of the following commands sometime before
hint: your next pull:
hint:
hint:   git config pull.rebase false  # merge
hint:   git config pull.rebase true   # rebase
hint:   git config pull.ff only       # fast-forward only
hint:
hint: You can replace "git config" with "git config --global" to set a default
hint: preference for all repositories. You can also pass --rebase, --no-rebase,
hint: or --ff-only on the command line to override the configured default per
hint: invocation."#
            );
            return Err("Need to specify how to reconcile divergent branches.".into());
        }
        let mut action = "pull".to_owned();
        for arg in args {
            action.push(' ');
            let arg = if arg.contains("://") {
                description("HEAD", arg)
            } else {
                arg.clone()
            };
            action.push_str(&arg.replace(['\n', '\r', '\t'], " "));
        }
        let rebase =
            self.rebase.is_some_and(|mode| mode != PullMode::Merge) && ff != Some("--ff-only");
        if self.quiet {
            self.merge.push("--quiet".into());
        }
        if let Some(auto) = self.autostash {
            self.merge.push(
                if auto {
                    "--autostash"
                } else {
                    "--no-autostash"
                }
                .into(),
            );
        }
        if rebase && !can_ff {
            self.merge
                .retain(|s| !matches!(s.as_str(), "--ff" | "--no-ff" | "--no-edit"));
            if self.rebase == Some(PullMode::Interactive) {
                self.merge.push("--interactive".into());
            } else if self.rebase == Some(PullMode::RebaseMerges) {
                self.merge.push("--rebase-merges".into());
            }
            // After a forced upstream update the old tip can still identify
            // where our local work began. Only use it for this tracking branch.
            if let (Some(old), Some(head)) = (previous, head)
                && old != target
                && puregit::walk::is_ancestor(repo.history(), &old, &head)?
                && !puregit::walk::is_ancestor(repo.history(), &old, &target)?
            {
                self.merge
                    .extend(["--onto".into(), target.to_hex(), old.to_hex()]);
            } else {
                self.merge.push(target.to_hex());
            }
            return rebase::rebase(&self.merge, Some(action));
        }
        if rebase {
            self.merge.push("--ff-only".into());
        }
        self.merge.push(id.to_hex());
        merge::merge(&self.merge, Some((&action, source)))
    }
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
        opts.configure_pull(&repo, &cfg)?;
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
    let previous = if pull && opts.args.is_empty() {
        head_branch(&repo)
            .and_then(|b| upstream_ref(&repo, &b))
            .and_then(|r| repo.refs().resolve(&r).ok())
    } else {
        None
    };
    let heads = fetch_one(&mut repo, &cfg, &name, &opts, opts.append)?;
    if pull && !opts.dry {
        opts.integrate(&repo, args, &heads, previous)?;
    }
    Ok(())
}
