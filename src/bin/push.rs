//! Push refspecs with explicit expected old tips, including force-with-lease.
use super::*;
use puregit::config::Config;
use puregit::protocol::RefUpdateCommand;
use puregit::remote::{Refspec, Remote};
use puregit::transport::Service;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Signing {
    Off,
    Required,
    IfAsked,
}

fn signing_mode(value: &str) -> Result<Signing, Fail> {
    if value.eq_ignore_ascii_case("if-asked") {
        return Ok(Signing::IfAsked);
    }
    match status_bool(value) {
        Some(true) => Ok(Signing::Required),
        Some(false) => Ok(Signing::Off),
        None => Err(format!("invalid push signing mode: {value}").into()),
    }
}

#[derive(Default)]
struct Options {
    quiet: bool,
    signing: Option<Signing>,
    verbose: bool,
    porcelain: bool,
    progress: bool,
    force: bool,
    atomic: bool,
    upstream: bool,
    all: bool,
    tags: bool,
    delete: bool,
    dry_run: bool,
    no_verify: bool,
    leases: Vec<String>,
    options: Option<Vec<String>>,
    args: Vec<String>,
}

fn parse(args: &[String]) -> Result<Options, Fail> {
    let mut opts = Options::default();
    let syn = "[--force-with-lease[=<ref>[:<expect>]]] [-u] [<repository> [<refspec>...]]";
    let mut args = args.iter();
    while let Some(s) = args.next() {
        match s.as_str() {
            "--quiet" => opts.quiet = true,
            "--signed" => opts.signing = Some(Signing::Required),
            "--no-signed" => opts.signing = Some(Signing::Off),
            opt if opt.starts_with("--signed=") => opts.signing = Some(signing_mode(&opt[9..])?),
            "--force" => opts.force = true,
            "--force-with-lease" => opts.leases.push(String::new()),
            "--no-force-with-lease" => opts.leases.clear(),
            "--delete" => opts.delete = true,
            "--no-verify" => opts.no_verify = true,
            "--verify" => opts.no_verify = false,
            "--dry-run" => opts.dry_run = true,
            "--atomic" => opts.atomic = true,
            "--all" | "--branches" => opts.all = true,
            "--no-push-option" => opts.options = Some(Vec::new()),
            "--push-option" | "-o" => opts
                .options
                .get_or_insert_default()
                .push(args.next().ok_or_else(|| usage("push", syn))?.clone()),
            opt if opt.starts_with("--push-option=") => {
                opts.options.get_or_insert_default().push(opt[14..].into())
            }
            opt if opt.starts_with("-o") => {
                opts.options.get_or_insert_default().push(opt[2..].into())
            }
            "--tags" => opts.tags = true,
            "--set-upstream" => opts.upstream = true,
            "--progress" => opts.progress = true,
            "--no-progress" => opts.progress = false,
            "--verbose" => {
                opts.verbose = true;
                opts.quiet = false;
            }
            "--porcelain" => opts.porcelain = true,
            "--" => {
                opts.args.extend(args.cloned());
                break;
            }
            v if v.starts_with("--force-with-lease=") => opts.leases.push(v[19..].into()),
            v if v.starts_with('-') => {
                for option in v.chars().skip(1) {
                    match option {
                        'q' => opts.quiet = true,
                        'v' => {
                            opts.verbose = true;
                            opts.quiet = false;
                        }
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
    reject: Option<&'static str>,
    forced: bool,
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
    if old.is_zero() && new.is_zero() {
        return Err(Fail::Code(
            1,
            format!("error: unable to delete '{dst}': remote ref does not exist"),
        ));
    }
    let mut reject = None;
    let mut forced = false;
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
                reject = Some("stale info");
            }
            force = true;
        }
        if reject.is_none()
            && !new.is_zero()
            && name.starts_with("refs/heads/")
            && !matches!(repo.objects().read_object(&new)?, Object::Commit(_))
        {
            reject = Some("not a commit");
        }
        if reject.is_none() && !old.is_zero() && !new.is_zero() {
            let reason = if name.starts_with("refs/tags/") {
                Some("already exists")
            } else if !repo.objects().contains(&old) {
                Some("fetch first")
            } else if !matches!(repo.read_object(&old)?, Object::Commit(_))
                || !matches!(repo.read_object(&new)?, Object::Commit(_))
            {
                Some("needs force")
            } else if !puregit::walk::is_ancestor(repo.objects(), &old, &new)? {
                Some("non-fast-forward")
            } else {
                None
            };
            if force {
                forced = reason.is_some();
            } else {
                reject = reason;
            }
        }
    }
    if from_head {
        source = "HEAD".into();
    }
    Ok(Update {
        command: RefUpdateCommand { name, old, new },
        reject,
        forced,
        source,
        tracking,
    })
}

impl Update {
    fn send(&self) -> bool {
        self.reject.is_none() && self.command.new != self.command.old
    }

    fn line(
        &self,
        repo: &Repository,
        abbrev: usize,
        porcelain: bool,
        remote_error: Option<&str>,
    ) -> String {
        let RefUpdateCommand { name, old, new } = &self.command;
        let (flag, summary, reason) = if let Some(reason) = self.reject {
            ('!', "[rejected]".to_owned(), Some(reason))
        } else if let Some(reason) = remote_error {
            ('!', "[remote rejected]".to_owned(), Some(reason))
        } else if old == new {
            ('=', "[up to date]".to_owned(), None)
        } else if new.is_zero() {
            ('-', "[deleted]".to_owned(), None)
        } else if old.is_zero() {
            let kind = if name.starts_with("refs/heads/") {
                "branch"
            } else if name.starts_with("refs/tags/") {
                "tag"
            } else {
                "reference"
            };
            ('*', format!("[new {kind}]"), None)
        } else {
            let a = abbrev_len(repo, old, abbrev);
            let b = abbrev_len(repo, new, abbrev);
            if self.forced {
                ('+', format!("{a}...{b}"), Some("forced update"))
            } else {
                (' ', format!("{a}..{b}"), None)
            }
        };
        let suffix = reason.map_or_else(String::new, |s| format!(" ({s})"));
        if porcelain {
            format!("{flag}\t{}:{name}\t{summary}{suffix}", self.source)
        } else {
            let src = if self.source.is_empty() {
                String::new()
            } else {
                format!("{} -> ", shorten_ref(&self.source))
            };
            let dest = shorten_ref(name);
            let width = 2 * abbrev + 3;
            format!(" {flag} {summary:<width$} {src}{dest}{suffix}")
        }
    }
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let opts = parse(args)?;
    let repo = open_here()?;
    let cfg = repo.effective_config()?;
    let mode = match opts.signing {
        Some(mode) => mode,
        None => signing_mode(cfg.get("push", None, "gpgSign").unwrap_or("false"))?,
    };
    let mut options = Vec::new();
    if let Some(values) = &opts.options {
        options.clone_from(values);
    } else {
        for value in cfg.get_all("push", None, "pushOption") {
            if value.is_empty() {
                options.clear()
            } else {
                options.push(value.to_owned())
            }
        }
    }
    if options.iter().any(|option| option.contains(['\n', '\0'])) {
        return Err("push options must not have new line characters".into());
    }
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
        let shown = network::display_url(&url);
        let failed = format!("error: failed to push some refs to '{shown}'");
        if opts.verbose && !opts.quiet {
            eprintln!("Pushing to {shown}");
        }
        network::connect(&url, repo.algo(), &cfg, &remote, |transport, _| {
            let ad = transport.discover(Service::ReceivePack)?;
            if !options.is_empty() && !ad.capabilities.has("push-options") {
                return Err("the receiving end does not support push options".into());
            }
            let certified = mode != Signing::Off && ad.capabilities.has("push-cert");
            if !certified && mode == Signing::Required {
                return Err("the receiving end does not support --signed push".into());
            }
            let refs = ad.refs.iter().map(|r| (r.name.clone(), r.id)).collect();
            let mut updates = Vec::new();
            for spec in refspecs(&repo, &cfg, &remote, &opts, &refs)? {
                updates.push(
                    plan(&repo, configured.as_ref(), &refs, spec, &opts).map_err(|e| match e {
                        Fail::Code(1, msg) => Fail::Code(1, format!("{msg}\n{failed}")),
                        e => e,
                    })?,
                );
            }
            if opts.atomic
                && let Some(refused) = updates.iter().find(|u| u.reject.is_some())
            {
                let status = match refused.reject {
                    Some("non-fast-forward") => 2,
                    Some("already exists") => 3,
                    Some("fetch first") => 4,
                    Some("needs force") => 5,
                    Some("stale info") => 7,
                    _ => 1,
                };
                eprintln!(
                    "error: atomic push failed for ref {}. status: {status}",
                    refused.command.name
                );
                for update in &mut updates {
                    if update.send() {
                        update.reject = Some("atomic push failed");
                    }
                }
            }
            let commands: Vec<_> = updates
                .iter()
                .filter(|u| u.send())
                .map(|u| u.command.clone())
                .collect();
            if !opts.no_verify {
                lfs::verify::check(&repo, &cfg, &remote, &url, &refs, &commands)?;
                let hooks = hooks::Hooks::new(&repo)?;
                if hooks.installed("pre-push")? {
                    let mut input = Vec::new();
                    for update in &updates {
                        let RefUpdateCommand { name, old, new } = &update.command;
                        if update.send() {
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
                            Fail::Code(..) => Fail::Code(1, failed.clone()),
                            other => other,
                        })?;
                }
            }
            let changed = !commands.is_empty();
            if changed && opts.progress && !opts.quiet && !opts.dry_run {
                eprintln!("Sending {} ref updates to {shown}", commands.len());
            }
            let report = if !changed || opts.dry_run {
                None
            } else {
                let who;
                let key;
                let pusher;
                let sign;
                let signing = if certified {
                    who = ident(&repo, "COMMITTER")?;
                    (key, pusher) = signing::push_identity(&repo, &cfg, &who)?;
                    sign = |payload: &[u8]| {
                        signing::sign(&repo, &cfg, &key, &who, payload).map_err(|_| {
                            puregit::Error::Protocol("failed to sign push certificate".into())
                        })
                    };
                    Some(puregit::protocol::PushSigning {
                        pusher: &pusher,
                        pushee: shown.split(['?', '#']).next().unwrap_or_default(),
                        sign: &sign,
                    })
                } else {
                    None
                };
                Some(puregit::client::push_with_signing(
                    &repo,
                    transport,
                    &ad,
                    commands,
                    opts.atomic,
                    &options,
                    signing.as_ref(),
                )?)
            };
            if let Some(report) = &report
                && let Err(e) = &report.unpack
            {
                return Err(Fail::Code(1, format!("remote unpack failed: {e}")));
            }
            let errors: BTreeMap<_, _> = report
                .iter()
                .flat_map(|r| &r.refs)
                .filter_map(|r| Some((r.name.as_str(), r.result.as_ref().err()?.as_str())))
                .collect();
            let rejected = !errors.is_empty() || updates.iter().any(|u| u.reject.is_some());
            let abbrev = network::abbreviation(&cfg, repo.algo());
            let mut heading = false;
            let print = |msg: &str| {
                if opts.porcelain {
                    println!("{msg}")
                } else {
                    eprintln!("{msg}")
                }
            };
            updates.sort_by_key(|u| {
                if u.reject.is_some() || errors.contains_key(u.command.name.as_str()) {
                    2
                } else if u.command.old != u.command.new {
                    1
                } else {
                    0
                }
            });
            for update in &updates {
                let remote_error = errors.get(update.command.name.as_str()).copied();
                if update.reject.is_none()
                    && remote_error.is_none()
                    && (opts.quiet && !rejected
                        || !update.send() && !opts.porcelain && !opts.verbose)
                {
                    continue;
                }
                if !heading {
                    print(&format!("To {shown}"));
                    heading = true;
                }
                print(&update.line(&repo, abbrev, opts.porcelain, remote_error));
            }
            let mut failure = failed.clone();
            if rejected && advice(&repo, "pushUpdateRejected")? {
                for update in &updates {
                    let current = branch.as_deref() == Some(update.command.name.as_str());
                    let (key, message) = match update.reject {
                        Some("non-fast-forward") if current => (
                            "pushNonFFCurrent",
                            "Updates were rejected because the tip of your current branch is behind
its remote counterpart. If you want to integrate the remote changes,
use 'git pull' before pushing again.",
                        ),
                        Some("non-fast-forward") => (
                            "pushNonFFMatching",
                            "Updates were rejected because a pushed branch tip is behind its remote
counterpart. If you want to integrate the remote changes, use 'git pull'
before pushing again.",
                        ),
                        Some("fetch first") => (
                            "pushFetchFirst",
                            "Updates were rejected because the remote contains work that you do not
have locally. This is usually caused by another repository pushing to
the same ref. If you want to integrate the remote changes, use
'git pull' before pushing again.",
                        ),
                        Some("already exists") => (
                            "pushAlreadyExists",
                            "Updates were rejected because the tag already exists in the remote.",
                        ),
                        _ => continue,
                    };
                    if advice(&repo, key)? {
                        for line in message.lines() {
                            failure.push_str("\nhint: ");
                            failure.push_str(line);
                        }
                        if key != "pushAlreadyExists" {
                            failure.push_str("\nhint: See the 'Note about fast-forwards' in 'git push --help' for details.");
                        }
                        break;
                    }
                }
            }
            for update in updates {
                let RefUpdateCommand { name, new, .. } = update.command;
                if update.reject.is_some() || errors.contains_key(name.as_str()) {
                    continue;
                }
                if !opts.dry_run
                    && let Some((dst, previous)) = update.tracking
                {
                    if opts.verbose && !opts.quiet {
                        eprintln!("updating local tracking ref '{dst}'");
                    }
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
                    if opts.dry_run {
                        if !opts.quiet {
                            println!(
                                "Would set upstream of '{branch}' to '{}' of '{remote}'",
                                shorten_ref(&name)
                            );
                        }
                    } else {
                        remote::set_tracking(&repo, branch, &remote, &name, opts.quiet)?;
                    }
                }
            }
            if opts.porcelain {
                println!("Done");
            }
            if rejected {
                return Err(Fail::Code(1, failure));
            }
            if !opts.porcelain && !opts.quiet && !changed {
                eprintln!("Everything up-to-date");
            }
            Ok(())
        })?;
    }
    Ok(())
}
