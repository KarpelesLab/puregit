//! Push refspecs with explicit expected old tips, including force-with-lease.
use super::*;
use puregit::config::Config;
use puregit::protocol::RefUpdateCommand;
use puregit::remote::{Refspec, Remote};
use puregit::transport::Service;

#[derive(Default)]
struct Options {
    quiet: bool,
    force: bool,
    atomic: bool,
    upstream: bool,
    all: bool,
    tags: bool,
    delete: bool,
    dry_run: bool,
    no_verify: bool,
    leases: Vec<String>,
    args: Vec<String>,
}

fn parse(args: &[String]) -> Result<Options, Fail> {
    let mut opts = Options::default();
    let syn = "[--force-with-lease[=<ref>[:<expect>]]] [-u] [<repository> [<refspec>...]]";
    let mut args = args.iter();
    while let Some(s) = args.next() {
        match s.as_str() {
            "--quiet" => opts.quiet = true,
            "--force" => opts.force = true,
            "--force-with-lease" => opts.leases.push(String::new()),
            "--no-force-with-lease" => opts.leases.clear(),
            "--delete" => opts.delete = true,
            "--no-verify" => opts.no_verify = true,
            "--verify" => opts.no_verify = false,
            "--dry-run" => opts.dry_run = true,
            "--atomic" => opts.atomic = true,
            "--all" | "--branches" => opts.all = true,
            "--tags" => opts.tags = true,
            "--set-upstream" => opts.upstream = true,
            "--progress" | "--verbose" => opts.quiet = false,
            "--" => {
                opts.args.extend(args.cloned());
                break;
            }
            v if v.starts_with("--force-with-lease=") => opts.leases.push(v[19..].into()),
            v if v.starts_with('-') => {
                for option in v.chars().skip(1) {
                    match option {
                        'q' => opts.quiet = true,
                        'v' => opts.quiet = false,
                        'u' => opts.upstream = true,
                        'd' => opts.delete = true,
                        'n' => opts.dry_run = true,
                        'f' => opts.force = true,
                        _ => return Err(unknown_option("push", v, syn)),
                    }
                }
            }
            _ => opts.args.push(s.clone()),
        }
    }
    if opts.delete && opts.args.len() < 2 {
        return Err("--delete doesn't make sense without any refs".into());
    }
    if opts.all && (opts.tags || opts.args.len() > 1 || opts.delete) {
        return Err(usage("push", syn));
    }
    Ok(opts)
}

struct Update {
    command: RefUpdateCommand,
    source: String,
    tracking: Option<(String, Option<ObjectId>)>,
}

fn destination(dst: &str, src: &str, refs: &BTreeMap<String, ObjectId>) -> Result<String, Fail> {
    let branch = format!("refs/heads/{dst}");
    let tag = format!("refs/tags/{dst}");
    let name = if dst.starts_with("refs/") {
        dst.into()
    } else if refs.contains_key(&branch) && refs.contains_key(&tag) {
        return Err(format!("dst refspec {dst} matches more than one").into());
    } else if refs.contains_key(&tag)
        || !refs.contains_key(&branch) && src.starts_with("refs/tags/")
    {
        tag
    } else {
        branch
    };
    if !puregit::refs::is_valid_ref_name(&name) {
        return Err(format!("invalid ref '{name}'").into());
    }
    Ok(name)
}

fn default_spec(repo: &Repository, cfg: &Config, remote: &str) -> Result<String, Fail> {
    let current = head_branch(repo).ok_or("You are not currently on a branch.")?;
    let name = current
        .strip_prefix("refs/heads/")
        .ok_or("invalid current branch")?;
    let upstream = puregit::remote::branch_tracking(cfg, name);
    match cfg.get("push", None, "default").unwrap_or("simple") {
        "nothing" => {
            Err("You didn't specify any refspecs to push, and push.default is \"nothing\".".into())
        }
        "current" => Ok(current),
        "matching" => Ok(":".into()),
        "simple" if upstream.as_ref().is_some_and(|(r, _)| r != remote) => Ok(current),
        "simple" | "upstream" | "tracking" => {
            let Some((r, merge)) = upstream else {
                return Err(format!("The current branch {name} has no upstream branch.").into());
            };
            if remote != r {
                return Err("the specified remote is not the upstream".into());
            }
            if cfg.get("push", None, "default").unwrap_or("simple") == "simple" && current != merge
            {
                return Err("The upstream branch of your current branch does not match the name of your current branch.".into());
            }
            Ok(format!("{current}:{merge}"))
        }
        value => Err(format!("invalid push.default value '{value}'").into()),
    }
}

fn refspecs(
    repo: &Repository,
    cfg: &Config,
    remote: &str,
    opts: &Options,
    refs: &BTreeMap<String, ObjectId>,
) -> Result<Vec<Refspec>, Fail> {
    let mut input = opts.args.iter().skip(1).cloned().collect::<Vec<_>>();
    if opts.all {
        input.push("refs/heads/*:refs/heads/*".into());
    }
    if opts.tags {
        input.push("refs/tags/*:refs/tags/*".into());
    }
    if input.is_empty() {
        input.extend(
            cfg.get_all("remote", Some(remote), "push")
                .into_iter()
                .map(str::to_owned),
        );
    }
    if input.is_empty() {
        if opts.upstream || cfg.get_bool("push", None, "autoSetupRemote") == Some(true) {
            input.push(head_branch(repo).ok_or("not on a branch")?);
        } else {
            input.push(default_spec(repo, cfg, remote)?);
        }
    }
    let mut specs = Vec::new();
    for value in input {
        if opts.delete {
            if value.contains(':') || value.contains('*') {
                return Err("invalid delete refspec".into());
            }
            specs.push(Refspec {
                src: String::new(),
                dst: value,
                force: false,
            });
            continue;
        }
        let spec = Refspec::parse(&value)?;
        if spec.src.contains('*') || value == ":" {
            let local = repo.refs().list()?;
            for name in local.keys() {
                if value == ":" && name.starts_with("refs/heads/") && refs.contains_key(name) {
                    specs.push(Refspec {
                        src: name.clone(),
                        dst: name.clone(),
                        force: false,
                    });
                } else if let Some(dst) = spec.dst_for(name) {
                    specs.push(Refspec {
                        src: name.clone(),
                        dst,
                        force: spec.force,
                    });
                }
            }
        } else {
            specs.push(spec);
        }
    }
    Ok(specs)
}

fn plan(
    repo: &Repository,
    remote: Option<&Remote>,
    refs: &BTreeMap<String, ObjectId>,
    spec: Refspec,
    opts: &Options,
) -> Result<Update, Fail> {
    let zero = ObjectId::zero(repo.algo());
    let from_head = spec.src == "HEAD";
    let mut source = spec.src.clone();
    let new = if source.is_empty() {
        zero
    } else {
        if let Some(name) = dwim_ref_name(repo, &source) {
            source = repo.refs().follow(&name)?;
        }
        resolve_rev(repo, &source)
            .map_err(|_| Fail::Code(1, format!("error: src refspec {source} does not match any")))?
    };
    let dst = if spec.dst.is_empty() {
        if !source.starts_with("refs/") {
            return Err("a destination branch is required for this source".into());
        }
        source.clone()
    } else {
        spec.dst
    };
    let name = destination(&dst, &source, refs)?;
    let old = refs.get(&name).copied().unwrap_or(zero);
    let tracking = remote
        .and_then(|r| r.map_fetch(&name))
        .filter(|local| {
            local.starts_with("refs/remotes/") && puregit::refs::is_valid_ref_name(local)
        })
        .map(|local| {
            let previous = repo.refs().resolve(&local).ok();
            (local, previous)
        });
    let reject =
        |reason: &str| Fail::Code(1, format!(" ! [rejected] {source} -> {name} ({reason})"));
    if old.is_zero() && new.is_zero() {
        return Err(reject("remote ref does not exist"));
    }
    if old != new {
        let mut force = spec.force || opts.force;
        for rule in &opts.leases {
            let (target, expected) = rule
                .split_once(':')
                .map_or((rule.as_str(), None), |(name, id)| (name, Some(id)));
            if !target.is_empty()
                && target != name
                && name.strip_prefix("refs/heads/") != Some(target)
            {
                continue;
            }
            let expect = match expected {
                Some("") => zero,
                Some(rev) => resolve_rev(repo, rev)?,
                None => tracking.as_ref().and_then(|(_, id)| *id).unwrap_or(zero),
            };
            if expect != old {
                return Err(reject("stale info"));
            }
            force = true;
        }
        if !new.is_zero()
            && name.starts_with("refs/heads/")
            && !matches!(repo.objects().read_object(&new)?, Object::Commit(_))
        {
            return Err(reject("not a commit"));
        }
        if !force && !old.is_zero() && !new.is_zero() {
            if name.starts_with("refs/tags/") {
                return Err(reject("already exists"));
            }
            if !repo.objects().contains(&old)
                || !puregit::walk::is_ancestor(repo.objects(), &old, &new)?
            {
                return Err(reject("non-fast-forward"));
            }
        }
    }
    if from_head {
        source = "HEAD".into();
    }
    Ok(Update {
        command: RefUpdateCommand { name, old, new },
        source,
        tracking,
    })
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let opts = parse(args)?;
    let repo = open_here()?;
    let cfg = repo.effective_config()?;
    let branch = head_branch(&repo);
    let remote = opts
        .args
        .first()
        .cloned()
        .or_else(|| {
            branch
                .as_deref()?
                .strip_prefix("refs/heads/")
                .and_then(|b| cfg.get("branch", Some(b), "pushRemote"))
                .map(str::to_owned)
        })
        .or_else(|| cfg.get("remote", None, "pushDefault").map(str::to_owned))
        .unwrap_or_else(|| network::default_remote(&repo, &cfg));
    let configured = Remote::from_config(&cfg, &remote);
    let mut urls = network::urls(&cfg, &remote, true);
    if urls.is_empty() {
        urls.push(network::url(&cfg, &remote, true));
    }
    for url in urls {
        network::connect(&url, repo.algo(), &cfg, &remote, |transport, _| {
            let ad = transport.discover(Service::ReceivePack)?;
            let refs = ad.refs.iter().map(|r| (r.name.clone(), r.id)).collect();
            let mut updates = Vec::new();
            for spec in refspecs(&repo, &cfg, &remote, &opts, &refs)? {
                updates.push(plan(&repo, configured.as_ref(), &refs, spec, &opts)?);
            }
            if !opts.no_verify {
                let hooks = hooks::Hooks::new(&repo)?;
                if hooks.installed("pre-push")? {
                    let mut input = Vec::new();
                    for update in &updates {
                        let RefUpdateCommand { name, old, new } = &update.command;
                        if new != old {
                            let src = if new.is_zero() {
                                "(delete)"
                            } else {
                                &update.source
                            };
                            writeln!(input, "{src} {new} {name} {old}")?;
                        }
                    }
                    hooks
                        .check("pre-push", &[remote.as_ref(), url.as_ref()], Some(&input))
                        .map_err(|e| match e {
                            Fail::Code(..) => {
                                Fail::Code(1, format!("error: failed to push some refs to '{url}'"))
                            }
                            other => other,
                        })?;
                }
            }
            if opts.dry_run {
                return Ok(());
            }
            let commands: Vec<_> = updates
                .iter()
                .filter(|u| u.command.new != u.command.old)
                .map(|u| u.command.clone())
                .collect();
            let report = if commands.is_empty() {
                None
            } else {
                Some(puregit::client::push_updates(
                    &repo,
                    transport,
                    &ad,
                    commands,
                    opts.atomic,
                )?)
            };
            if let Some(report) = &report
                && let Err(e) = &report.unpack
            {
                return Err(Fail::Code(1, format!("remote unpack failed: {e}")));
            }
            let mut rejected = false;
            for update in updates {
                let RefUpdateCommand { name, old, new } = update.command;
                if old != new {
                    if let Some(report) = &report
                        && let Some(result) = report.refs.iter().find(|r| r.name == name)
                        && let Err(why) = &result.result
                    {
                        eprintln!(" ! [remote rejected] {name} ({why})");
                        rejected = true;
                        continue;
                    }
                    if !opts.quiet {
                        eprintln!("   {} -> {name}", update.source);
                    }
                }
                if let Some((dst, previous)) = update.tracking {
                    let expected = previous.map_or(Expected::Missing, Expected::from);
                    if new.is_zero() {
                        repo.refs().delete_if(&dst, &expected)?;
                    } else if previous != Some(new) {
                        repo.refs()
                            .update_if(&dst, &Reference::Direct(new), &expected)?;
                        repo.write_reflog(
                            &dst,
                            &previous.unwrap_or_else(|| ObjectId::zero(repo.algo())),
                            &new,
                            "update by push",
                        );
                    }
                }
                if (opts.upstream
                    || opts.args.len() <= 1
                        && cfg.get_bool("push", None, "autoSetupRemote") == Some(true))
                    && let Some(branch) = (if update.source == "HEAD" {
                        branch.as_deref()
                    } else {
                        Some(update.source.as_str())
                    })
                    .and_then(|src| src.strip_prefix("refs/heads/"))
                    && name.starts_with("refs/heads/")
                {
                    remote::set_tracking(&repo, branch, &remote, &name, opts.quiet)?;
                }
            }
            if rejected {
                return Err(Fail::Code(
                    1,
                    format!("error: failed to push some refs to '{remote}'"),
                ));
            }
            Ok(())
        })?;
    }
    Ok(())
}
