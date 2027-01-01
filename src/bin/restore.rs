//! The path forms of checkout and reset share restore's pathspec handling.
use super::*;
use puregit::checkout::{RestoreOptions, RestoreSource};

pub(super) fn restore(args: &[Vec<u8>]) -> CmdResult {
    run("restore", args)
}
pub(super) fn checkout(args: &[Vec<u8>]) -> CmdResult {
    run("checkout", args)
}
pub(super) fn reset(args: &[Vec<u8>]) -> CmdResult {
    run("reset", args)
}
pub(super) fn checkout_index(args: &[Vec<u8>]) -> CmdResult {
    run("checkout-index", args)
}

fn run(command: &str, args: &[Vec<u8>]) -> CmdResult {
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let checkout = command == "checkout";
    let reset = command == "reset";
    let index_only = command == "checkout-index";
    let mut options = RestoreOptions {
        staged: reset,
        worktree: checkout || index_only,
        overlay: checkout || index_only,
        allow_missing: reset,
        no_clobber: index_only,
    };
    let mut stage = 0;
    let mut source = None;
    let mut quiet = false;
    let mut all = false;
    let mut paths = Vec::new();
    let mut args = args.iter();
    let mut after = false;
    let explicit = matches!(command, "checkout" | "reset");
    while let Some(arg) = args.next() {
        if after {
            paths.push(arg);
            continue;
        }
        if arg == b"--" {
            after = true;
            continue;
        }
        let text =
            || std::str::from_utf8(arg).map_err(|_| Fail::Fatal("invalid UTF-8 option".into()));
        if !arg.starts_with(b"-") {
            if explicit {
                if source.replace(text()?).is_some() {
                    return Err(usage(command, "[<tree>] -- <path>..."));
                }
            } else {
                paths.push(arg)
            }
            continue;
        }
        match text()? {
            "-q" | "--quiet" => quiet = true,
            "--staged" | "-S" if command == "restore" => options.staged = true,
            "--worktree" | "-W" if command == "restore" => options.worktree = true,
            "-SW" | "-WS" if command == "restore" => {
                options.staged = true;
                options.worktree = true;
            }
            "-s" | "--source" if command == "restore" => {
                let tree = args
                    .next()
                    .ok_or_else(|| usage(command, "--source <tree>"))?;
                source = Some(std::str::from_utf8(tree).map_err(|_| "invalid source")?);
            }
            v if command == "restore" && v.starts_with("--source=") => source = Some(&v[9..]),
            "-2" | "--ours" if !reset => stage = 2,
            "-3" | "--theirs" if !reset => stage = 3,
            "--overlay" if !reset => options.overlay = true,
            "--no-overlay" if !reset => options.overlay = false,
            "-a" | "--all" if index_only => all = true,
            "-f" | "--force" if index_only => options.no_clobber = false,
            "-af" | "-fa" if index_only => {
                all = true;
                options.no_clobber = false;
            }
            v if index_only && v.starts_with("--stage=") => {
                stage = v[8..]
                    .parse()
                    .ok()
                    .filter(|s| matches!(s, 1..=3))
                    .ok_or("invalid stage")?
            }
            s => return Err(unknown_option(command, s, "[<options>] [--] <path>...")),
        }
    }
    if paths.is_empty() && !all {
        if index_only {
            return Ok(());
        }
        return Err("you must specify path(s) to restore".into());
    }
    if all && !paths.is_empty() {
        return Err("can't mix --all and explicit filenames".into());
    }
    if !options.staged {
        options.worktree = true;
    }
    if checkout && source.is_some() {
        options.staged = true;
    }
    if stage != 0 && (source.is_some() || options.staged) {
        return Err("cannot combine a stage with a tree source".into());
    }
    let origin = match source {
        Some(name) => RestoreSource::Tree(resolve_tree(&repo, name)?),
        None if reset && matches!(repo.head_id(), Err(puregit::Error::NotFound(_))) => {
            RestoreSource::Empty
        }
        None if options.staged => RestoreSource::Tree(resolve_tree(&repo, "HEAD")?),
        None => RestoreSource::Index(stage),
    };
    let spec = if index_only {
        let mut items = Vec::new();
        let index = repo.index()?;
        for path in paths {
            let p = cwd.spec(path)?;
            if !index.entries.iter().any(|e| e.path == p) {
                return Err(Fail::Code(
                    1,
                    format!("git checkout-index: {} is not in the cache", lossy(path)),
                ));
            }
            let mut magic = pathspec::Magic::default();
            magic.literal = true;
            items.push(PathspecItem::new(path, magic, p, 0));
        }
        Pathspec::from_items(items)
    } else {
        cwd.pathspec(&paths)?
    };
    if let Err(e) = repo.restore_paths(origin, &spec, options) {
        return Err(match e {
            puregit::Error::Reference(msg) if index_only => {
                Fail::Code(1, format!("git checkout-index: {msg}"))
            }
            puregit::Error::Reference(msg) => Fail::Code(1, format!("error: {msg}")),
            other => other.into(),
        });
    }
    if checkout || command == "restore" {
        hooks::checkout(&repo, repo.head_id().ok(), false)?;
    }
    if reset && !quiet {
        reset::unstaged(&repo)?;
    }
    Ok(())
}
