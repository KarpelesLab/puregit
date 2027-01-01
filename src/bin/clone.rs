use super::*;
pub(super) mod seed;
use puregit::config::Config;
use puregit::transport::Service;
use puregit::vfs::{StdFs, Vfs};

#[derive(Default)]
struct Options {
    quiet: bool,
    bare: bool,
    mirror: bool,
    no_checkout: bool,
    recurse: bool,
    jobs: Option<usize>,
    remote_submodules: bool,
    paths: Vec<String>,
    single: Option<bool>,
    tags: Option<bool>,
    shared: bool,
    references: Vec<String>,
    depth: Option<u32>,
    filter: Option<String>,
    bundle: Option<String>,
    reftable: Option<bool>,
    branch: Option<String>,
    origin: String,
    no_local: bool,
    positional: Vec<String>,
}

fn parse(args: &[String]) -> Result<Options, Fail> {
    const SYN: &str = "[<options>] [--] <repo> [<dir>]";
    let mut opts = Options {
        origin: "origin".into(),
        ..Options::default()
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (key, attached) = arg.split_once('=').unwrap_or((arg, ""));
        let mut value = || {
            if !attached.is_empty() {
                Ok(attached.to_string())
            } else {
                args.next().cloned().ok_or_else(|| usage("clone", SYN))
            }
        };
        match key {
            "-q" | "--quiet" => opts.quiet = true,
            "--bare" => opts.bare = true,
            "--mirror" => {
                opts.mirror = true;
                opts.bare = true;
            }
            "-n" | "--no-checkout" => opts.no_checkout = true,
            "--recurse-submodules" | "--recursive" => {
                opts.recurse = true;
                if !attached.is_empty() {
                    opts.paths.push(attached.to_owned());
                }
            }
            "--no-recurse-submodules" => opts.recurse = false,
            "--remote-submodules" => opts.remote_submodules = true,
            "--no-remote-submodules" => opts.remote_submodules = false,
            "--jobs" | "-j" => opts.jobs = Some(value()?.parse().map_err(|_| usage("clone", SYN))?),
            key if key.starts_with("-j") => {
                opts.jobs = Some(key[2..].parse().map_err(|_| usage("clone", SYN))?)
            }
            "-s" | "--shared" => opts.shared = true,
            "--reference" => opts.references.push(value()?),
            "--no-local" => opts.no_local = true,
            "--single-branch" => opts.single = Some(true),
            "--no-single-branch" => opts.single = Some(false),
            "--no-tags" => opts.tags = Some(false),
            "--tags" => opts.tags = Some(true),
            "--depth" => {
                opts.depth = Some(
                    value()?
                        .parse()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or("depth must be a positive number")?,
                )
            }
            "--ref-format" => {
                opts.reftable = Some(match value()?.as_str() {
                    "reftable" => true,
                    "files" => false,
                    other => return Err(format!("unknown ref storage format '{other}'").into()),
                })
            }
            "--bundle-uri" => opts.bundle = Some(value()?),
            "--filter" => {
                let filter = value()?;
                if !puregit::object_filter::ObjectFilter::parse(&filter).is_active() {
                    return Err(format!("invalid filter-spec '{filter}'").into());
                }
                opts.filter = Some(filter);
            }
            "-b" | "--branch" => opts.branch = Some(value()?),
            "-o" | "--origin" => opts.origin = value()?,
            "--" => {
                opts.positional.extend(args.cloned());
                break;
            }
            _ if arg.starts_with('-') => return Err(unknown_option("clone", arg, SYN)),
            _ => opts.positional.push(arg.clone()),
        }
    }
    if opts.positional.len() > 2 {
        return Err(usage("clone", SYN));
    }
    if opts.positional.is_empty() {
        return Err(Fail::Usage(format!(
            "fatal: You must specify a repository to clone.\n\nusage: git clone {SYN}"
        )));
    }
    if opts.bundle.is_some() && opts.depth.is_some() {
        return Err("options '--bundle-uri' and '--depth/--shallow-since/--shallow-exclude' cannot be used together".into());
    }
    if opts.mirror && opts.single == Some(true) {
        return Err("--mirror cannot be used with --single-branch".into());
    }
    if !puregit::refs::is_valid_ref_name(&format!("refs/remotes/{}/HEAD", opts.origin))
        || opts.origin.starts_with('-')
    {
        return Err("invalid origin name".into());
    }
    Ok(opts)
}

fn alternate(path: &Path, algo: HashAlgo) -> Result<String, Fail> {
    let location = Location::at(path)?.ok_or_else(|| {
        format!(
            "reference repository '{}' is not a local repository.",
            path.display()
        )
    })?;
    check_owner(&location, location.git_dir())?;
    let repo = Repository::open_at(location)?;
    if repo.algo() != algo {
        return Err("reference repository uses a different object format".into());
    }
    if !repo.shallow()?.is_empty() {
        return Err("reference repository is shallow".into());
    }
    let objects = repo.git_path("objects").canonicalize()?;
    let path = objects
        .to_str()
        .filter(|p| !p.contains(['\n', '\r']))
        .ok_or("invalid alternate object path")?;
    Ok(path.to_owned())
}

pub(super) fn cmd_clone(args: &[String]) -> CmdResult {
    run(parse(args)?, None)
}

pub(super) fn module(
    url: &str,
    dest: &Path,
    admin: &Path,
    branch: Option<String>,
    quiet: bool,
) -> CmdResult {
    let opts = Options {
        positional: vec![
            url.into(),
            dest.to_str().ok_or("invalid submodule path")?.into(),
        ],
        quiet,
        branch,
        no_checkout: true,
        origin: "origin".into(),
        ..Options::default()
    };
    run(opts, Some(admin))
}

fn run(opts: Options, admin: Option<&Path>) -> CmdResult {
    let original = &opts.positional[0];
    let config = Config::of_user()?;
    let url = puregit::remote::rewrite_url(&config, original, false);
    let dir = opts.positional.get(1).cloned().unwrap_or_else(|| {
        let name = dir_from_url(original);
        if opts.bare {
            format!("{name}.git")
        } else {
            name
        }
    });
    if dir.is_empty() {
        return Err("no directory name could be guessed".into());
    }
    let dest = std::env::current_dir()?.join(&dir);
    if dest.try_exists()?
        && !WorkDir::open(&dest)
            .and_then(|d| d.list_root())
            .is_ok_and(|list| list.is_empty())
    {
        return Err(format!(
            "destination path '{dir}' already exists and is not an empty directory."
        )
        .into());
    }
    let origin = &opts.origin;
    let plain = !url.starts_with("file://") && !opts.no_local;
    let single = opts.single.unwrap_or(opts.depth.is_some());
    let algo = HashAlgo::Sha1;
    network::connect(&url, algo, &config, origin, |transport, local| {
        let mut ad = transport.discover(Service::UploadPack)?;
        let algo = ad.object_format;
        let mut remote_head = ad
            .capabilities
            .get("symref")
            .and_then(|s| s.strip_prefix("HEAD:"))
            .map(str::to_owned);
        if remote_head.is_none()
            && let Some(source) = local
            && let Ok(Reference::Symbolic(name)) = source.head()
        {
            remote_head = Some(name);
        }
        let advertised: BTreeMap<_, _> = ad
            .refs
            .iter()
            .filter(|r| !r.id.is_zero())
            .map(|r| (r.name.clone(), r.id))
            .collect();
        let head_id = advertised.get("HEAD").copied();
        if remote_head.is_none()
            && let Some(id) = head_id
        {
            remote_head = advertised
                .iter()
                .find(|(name, tip)| name.starts_with("refs/heads/") && **tip == id)
                .map(|(name, _)| name.clone());
        }
        let chosen = if let Some(name) = &opts.branch {
            let branch = format!("refs/heads/{name}");
            let tag = format!("refs/tags/{name}");
            if advertised.contains_key(&branch) {
                Some(branch)
            } else if advertised.contains_key(&tag) {
                Some(tag)
            } else {
                return Err(format!("Remote branch {name} not found in upstream {origin}").into());
            }
        } else {
            remote_head.clone()
        };
        for name in [&chosen, &remote_head].into_iter().flatten() {
            if !puregit::refs::is_valid_ref_name(name)
                || !(name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
            {
                return Err("invalid advertised HEAD".into());
            }
        }
        let chosen_id = chosen
            .as_ref()
            .and_then(|name| advertised.get(name))
            .copied()
            .or(head_id);
        let branch = chosen
            .as_deref()
            .and_then(|s| s.strip_prefix("refs/heads/"));
        let mut alternates = opts
            .references
            .iter()
            .map(|r| alternate(Path::new(r), algo))
            .collect::<Result<Vec<_>, Fail>>()?;
        if opts.shared {
            let src = local.ok_or("--shared requires a local source")?;
            alternates.push(alternate(src.git_dir(), algo)?);
        }
        let quick = plain && local.is_some() && opts.bundle.is_none();
        let depth = if quick { None } else { opts.depth };
        let filter = opts
            .filter
            .clone()
            .filter(|_| !quick && ad.capabilities.has("filter"));
        let tags = opts.tags.unwrap_or(!opts.mirror);
        let mut tag_targets = BTreeMap::new();
        let mut follow = network::TagCandidates::new();
        ad.refs.retain(|r| {
            if r.id.is_zero() {
                return false;
            }
            if r.name == "HEAD" {
                return chosen.is_none();
            }
            if opts.mirror {
                return r.name.starts_with("refs/");
            }
            if r.name.starts_with("refs/heads/") {
                return !single || Some(&r.name) == chosen.as_ref();
            }
            if !r.name.starts_with("refs/tags/") {
                return false;
            }
            if Some(&r.name) == chosen.as_ref() {
                return true;
            }
            if !tags {
                return false;
            }
            if !single && depth.is_none() {
                return true;
            }
            if local.is_none() {
                let target = ad.peeled.get(&r.name).copied().unwrap_or(r.id);
                follow.insert(r.name.clone(), (r.id, target));
                return false;
            }
            let peeled = local
                .and_then(|src| peel_tags(src, r.id).ok())
                .unwrap_or(r.id);
            tag_targets.insert(r.name.clone(), peeled);
            false
        });
        if !tag_targets.is_empty() {
            let mut tips: BTreeSet<_> = ad.refs.iter().map(|r| r.id).collect();
            if let Some(src) = local {
                // Follow tags into exactly the history being cloned, including
                // the last commit admitted by a shallow boundary.
                let mut frontier = tips.iter().copied().collect::<Vec<_>>();
                let mut left = depth.unwrap_or(u32::MAX);
                while left > 1 && !frontier.is_empty() {
                    let mut next = Vec::new();
                    for id in frontier {
                        if let Ok(commit) = read_commit(src, &id) {
                            for p in commit.parents {
                                if tips.insert(p) {
                                    next.push(p);
                                }
                            }
                        }
                    }
                    frontier = next;
                    left -= 1;
                }
            }
            for (name, target) in &tag_targets {
                if tips.contains(target) {
                    ad.refs.push(puregit::protocol::AdvertisedRef {
                        name: name.clone(),
                        id: advertised[name],
                    });
                }
            }
        }
        if ad
            .refs
            .iter()
            .any(|r| r.name != "HEAD" && !puregit::refs::is_valid_ref_name(&r.name))
        {
            return Err("invalid advertised ref".into());
        }
        if !opts.quiet {
            eprintln!(
                "Cloning into {}'{dir}'...",
                if opts.bare { "bare repository " } else { "" }
            );
        }
        let tables = opts.reftable.unwrap_or_else(|| {
            std::env::var("GIT_DEFAULT_REF_FORMAT").as_deref() == Ok("reftable")
        });
        let mut repo = if let Some(admin) = admin {
            Repository::init_with_refs(admin, Some(dest.clone()), algo, tables)?
        } else if opts.bare {
            Repository::init_with_refs(&dest, None, algo, tables)?
        } else {
            Repository::init_with_refs(dest.join(".git"), Some(dest.clone()), algo, tables)?
        };
        print_notices(&mut repo, true);
        if !alternates.is_empty() {
            let data = format!("{}\n", alternates.join("\n"));
            StdFs::new(repo.git_path("objects")).write("info/alternates", data.as_bytes())?;
            repo.reload_odb()?;
        }
        let stored_url = if (local.is_some() || Path::new(&url).is_file())
            && plain
            && original == &url
            && !Path::new(original).is_absolute()
        {
            // Git prefixes relative paths with its slash-separated cwd,
            // preserving the spelling of the supplied path on Windows.
            let cwd = path_bytes(&std::env::current_dir()?);
            format!("{}/{original}", lossy(&cwd).trim_end_matches('/'))
        } else {
            original.clone()
        };
        let mut cfg = repo.config()?;
        if let Some(admin) = admin {
            cfg.set(
                "core",
                None,
                "worktree",
                &submodule::relative(admin, &dest)?,
            );
        }
        cfg.set("remote", Some(origin), "url", &stored_url);
        if !tags {
            cfg.set("remote", Some(origin), "tagopt", "--no-tags");
        }
        if opts.mirror {
            cfg.set("remote", Some(origin), "fetch", "+refs/*:refs/*");
            cfg.set("remote", Some(origin), "mirror", "true");
        } else if !opts.bare {
            let rule = if single {
                if let Some(b) = branch {
                    format!("+refs/heads/{b}:refs/remotes/{origin}/{b}")
                } else if let Some(name) = &chosen {
                    format!("+{name}:{name}")
                } else {
                    String::new()
                }
            } else {
                puregit::remote::Remote::default_fetch(origin).to_string_form()
            };
            if !rule.is_empty() {
                cfg.set("remote", Some(origin), "fetch", &rule);
            }
            if let Some(b) = branch {
                cfg.set("branch", Some(b), "remote", origin);
                cfg.set("branch", Some(b), "merge", &format!("refs/heads/{b}"));
            }
        }
        if let Some(filter) = &filter {
            cfg.set("core", None, "repositoryformatversion", "1");
            cfg.set("extensions", None, "partialclone", origin);
            cfg.set("remote", Some(origin), "promisor", "true");
            cfg.set("remote", Some(origin), "partialclonefilter", filter);
        }
        repo.write_config(&cfg)?;
        if let Some(uri) = &opts.bundle {
            if seed::load(&repo, &config, uri, filter.as_deref(), None).is_err() {
                eprintln!(
                    "warning: failed to fetch objects from bundle URI '{}'",
                    network::display_url(uri)
                );
            }
        } else if depth.is_none() && config.get_bool("transfer", None, "bundleuri") == Some(true) {
            // Discovery and seeding are optional. A missing or unusable
            // advertisement must not prevent fetching from the origin.
            if let Ok(Some(list)) = transport.bundle_uris() {
                let _ = seed::load(&repo, &config, &url, filter.as_deref(), Some(&list));
            }
        }
        let mut refs = if opts.shared {
            ad.refs
        } else if let Some(source) = local
            && quick
            && !source.git_path("objects/info/alternates").exists()
            && alternates.is_empty()
        {
            let objects = source.git_path("objects").canonicalize()?;
            if repo.git_dir().canonicalize()?.starts_with(&objects) {
                return Err("cannot clone inside the source object database".into());
            }
            copy_tree(&objects, &repo.git_path("objects"))?;
            repo.reload_odb()?;
            repo.write_shallow(&source.shallow()?)?;
            ad.refs
        } else {
            puregit::client::fetch_advertised_with_tags(
                &mut repo,
                transport,
                ad,
                depth,
                filter.clone(),
                !follow.is_empty(),
            )?
            .refs
        };
        refs.extend(network::follow_tags(
            &mut repo, &url, follow, &config, origin,
        )?);
        let mut table_edits = Vec::new();
        for r in refs {
            if r.name == "HEAD" {
                continue;
            }
            let target = if !opts.bare
                && let Some(b) = r.name.strip_prefix("refs/heads/")
            {
                format!("refs/remotes/{origin}/{b}")
            } else {
                r.name
            };
            if tables {
                table_edits.push(puregit::refs::RefEdit {
                    name: target,
                    expected: puregit::refs::Expected::Missing,
                    change: puregit::refs::RefChange::Set(Reference::Direct(r.id)),
                });
            } else {
                repo.refs().update(&target, &Reference::Direct(r.id))?;
            }
        }
        if !table_edits.is_empty() {
            repo.refs().prepare(&table_edits)?.commit()?;
        }
        if !opts.bare
            && let Some(default) = remote_head
                .as_deref()
                .and_then(|s| s.strip_prefix("refs/heads/"))
        {
            let target = format!("refs/remotes/{origin}/{default}");
            if repo.refs().resolve(&target).is_ok() {
                repo.refs().update(
                    &format!("refs/remotes/{origin}/HEAD"),
                    &Reference::Symbolic(target),
                )?;
            }
        }
        let tip = chosen_id
            .map(|id| {
                peel_tags(&repo, id).map_err(|_| Fail::Fatal("cannot peel selected tip".into()))
            })
            .transpose()?;
        if let Some(b) = branch {
            let name = format!("refs/heads/{b}");
            repo.refs()
                .update("HEAD", &Reference::Symbolic(name.clone()))?;
            if let Some(id) = tip
                && !opts.bare
            {
                repo.refs().update(&name, &Reference::Direct(id))?;
            }
        } else if let Some(id) = tip {
            repo.refs().update("HEAD", &Reference::Direct(id))?;
        }
        if !opts.bare
            && !opts.no_checkout
            && let Some(id) = tip
        {
            let tree = read_commit(&repo, &id)?.tree;
            if filter.is_some() {
                puregit::client::backfill_tree(&mut repo, transport, &tree)?;
            }
            check_owner(
                repo.location(),
                repo.work_tree().ok_or("missing clone worktree")?,
            )?;
            filters::enable(&mut repo);
            puregit::worktree::checkout_and_index(&repo, &tree)?;
            if admin.is_none() {
                hooks::checkout(&repo, None, true)?;
            }
            if opts.recurse {
                submodule::recurse_clone(
                    &repo,
                    &opts.paths,
                    opts.quiet,
                    opts.jobs,
                    opts.remote_submodules,
                )?;
            }
            #[cfg(feature = "http")]
            if (url.starts_with("http://") || url.starts_with("https://"))
                && let Err(Fail::Fatal(e) | Fail::Usage(e) | Fail::Code(_, e)) =
                    lfs::cmd_lfs_pull(&repo)
                && !opts.quiet
            {
                eprintln!("warning: lfs pull skipped: {e}");
            }
        }
        Ok(())
    })
}

/// The local repository path a clone URL names (`file://` or a plain path to
/// an existing repository), if any.
pub(super) fn local_clone_source(url: &str) -> Option<PathBuf> {
    let path = file_path(url);
    matches!(Location::at(&path), Ok(Some(_))).then_some(path)
}

fn file_path(url: &str) -> PathBuf {
    match url.strip_prefix("file://") {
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
    }
}

/// A local object copy still needs confinement on both sides. Stream each
/// regular file between directory handles and never traverse symbolic links.
fn copy_tree(src: &Path, dst: &Path) -> CmdResult {
    let source = WorkDir::open(src)?;
    let dest = WorkDir::open(dst)?;
    let mut pending = vec![Vec::new()];
    while let Some(parent) = pending.pop() {
        let entries = if parent.is_empty() {
            source.list_root()?
        } else {
            source.list_dir(&parent)?
        };
        for (name, kind) in entries {
            let mut path = parent.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(&name);
            match kind {
                FileType::Directory => {
                    dest.create_dir_all(&path)?;
                    pending.push(path);
                }
                FileType::File if path != b"info/alternates" => {
                    source.copy_new(&path, &dest)?;
                }
                _ => {
                    return Err(format!(
                        "refusing to copy unexpected object store entry '{}'",
                        lossy(&path)
                    )
                    .into());
                }
            }
        }
    }
    Ok(())
}

/// Whether `url` looks like an scp-style SSH target (`user@host:path`) rather
/// than a local path — i.e. it has a `:` before any `/`.
pub(super) fn is_scp_like(url: &str) -> bool {
    if cfg!(windows) && Path::new(url).has_root() {
        return false;
    }
    match (url.find(':'), url.find('/')) {
        (Some(colon), Some(slash)) => colon < slash,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Derives a directory name from a clone URL (last path segment, sans `.git`).
pub(super) fn dir_from_url(url: &str) -> String {
    let trimmed = url.trim_end_matches(['/', '\\']);
    let trimmed = trimmed.strip_suffix("/.git").unwrap_or(trimmed);
    let last = trimmed.rsplit(['/', '\\']).next().unwrap_or("repo");
    last.strip_suffix(".git").unwrap_or(last).to_string()
}
