//! Read submodules from gitlinks and .gitmodules. Paths and URLs supplied
//! by a project must be checked before they can be used for checkout.
mod parallel;
mod reconnect;
mod update;
use super::*;
use puregit::config::Config;
use puregit::repository::Stage;

const FILE: &[u8] = b".gitmodules";
const SYN: &str = "[--quiet] [status|init|update|sync|add|foreach] [<options>] [--] [<path>...]";

#[derive(Default)]
struct Options {
    quiet: bool,
    jobs: Option<usize>,
    recursive: bool,
    init: bool,
    force: bool,
    cached: bool,
    no_fetch: bool,
    strategy: Option<String>,
    remote: bool,
    branch: Option<String>,
    name: Option<String>,
    command: Vec<String>,
}

struct Module {
    name: String,
    path: String,
    url: String,
    id: ObjectId,
    update: Option<String>,
    branch: Option<String>,
    conflict: bool,
}

fn valid_path(path: &str) -> CmdResult {
    if path.starts_with('-')
        || path.contains(['\\', ':', '\n', '\r'])
        || !is_trackable(path.as_bytes())
    {
        return Err(format!("invalid submodule name or path '{path}'").into());
    }
    Ok(())
}

fn valid_url(url: &str) -> CmdResult {
    let lower = url.to_ascii_lowercase();
    if url.is_empty()
        || url.starts_with('-')
        || url.chars().any(char::is_control)
        || lower.contains("%0a")
        || lower.contains("%0d")
        || lower.contains("%00")
    {
        return Err("invalid submodule URL".into());
    }
    Ok(())
}

fn transport_allowed(url: &str, cfg: &Config) -> CmdResult {
    valid_url(url)?;
    let protocol = if Path::new(url).is_absolute() || url.starts_with("file://") {
        "file"
    } else if let Some((scheme, _)) = url.split_once("://") {
        scheme
    } else if clone::is_scp_like(url) {
        "ssh"
    } else {
        "file"
    };
    if protocol != "file" && (clone::local_clone_source(url).is_some() || Path::new(url).is_file())
    {
        return Err("ambiguous submodule transport".into());
    }
    let allowed = if let Ok(list) = std::env::var("GIT_ALLOW_PROTOCOL") {
        list.split(':').any(|p| p == protocol)
    } else {
        match cfg
            .get("protocol", Some(protocol), "allow")
            .or_else(|| cfg.get("protocol", None, "allow"))
        {
            Some("always") => true,
            None => matches!(protocol, "ssh" | "git" | "http" | "https"),
            _ => false,
        }
    };
    if !allowed {
        return Err(format!("transport '{protocol}' not allowed").into());
    }
    Ok(())
}

pub(super) fn relative(from: &Path, to: &Path) -> Result<String, Fail> {
    let path = |p: &Path| {
        p.to_str()
            .map(|s| s.replace('\\', "/"))
            .ok_or("invalid path")
    };
    let (from, to) = (path(from)?, path(to)?);
    Ok(String::from_utf8(Cwd::relative_to(
        to.trim_start_matches('/').as_bytes(),
        from.as_bytes(),
    ))
    .map_err(|_| "invalid path")?)
}

fn resolve_url(repo: &Repository, cfg: &Config, url: &str) -> Result<String, Fail> {
    valid_url(url)?;
    if !url.starts_with("../") && !url.starts_with("./") {
        return Ok(url.into());
    }
    let remote = network::default_remote(repo, cfg);
    let root = work_tree(repo, "submodule")?;
    let mut base = cfg
        .get("remote", Some(&remote), "url")
        .map(str::to_string)
        .unwrap_or_else(|| root.to_string_lossy().replace('\\', "/"));
    if cfg!(windows) && Path::new(&base).is_absolute() {
        base = base.replace('\\', "/");
    }
    let mut rest = url;
    while rest.starts_with("../") || rest.starts_with("./") {
        if let Some(up) = rest.strip_prefix("../") {
            base.truncate(base.trim_end_matches('/').len());
            let end = base.rfind('/').ok_or("invalid relative submodule URL")?;
            if base[..end].ends_with(":/") || base[..end].ends_with(':') {
                return Err("invalid relative submodule URL".into());
            }
            base.truncate(end);
            rest = up;
        } else {
            rest = &rest[2..];
        }
    }
    let url = format!("{}/{}", base.trim_end_matches('/'), rest);
    valid_url(&url)?;
    Ok(url)
}

fn read_file(wd: &WorkDir) -> Result<String, Fail> {
    match wd.kind(FILE)? {
        None => Ok(String::new()),
        Some(FileType::File) => {
            String::from_utf8(wd.read_file(FILE)?.ok_or("missing .gitmodules")?)
                .map_err(|_| "invalid .gitmodules".into())
        }
        _ => Err("invalid .gitmodules file".into()),
    }
}

fn list(repo: &Repository, wd: &WorkDir, paths: &[String]) -> Result<Vec<Module>, Fail> {
    let index = repo.index()?;
    let config = Config::parse(&read_file(wd)?)?;
    let mut by_path = BTreeMap::new();
    for name in config.subsections("submodule") {
        valid_path(name)?;
        let Some(path) = config.get("submodule", Some(name), "path") else {
            continue;
        };
        valid_path(path)?;
        if by_path.insert(path, name).is_some() {
            return Err("duplicate submodule path".into());
        }
    }
    let mut modules = Vec::new();
    let mut matched = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for entry in index.entries.iter().filter(|e| e.mode == 0o160000) {
        let path = std::str::from_utf8(&entry.path).map_err(|_| "invalid submodule path")?;
        if !seen.insert(path) {
            continue;
        }
        let mut include = paths.is_empty();
        for p in paths {
            if p == "." || under(path.as_bytes(), p.as_bytes()) {
                matched.insert(p);
                include = true;
            }
        }
        if !include {
            continue;
        }
        let name = *by_path.get(path).ok_or_else(|| {
            format!("no submodule mapping found in .gitmodules for path '{path}'")
        })?;
        let update = config
            .get("submodule", Some(name), "update")
            .map(str::to_owned);
        if update
            .as_deref()
            .is_some_and(|s| !matches!(s, "checkout" | "none" | "merge" | "rebase"))
        {
            return Err(format!("invalid value for 'submodule.{name}.update'").into());
        }
        let url = config
            .get("submodule", Some(name), "url")
            .unwrap_or_default();
        modules.push(Module {
            name: name.to_string(),
            path: path.into(),
            url: url.into(),
            id: entry.id,
            update,
            branch: config
                .get("submodule", Some(name), "branch")
                .map(str::to_owned),
            conflict: entry.stage != 0,
        });
    }
    for p in paths {
        if !matched.contains(p) {
            return Err(Fail::Code(
                1,
                format!("error: pathspec '{p}' did not match any file(s) known to git"),
            ));
        }
    }
    Ok(modules)
}

fn open(repo: &Repository, wd: &WorkDir, m: &Module) -> Result<Option<Repository>, Fail> {
    // Compare both sides in the same spelling, including when the parent
    // was opened by its Windows 8.3 name. Keep the module path confined.
    let path = discovery::real_path(work_tree(repo, "submodule")?)?.join(&m.path);
    let dot = format!("{}/.git", m.path);
    match wd.kind(dot.as_bytes())? {
        None => return Ok(None),
        Some(FileType::File | FileType::Directory) => (),
        _ => return Err("invalid submodule .git".into()),
    }
    let location = Location::at(&path)?.ok_or("invalid submodule repository")?;
    check_owner(&location, &path)?;
    let git = discovery::real_path(location.git_dir())?;
    if git != path.join(".git")
        && git
            != discovery::real_path(repo.git_dir())?
                .join("modules")
                .join(&m.name)
    {
        return Err("unexpected submodule git directory".into());
    }
    if location
        .work_tree()
        .map(discovery::real_path)
        .transpose()?
        .as_ref()
        != Some(&path)
    {
        return Err("unexpected submodule worktree".into());
    }
    Ok(Some(Repository::open_at(location)?))
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let mut opts = Options::default();
    let mut args = args.iter().peekable();
    let mut action = "status";
    let mut paths = Vec::new();
    let mut chosen = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-q" | "--quiet" => opts.quiet = true,
            "--recursive" => opts.recursive = true,
            "--cached" => opts.cached = true,
            "--init" => opts.init = true,
            "-f" | "--force" => opts.force = true,
            "--no-fetch" | "-N" => opts.no_fetch = true,
            "--checkout" | "--merge" | "--rebase" if action == "update" => {
                opts.strategy = Some(arg[2..].to_owned())
            }
            "-j" | "--jobs" if action == "update" => {
                opts.jobs = Some(
                    args.next()
                        .ok_or_else(|| usage("submodule", SYN))?
                        .parse()
                        .map_err(|_| usage("submodule", SYN))?,
                );
            }
            s if action == "update" && (s.starts_with("--jobs=") || s.starts_with("-j")) => {
                let n = s.strip_prefix("--jobs=").unwrap_or(&s[2..]);
                opts.jobs = Some(n.parse().map_err(|_| usage("submodule", SYN))?);
            }
            "--remote" if action == "update" => opts.remote = true,
            "--no-remote" if action == "update" => opts.remote = false,
            "--name" if action == "add" => {
                opts.name = Some(args.next().ok_or_else(|| usage("submodule", SYN))?.clone())
            }
            "-b" | "--branch" if action == "add" => {
                opts.branch = Some(args.next().ok_or_else(|| usage("submodule", SYN))?.clone())
            }
            "init" | "sync" | "update" | "status" | "foreach" | "add" if !chosen => {
                action = arg;
                chosen = true;
            }
            "--" => {
                paths.extend(args.cloned());
                break;
            }
            _ if arg.starts_with('-') => return Err(unknown_option("submodule", arg, SYN)),
            _ if chosen => {
                paths.push(arg.clone());
                paths.extend(args.cloned());
                break;
            }
            _ => return Err(usage("submodule", SYN)),
        }
    }
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    if action == "add" {
        return add(&repo, &cwd, &paths, &opts);
    }
    if action == "foreach" {
        if paths.is_empty() {
            return Err(usage("submodule", SYN));
        }
        opts.command = std::mem::take(&mut paths);
    }
    for p in &mut paths {
        *p = String::from_utf8(
            cwd.locate(p.as_bytes())
                .ok_or_else(|| cwd.outside(p.as_bytes()))?,
        )
        .map_err(|_| "invalid path")?;
    }
    visit(&repo, action, &paths, &opts, "", 0)
}

pub(super) fn recurse_clone(
    repo: &Repository,
    paths: &[String],
    quiet: bool,
    jobs: Option<usize>,
    remote: bool,
) -> CmdResult {
    let opts = Options {
        quiet,
        jobs,
        remote,
        init: true,
        recursive: true,
        ..Default::default()
    };
    let before = repo.config()?;
    let mut after = before.clone();
    if paths.is_empty() {
        after.add("submodule", None, "active", ".");
    } else {
        for path in paths {
            after.add("submodule", None, "active", path);
        }
    }
    config::save(repo, &before, &after)?;
    visit(repo, "update", paths, &opts, "", 0)
}

fn visit(
    repo: &Repository,
    action: &str,
    paths: &[String],
    opts: &Options,
    prefix: &str,
    depth: usize,
) -> CmdResult {
    if depth >= 64 {
        return Err("too many nested submodules".into());
    }
    let root = work_tree(repo, "submodule")?;
    let wd = WorkDir::open(&root)?;
    let modules = list(repo, &wd, paths)?;
    let mut cfg = repo.effective_config()?;
    if action == "init" || action == "sync" || action == "update" && opts.init {
        let before = repo.config()?;
        let mut after = before.clone();
        for m in &modules {
            let sub = Some(m.name.as_str());
            let current = cfg.get("submodule", sub, "url");
            let sync = action == "sync";
            if sync && current.is_none() {
                continue;
            }
            if !sync {
                after.set("submodule", sub, "active", "true");
                if let Some(update) = &m.update
                    && cfg.get("submodule", sub, "update").is_none()
                {
                    after.set("submodule", sub, "update", update);
                }
                if current.is_some() {
                    continue;
                }
            }
            let url = resolve_url(repo, &cfg, &m.url)?;
            after.set("submodule", sub, "url", &url);
            if !opts.quiet && !sync {
                eprintln!(
                    "Submodule '{}' ({url}) registered for path '{prefix}{}'",
                    m.name, m.path
                );
            }
        }
        config::save(repo, &before, &after)?;
        cfg = repo.effective_config()?;
    }
    if action == "init" {
        return Ok(());
    }
    let cloned = if action == "update" {
        parallel::prepare(repo, &wd, &modules, &cfg, opts)?
    } else {
        BTreeSet::new()
    };
    for m in &modules {
        let display = format!("{prefix}{}", m.path);
        let section = Some(m.name.as_str());
        let url = cfg.get("submodule", section, "url");
        let mut sub = open(repo, &wd, m)?;
        match action {
            "status" => {
                if !opts.quiet {
                    let head = sub.as_ref().and_then(|r| r.head_id().ok());
                    let sign = if m.conflict {
                        'U'
                    } else if head.is_none() {
                        '-'
                    } else if head != Some(m.id) {
                        '+'
                    } else {
                        ' '
                    };
                    let id = if m.conflict {
                        ObjectId::zero(repo.algo())
                    } else if opts.cached {
                        m.id
                    } else {
                        head.unwrap_or(m.id)
                    };
                    let description = if sign == '-' || sign == 'U' {
                        None
                    } else {
                        sub.as_ref().and_then(|r| names::module_description(r, id))
                    };
                    let suffix = description.map(|s| format!(" ({s})")).unwrap_or_default();
                    println!("{sign}{id} {display}{suffix}");
                }
            }
            "sync" => {
                let Some(url) = url else { continue };
                if !opts.quiet {
                    println!("Synchronizing submodule url for '{display}'");
                }
                if let Some(child) = &sub {
                    let before = child.config()?;
                    let remote = network::default_remote(child, &before);
                    let mut after = before.clone();
                    after.set("remote", Some(&remote), "url", url);
                    config::save(child, &before, &after)?;
                }
            }
            "foreach" => {
                if let Some(child) = &sub {
                    foreach(child, m, opts, &display, &root)?;
                }
            }
            "update" => {
                if m.conflict {
                    eprintln!("Skipping unmerged submodule {}", m.path);
                    continue;
                }
                let Some(url) = url else {
                    if !paths.is_empty() {
                        eprintln!(
                            "Submodule path '{display}' not initialized\nMaybe you want to use 'update --init'?"
                        );
                    }
                    continue;
                };
                if cfg.get_bool("submodule", section, "active") == Some(false) {
                    continue;
                }
                if update::strategy(&cfg, m, opts)? == "none" {
                    if !opts.quiet {
                        eprintln!("Skipping submodule '{display}'");
                    }
                    continue;
                }
                let state = if cloned.contains(&m.name) {
                    if sub.is_none() {
                        return Err("submodule removed during clone".into());
                    }
                    update::State::Cloned
                } else if sub.is_some() {
                    update::State::Existing
                } else if let Some(stored) = reconnect::existing(repo, &wd, m)? {
                    sub = Some(stored);
                    update::State::Reused
                } else {
                    sub = Some(clone_module(repo, m, url, &wd, opts)?);
                    update::State::Cloned
                };
                update::apply(repo, sub.as_mut().unwrap(), m, &cfg, opts, &display, state)?;
            }
            _ => unreachable!(),
        }
        if opts.recursive
            && let Some(child) = &sub
        {
            visit(child, action, &[], opts, &format!("{display}/"), depth + 1)?;
        }
    }
    Ok(())
}

fn clone_module(
    repo: &Repository,
    m: &Module,
    url: &str,
    wd: &WorkDir,
    opts: &Options,
) -> Result<Repository, Fail> {
    clone_into(
        repo.git_dir(),
        &work_tree(repo, "submodule")?,
        m,
        url,
        wd,
        opts,
    )?;
    open(repo, wd, m)?.ok_or_else(|| "cannot open cloned submodule".into())
}

fn clone_into(
    git_dir: &Path,
    root: &Path,
    m: &Module,
    url: &str,
    wd: &WorkDir,
    opts: &Options,
) -> CmdResult {
    valid_path(&m.path)?;
    valid_path(&m.name)?;
    let cfg = Config::of_user()?;
    transport_allowed(&puregit::remote::rewrite_url(&cfg, url, false), &cfg)?;
    let admin = WorkDir::open(git_dir)?;
    let rel = format!("modules/{}", m.name);
    for parent in parents(rel.as_bytes()) {
        if admin.kind(&[parent, b"/HEAD"].concat())?.is_some() {
            return Err("submodule git directory overlaps another repository".into());
        }
    }
    if admin.kind(rel.as_bytes())?.is_some() {
        return Err(format!("a git directory for '{}' already exists", m.name).into());
    }
    let path = m.path.as_bytes();
    wd.create_dir_all(path)?;
    let work = wd.subdir(path)?;
    if !work.list_root()?.is_empty() {
        return Err(format!(
            "destination path '{}' already exists and is not an empty directory.",
            m.path
        )
        .into());
    }
    let parent = rel.rsplit_once('/').unwrap().0;
    admin.create_dir_all(parent.as_bytes())?;
    admin.create_dir(rel.as_bytes())?;
    let git = discovery::real_path(git_dir)?.join(&rel);
    let dest = discovery::real_path(root)?.join(&m.path);
    clone::module(url, &dest, &git, opts.branch.clone(), opts.quiet)?;
    if !work.list_root()?.is_empty() {
        return Err("submodule directory changed during clone".into());
    }
    let link = format!("gitdir: {}\n", relative(&dest, &git)?);
    work.create_new(b".git", link.as_bytes(), false)?;
    Ok(())
}

fn add(repo: &Repository, cwd: &Cwd, args: &[String], opts: &Options) -> CmdResult {
    if args.is_empty() || args.len() > 2 {
        return Err(usage("submodule", SYN));
    }
    let url = &args[0];
    valid_url(url)?;
    let input = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| clone::dir_from_url(url));
    let path = cwd
        .locate(input.as_bytes())
        .ok_or_else(|| cwd.outside(input.as_bytes()))?;
    let path = String::from_utf8(path)
        .map_err(|_| "invalid path")?
        .trim_end_matches('/')
        .to_owned();
    let name = opts.name.as_ref().unwrap_or(&path).clone();
    valid_path(&name)?;
    valid_path(&path)?;
    let wd = WorkDir::open(&cwd.root)?;
    let mut lock = repo.lock_index()?;
    let mut index = repo.index()?;
    if index
        .entries
        .iter()
        .any(|e| under(&e.path, path.as_bytes()) || under(path.as_bytes(), &e.path))
    {
        return Err(format!("'{path}' already exists in the index").into());
    }
    if !opts.force && repo.ignore()?.is_path_ignored(path.as_bytes(), true) {
        return Err(format!(
            "The following paths are ignored by one of your .gitignore files:\n{path}"
        )
        .into());
    }
    let existed = wd.kind(FILE)?.is_some();
    let original = read_file(&wd)?;
    let modules = Config::parse(&original)?;
    if modules.subsections("submodule").contains(&name.as_str())
        || modules
            .iter()
            .any(|(s, _, k, v)| s == "submodule" && k == "path" && v == path)
    {
        return Err("submodule name or path is already registered".into());
    }
    if wd.kind(FILE)?.is_some() || index.get(FILE).is_some() {
        let mut check = index.clone();
        repo.stage_paths(&mut check, &[(FILE.to_vec(), Stage::File)].into())?;
        if index.get(FILE).is_none()
            || check.get(FILE).map(|e| e.id) != index.get(FILE).map(|e| e.id)
        {
            return Err("Please stage your changes to .gitmodules or stash them to proceed".into());
        }
    }
    let cfg = repo.effective_config()?;
    let resolved = resolve_url(repo, &cfg, url)?;
    let m = Module {
        name,
        path,
        url: url.clone(),
        id: ObjectId::zero(repo.algo()),
        update: None,
        branch: opts.branch.clone(),
        conflict: false,
    };
    let sub = match open(repo, &wd, &m)? {
        Some(child) => child,
        None => {
            let child = clone_module(repo, &m, &resolved, &wd, opts)?;
            let id = child.head_id()?;
            let lock = child.lock_index()?;
            lock.apply_switch(child.plan_switch(None, &id, CheckoutMode::Safe)?)?;
            child
        }
    };
    let id = sub.head_id()?;
    let mut section = Config::new();
    let name = Some(m.name.as_str());
    section.set("submodule", name, "path", &m.path);
    section.set("submodule", name, "url", url);
    if let Some(branch) = &opts.branch {
        section.set("submodule", name, "branch", branch);
    }
    if read_file(&wd)? != original {
        return Err(".gitmodules changed during add".into());
    }
    let mut data = original.clone();
    if !data.is_empty() && !data.ends_with('\n') {
        data.push('\n');
    }
    data.push_str(&section.serialize());
    let before = repo.config()?;
    wd.write_atomic(FILE, data.as_bytes(), 0o666)?;
    let mut after = before.clone();
    after.set("submodule", name, "url", &resolved);
    after.set("submodule", name, "active", "true");
    let result = (|| {
        repo.stage_paths(
            &mut index,
            &[
                (FILE.to_vec(), Stage::File),
                (m.path.into_bytes(), Stage::Gitlink(id)),
            ]
            .into(),
        )?;
        lock.prepare(&index)?;
        config::save(repo, &before, &after)?;
        if let Err(e) = lock.publish() {
            config::save(repo, &after, &before)?;
            return Err(e.into());
        }
        Ok(())
    })();
    if result.is_err() && read_file(&wd)? == data {
        if !existed {
            wd.remove_file(FILE)?;
        } else {
            wd.write_atomic(FILE, original.as_bytes(), 0o666)?;
        }
    }
    result
}

fn foreach(
    child: &Repository,
    m: &Module,
    opts: &Options,
    display: &str,
    root: &Path,
) -> CmdResult {
    use oscall::process::{Command, find_program_vec};
    use std::ffi::OsString;
    let dir = work_tree(child, "submodule")?;
    let search = std::env::var_os("PATH").unwrap_or_default();
    let program = find_program_vec("sh", search.as_os_str()).map_err(|_| "cannot run sh")?;
    let shell = discovery::real_path(os_path(&program))?;
    if shell.starts_with(root) {
        return Err("refusing to run a shell from the worktree".into());
    }
    let mut env: Vec<OsString> = std::env::vars_os()
        .filter_map(|(mut k, v)| {
            if matches!(
                k.to_str(),
                Some(
                    "GIT_DIR"
                        | "GIT_WORK_TREE"
                        | "GIT_COMMON_DIR"
                        | "GIT_INDEX_FILE"
                        | "GIT_OBJECT_DIRECTORY"
                        | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                        | "GIT_PREFIX"
                        | "name"
                        | "sm_path"
                        | "path"
                        | "sha1"
                        | "toplevel"
                        | "displaypath"
                )
            ) {
                return None;
            }
            k.push("=");
            k.push(v);
            Some(k)
        })
        .collect();
    for (k, v) in [
        ("name", m.name.as_str()),
        ("sm_path", &m.path),
        ("path", &m.path),
        ("displaypath", display),
        ("sha1", &m.id.to_hex()),
        ("toplevel", &root.to_string_lossy()),
    ] {
        env.push(format!("{k}={v}").into());
    }
    let mut args = vec!["-c".to_owned()];
    if opts.command.len() == 1 {
        args.push(opts.command[0].clone());
    } else {
        args.extend(["exec \"$@\"".to_owned(), "sh".to_owned()]);
        args.extend(opts.command.iter().cloned());
    }
    if !opts.quiet {
        println!("Entering '{display}'");
        std::io::stdout().flush()?;
    }
    let mut process = Command::new(shell.as_path())
        .args(&args)
        .env(&env)
        .current_dir(dir.as_path())
        .spawn()
        .map_err(|e| e.to_string())?;
    if !process.wait().map_err(|e| e.to_string())?.success() {
        return Err(format!("run_command returned non-zero status for {display}").into());
    }
    Ok(())
}
