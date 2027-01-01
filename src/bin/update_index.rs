//! Edit the index in one lock transaction. Git's --index-info records may
//! contain several stages for one path, or remove and recreate it in order.
use super::*;
use puregit::index::{EXT_SKIP_WORKTREE, Index, IndexEntry};
use puregit::lfs::attributes::unquote_c;
use puregit::repository::Stage;
use std::io::BufRead;

const SYN: &str = "[<options>] [--] [<file>...]";

#[derive(Default)]
struct Options {
    add: bool,
    remove: bool,
    force_remove: bool,
    replace: bool,
    verbose: bool,
    quiet: bool,
    nul: bool,
    assume: Option<bool>,
    skip: Option<bool>,
    chmod: Option<bool>,
    ignore_missing: bool,
    allow_unmerged: bool,
    ignore_skip: bool,
}

fn path(cwd: &Cwd, raw: &[u8]) -> Result<Vec<u8>, Fail> {
    let p = cwd.locate(raw).ok_or_else(|| cwd.outside(raw))?;
    if !is_trackable(&p) {
        return Err(format!("invalid path '{}'", lossy(raw)).into());
    }
    Ok(p)
}

fn entry(
    algo: HashAlgo,
    mode: &[u8],
    oid: &[u8],
    stage: u8,
    p: Vec<u8>,
) -> Result<Option<IndexEntry>, Fail> {
    let bits = u32::from_str_radix(&lossy(mode), 8).map_err(|_| "invalid mode")?;
    let id = ObjectId::from_hex(algo, &lossy(oid)).map_err(|_| "invalid object name")?;
    if bits == 0 {
        return Ok(None);
    }
    let mode = FileMode::from_mode_bits(bits)?;
    if mode.is_tree() || stage > 3 || id.is_zero() {
        return Err("invalid index entry".into());
    }
    let mut e = puregit::checkout::fresh_entry(&p, mode, id);
    e.stage = stage;
    Ok(Some(e))
}

fn unquote(raw: &[u8], nul: bool) -> Result<Vec<u8>, Fail> {
    if nul || !raw.starts_with(b"\"") {
        return Ok(raw.to_vec());
    }
    let (p, tail) = unquote_c(raw).ok_or("badly quoted path")?;
    if !tail.is_empty() {
        return Err("badly quoted path".into());
    }
    Ok(p)
}

fn read_info(index: &mut Index, cwd: &Cwd, nul: bool) -> CmdResult {
    let mut entries: BTreeMap<Vec<u8>, Vec<IndexEntry>> = BTreeMap::new();
    for e in index.entries.drain(..) {
        entries.entry(e.path.clone()).or_default().push(e);
    }
    for line in std::io::stdin().lock().split(if nul { 0 } else { b'\n' }) {
        let line = line?;
        let bad = || format!("malformed index info {}", lossy(&line));
        let tab = line.iter().position(|&c| c == b'\t').ok_or_else(bad)?;
        let p = path(cwd, &unquote(&line[tab + 1..], nul)?)?;
        let fields: Vec<_> = line[..tab].split(|&b| b == b' ').collect();
        let (mode, id, stage) = match fields.as_slice() {
            [mode, id] => (*mode, *id, 0),
            [mode, id, [stage @ b'0'..=b'3']] => (*mode, *id, stage - b'0'),
            [mode, b"blob" | b"commit" | b"tree", id] => (*mode, *id, 0),
            _ => return Err(bad().into()),
        };
        if let Some(e) = entry(index.algo, mode, id, stage, p.clone())? {
            let existing = entries.entry(p).or_default();
            existing.retain(|x| stage != 0 && x.stage != 0 && x.stage != stage);
            existing.push(e);
            existing.sort_unstable_by_key(|e| e.stage);
        } else {
            entries.remove(&p);
        }
    }
    index.entries = entries.into_values().flatten().collect();
    Ok(())
}

fn cache(
    index: &mut Index,
    cwd: &Cwd,
    opts: &Options,
    mode: &[u8],
    id: &[u8],
    raw: &[u8],
) -> CmdResult {
    let p = path(cwd, raw)?;
    let Some(e) = entry(index.algo, mode, id, 0, p.clone())? else {
        return Err("invalid cacheinfo mode".into());
    };
    if !opts.add && !index.entries.iter().any(|e| e.path == p) {
        return Err(format!("git update-index: --cacheinfo cannot add {}", lossy(&p)).into());
    }
    index.entries.retain(|e| e.path != p);
    index.entries.push(e);
    Ok(())
}

fn files(repo: &Repository, index: &mut Index, paths: &[Vec<u8>], opts: &Options) -> CmdResult {
    if paths.is_empty() {
        return Ok(());
    }
    let wd = WorkDir::open(&work_tree(repo, "update-index")?)?;
    let mut changes = BTreeMap::new();
    let mut modes = BTreeMap::new();
    let mut tracked: BTreeMap<_, _> = index
        .entries
        .iter_mut()
        .map(|e| (e.path.clone(), e))
        .collect();
    let honor_mode = repo
        .effective_config()?
        .get_bool("core", None, "filemode")
        .unwrap_or(cfg!(unix));
    for p in paths {
        let old = tracked.get_mut(p);
        if opts.assume.is_some() || opts.skip.is_some() {
            let e = old
                .filter(|e| e.stage == 0)
                .ok_or_else(|| format!("Unable to mark file {}", lossy(p)))?;
            if let Some(value) = opts.assume {
                e.assume_valid = value;
            } else if opts.skip == Some(true) {
                e.extended_flags |= EXT_SKIP_WORKTREE;
            } else {
                e.extended_flags &= !EXT_SKIP_WORKTREE;
            }
            continue;
        }
        let marked = old
            .as_ref()
            .is_some_and(|e| e.extended_flags & EXT_SKIP_WORKTREE != 0);
        if marked && (opts.ignore_skip || !opts.remove && !opts.force_remove) {
            continue;
        }
        let kind = wd.kind(p)?;
        let action = if opts.force_remove || marked || kind.is_none() {
            if !opts.remove && !opts.force_remove {
                return Err(format!("Unable to process path {}", lossy(p)).into());
            }
            Stage::Remove
        } else {
            if old.is_none() && !opts.add {
                return Err(format!("Unable to process path {}", lossy(p)).into());
            }
            if kind == Some(FileType::Directory) {
                if let Some(head) = repo.submodule(p).and_then(|r| r.head_id().ok()) {
                    Stage::Gitlink(head)
                } else if old.is_some_and(|e| e.mode == 0o160000) {
                    continue;
                } else if opts.remove {
                    Stage::Remove
                } else {
                    return Err(format!("Unable to process path {}", lossy(p)).into());
                }
            } else {
                if let Some(exec) = opts.chmod {
                    modes.insert(p.clone(), if exec { 0o100755 } else { 0o100644 });
                } else if !honor_mode
                    && let Some(e) = old
                    && e.mode & 0o170000 == 0o100000
                {
                    modes.insert(p.clone(), e.mode);
                }
                Stage::File
            }
        };
        if opts.verbose {
            let verb = if matches!(action, Stage::Remove) {
                "remove"
            } else {
                "add"
            };
            emit(&[verb.as_bytes(), b" '", p, b"'\n"].concat());
        }
        changes.insert(p.clone(), action);
    }
    repo.stage_paths(index, &changes)?;
    for e in &mut index.entries {
        if let Some(mode) = modes.get(&e.path) {
            if e.mode & 0o170000 == 0o100000 {
                e.mode = *mode;
            } else if opts.chmod.is_some() {
                return Err("cannot chmod non-regular file".into());
            }
        }
    }
    Ok(())
}

fn check_conflicts(index: &mut Index, replace: bool, original: &BTreeSet<Vec<u8>>) -> CmdResult {
    let mut discarded = BTreeSet::new();
    let current: BTreeSet<&[u8]> = index.entries.iter().map(|e| e.path.as_slice()).collect();
    for &p in &current {
        for dir in parents(p).filter(|d| current.contains(d)) {
            if !replace || original.contains(dir) == original.contains(p) {
                return Err(
                    format!("'{}' appears as both a file and as a directory", lossy(dir)).into(),
                );
            }
            discarded.insert(if original.contains(dir) {
                dir.to_vec()
            } else {
                p.to_vec()
            });
        }
    }
    if !discarded.is_empty() {
        index.entries.retain(|e| !discarded.contains(&e.path));
    }
    Ok(())
}

pub(super) fn run(args: &[Vec<u8>]) -> CmdResult {
    let repo = open_here()?;
    let cwd = Cwd::of(&repo)?;
    if args.len() == 1 && args[0] == b"--show-index-version" {
        println!("{}", repo.index()?.version);
        return Ok(());
    }
    let mut lock = repo.lock_index()?;
    let mut index = repo.index()?;
    let adding = args
        .iter()
        .any(|a| matches!(a.as_slice(), b"--add" | b"--index-info"));
    let original = if adding && args.iter().any(|a| a == b"--replace") {
        index
            .entries
            .iter()
            .filter(|e| e.stage == 0)
            .map(|e| e.path.clone())
            .collect()
    } else {
        BTreeSet::new()
    };
    let mut opt = Options::default();
    let mut rest = args.iter().map(Vec::as_slice);
    let mut paths = Vec::new();
    let mut dirty = false;
    let mut after = false;
    let mut show = false;
    let mut split = None;
    let bad = || usage("update-index", SYN);
    while let Some(a) = rest.next() {
        if after || !a.starts_with(b"-") {
            paths.push(path(&cwd, a)?);
            continue;
        }
        if !paths.is_empty() {
            files(&repo, &mut index, &paths, &opt)?;
            paths.clear();
        }
        match a {
            b"--" => after = true,
            b"-q" | b"--quiet" => opt.quiet = true,
            b"--verbose" => opt.verbose = true,
            b"--add" => opt.add = true,
            b"--no-add" => opt.add = false,
            b"--remove" => opt.remove = true,
            b"--no-remove" => opt.remove = false,
            b"--force-remove" => opt.force_remove = true,
            b"--replace" => opt.replace = true,
            b"--ignore-missing" => opt.ignore_missing = true,
            b"--unmerged" => opt.allow_unmerged = true,
            b"--clear-resolve-undo" => index.set_resolve_undo(&Default::default())?,
            b"--unresolve" => {
                let names = rest
                    .map(|raw| path(&cwd, raw))
                    .collect::<Result<BTreeSet<_>, _>>()?;
                index.unresolve(|p| names.contains(p))?;
                break;
            }
            b"--ignore-skip-worktree-entries" => opt.ignore_skip = true,
            b"--skip-worktree" | b"--no-skip-worktree" => opt.skip = Some(a == b"--skip-worktree"),
            b"--assume-unchanged" | b"--no-assume-unchanged" => {
                opt.assume = Some(a == b"--assume-unchanged")
            }
            b"--chmod=+x" | b"--chmod=-x" => opt.chmod = Some(a.ends_with(b"+x")),
            b"-z" => opt.nul = true,
            b"--show-index-version" => show = true,
            b"--split-index" | b"--no-split-index" => split = Some(a == b"--split-index"),
            _ if a == b"--index-version" || a.starts_with(b"--index-version=") => {
                let raw = if let Some(v) = a.strip_prefix(b"--index-version=") {
                    v
                } else {
                    rest.next().ok_or_else(bad)?
                };
                let n = lossy(raw).parse().map_err(|_| bad())?;
                if !(2..=4).contains(&n) {
                    return Err(format!("index-version {n} not in range: 2..4").into());
                }
                index.version = n;
            }
            b"--cacheinfo" => {
                let first = rest.next().ok_or_else(bad)?;
                let mut fields = first.splitn(3, |&c| c == b',');
                let mode = fields.next().unwrap();
                let (id, raw) = if let Some(id) = fields.next() {
                    (id, fields.next().ok_or_else(bad)?)
                } else {
                    (rest.next().ok_or_else(bad)?, rest.next().ok_or_else(bad)?)
                };
                cache(&mut index, &cwd, &opt, mode, id, raw)?;
            }
            b"--stdin" | b"--index-info" => {
                if rest.next().is_some() {
                    return Err(bad());
                }
                if a == b"--index-info" {
                    read_info(&mut index, &cwd, opt.nul)?;
                } else {
                    for line in std::io::stdin()
                        .lock()
                        .split(if opt.nul { 0 } else { b'\n' })
                    {
                        paths.push(path(&cwd, &unquote(&line?, opt.nul)?)?);
                    }
                }
            }
            b"--refresh" | b"--really-refresh" => {
                let changed = repo.refresh_index(
                    &mut index,
                    a == b"--really-refresh",
                    opt.ignore_missing,
                    opt.allow_unmerged,
                )?;
                if !opt.quiet && !changed.is_empty() {
                    let unmerged: BTreeSet<_> = index
                        .entries
                        .iter()
                        .filter(|e| e.stage != 0)
                        .map(|e| e.path.as_slice())
                        .collect();
                    for p in changed {
                        let message = if !unmerged.contains(p.as_slice()) {
                            b": needs update\n".as_slice()
                        } else {
                            b": needs merge\n"
                        };
                        emit(&[&p[..], message].concat());
                        dirty = true;
                    }
                }
            }
            b"--again" | b"-g" => {
                let head = match repo.head_id() {
                    Ok(id) => {
                        puregit::walk::flatten_tree(repo.history(), &read_commit(&repo, &id)?.tree)?
                    }
                    Err(_) => BTreeMap::new(),
                };
                let selected = cwd.pathspec(&rest.collect::<Vec<_>>())?;
                paths.extend(
                    index
                        .entries
                        .iter()
                        .filter(|e| {
                            e.stage == 0
                                && selected.matches(&e.path)
                                && head.get(&e.path).copied().map(side_of) != Some((e.mode, e.id))
                        })
                        .map(|e| e.path.clone()),
                );
                break;
            }
            b"--force-write-index" => (),
            _ => return Err(unknown_option("update-index", &lossy(a), SYN)),
        }
    }
    files(&repo, &mut index, &paths, &opt)?;
    if adding {
        check_conflicts(&mut index, opt.replace, &original)?;
    }
    lock.prepare_split(&index, split)?;
    lock.publish()?;
    if show {
        println!("{}", repo.index()?.version);
    }
    if dirty {
        return Err(Fail::Code(1, String::new()));
    }
    Ok(())
}
