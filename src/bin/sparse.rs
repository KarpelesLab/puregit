//! Manage worktree-local sparse-checkout definitions and apply them to the index.
use super::*;
use puregit::config::Config;
use puregit::sparse::Sparse;
use std::io::{BufRead, Read};
const SYN: &str = "(init | list | set | add | reapply | disable | check-rules) [<options>]";
const FILE: &[u8] = b"info/sparse-checkout";

#[derive(Default)]
struct Args {
    cone: Option<bool>,
    sparse: Option<bool>,
    skip: bool,
    stdin: bool,
    nul: bool,
    rules: Option<PathBuf>,
    paths: Vec<Vec<u8>>,
}

fn decode(line: &[u8]) -> Result<Vec<u8>, Fail> {
    if !line.starts_with(b"\"") {
        return Ok(line.to_vec());
    }
    let (decoded, rest) = puregit::lfs::attributes::unquote_c(line).ok_or("invalid quoted path")?;
    if !rest.is_empty() {
        return Err("invalid quoted path".into());
    }
    Ok(decoded)
}

impl Args {
    fn parse(action: &str, args: &[Vec<u8>]) -> Result<Self, Fail> {
        let mut opt = Self::default();
        let bad = || usage("sparse-checkout", SYN);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_slice() {
                b"--" => {
                    opt.paths.extend(args.cloned());
                    break;
                }
                b"--cone" => opt.cone = Some(true),
                b"--no-cone" => opt.cone = Some(false),
                b"--sparse-index" => opt.sparse = Some(true),
                b"--no-sparse-index" => opt.sparse = Some(false),
                b"--skip-checks" => opt.skip = true,
                b"--stdin" if matches!(action, "set" | "add") => opt.stdin = true,
                b"-z" if action == "check-rules" => opt.nul = true,
                b"--rules-file" if action == "check-rules" => {
                    opt.rules = Some(os_path(args.next().ok_or_else(bad)?))
                }
                s if action == "check-rules" && s.starts_with(b"--rules-file=") => {
                    opt.rules = Some(os_path(&s[13..]))
                }
                s if s.starts_with(b"-") => return Err(bad()),
                _ => opt.paths.push(arg.clone()),
            }
        }
        if !opt.paths.is_empty() && (opt.stdin || !matches!(action, "set" | "add")) {
            return Err(bad());
        }
        if opt.stdin {
            for line in std::io::stdin().lock().split(b'\n') {
                let line = line?;
                opt.paths
                    .push(line.strip_suffix(b"\r").unwrap_or(&line).to_vec());
            }
        }
        Ok(opt)
    }
}

fn check(opt: &Args, raw: &[u8], cone: bool, fold: bool) -> CmdResult {
    let rules = if let Some(file) = &opt.rules {
        let mut bytes = Vec::new();
        bundle::input(file)?.read_to_end(&mut bytes)?;
        if cone {
            Sparse::cone(
                bytes
                    .split(|&b| b == b'\n')
                    .map(decode)
                    .collect::<Result<Vec<_>, _>>()?,
                fold,
            )
        } else {
            Sparse::parse(&bytes, false, fold)
        }
    } else {
        Sparse::parse(raw, cone, fold)
    };
    let end = if opt.nul { 0 } else { b'\n' };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for line in std::io::stdin().lock().split(end) {
        let line = line?;
        let path = if opt.nul { line } else { decode(&line)? };
        if !path.is_empty() && rules.includes(&path) {
            if opt.nul {
                out.write_all(&path)?;
            } else {
                out.write_all(quote_path(&path).as_bytes())?;
            }
            out.write_all(&[end])?;
        }
    }
    out.flush()?;
    Ok(())
}

fn definition(
    repo: &Repository,
    opt: &Args,
    action: &str,
    raw: &[u8],
    cone: bool,
) -> Result<Vec<u8>, Fail> {
    if matches!(action, "init" | "reapply") && !raw.is_empty() {
        return Ok(raw.to_vec());
    }
    if !cone {
        let mut bytes = if action == "add" {
            raw.to_vec()
        } else {
            Vec::new()
        };
        if action == "init" {
            return Ok(b"/*\n!/*/\n".to_vec());
        }
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        for pattern in &opt.paths {
            bytes.extend(pattern);
            bytes.push(b'\n');
        }
        return Ok(bytes);
    }
    let cwd = Cwd::in_work_tree(repo)?;
    let current = Sparse::parse(raw, true, false);
    let mut dirs = if action == "add" {
        current
            .directories()
            .ok_or("existing patterns are not in cone mode")?
            .clone()
    } else {
        BTreeSet::new()
    };
    let index = repo.index()?;
    for path in &opt.paths {
        let mut path = if opt.stdin {
            decode(path)?
        } else {
            path.clone()
        };
        if !opt.skip {
            if path.starts_with(b"/") {
                return Err("specify directories rather than patterns (no leading slash)".into());
            }
            if path.iter().any(|b| b"*?[]\\".contains(b)) {
                return Err("specify directories rather than patterns.  If your directory really has any of '*?[]\\' in it, pass --skip-checks".into());
            }
        }
        path = pathspec::normalize(&cwd.prefix, &path)
            .ok_or_else(|| format!("could not normalize path {}", lossy(&path)))?
            .0;
        if path.ends_with(b"/") {
            path.pop();
        }
        if path.is_empty() {
            continue;
        }
        if path.contains(&b'\n') || !puregit::index::is_safe_index_path(&path) {
            return Err("invalid sparse checkout directory".into());
        }
        if !opt.skip
            && let Ok(i) = index.entries.binary_search_by(|e| e.path.cmp(&path))
            && index.entries[i].mode != 0o160000
        {
            return Err(format!("'{}' is not a directory; to treat it as a directory anyway, rerun with --skip-checks",lossy(&path)).into());
        }
        dirs.insert(path);
    }
    Ok(Sparse::cone(dirs, false).cone_patterns().unwrap())
}

fn edit(before: &str, keys: &[(&str, &str, bool)]) -> Result<String, Fail> {
    let mut text = before.to_owned();
    let mut cfg = Config::parse(before)?;
    for &(section, key, enabled) in keys {
        if cfg.get_bool(section, None, key) == Some(enabled) {
            continue;
        }
        cfg.set(section, None, key, if enabled { "true" } else { "false" });
        text = cfg.edit_text(&text, &format!("{section}.{key}"))?;
    }
    Ok(text)
}

pub(super) fn run(args: &[Vec<u8>]) -> CmdResult {
    let bad = || usage("sparse-checkout", SYN);
    let (action, args) = args.split_first().ok_or_else(bad)?;
    let action = std::str::from_utf8(action).map_err(|_| bad())?;
    if !matches!(
        action,
        "init" | "set" | "add" | "list" | "check-rules" | "disable" | "reapply"
    ) {
        return Err(bad());
    }
    let opt = Args::parse(action, args)?;
    let repo = open_here()?;
    work_tree(&repo, "sparse-checkout")?;
    let cfg = repo.effective_config()?;
    let enabled = cfg.get_bool("core", None, "sparseCheckout") == Some(true);
    let previous = cfg
        .get_bool("core", None, "sparseCheckoutCone")
        .unwrap_or(!enabled);
    let cone = opt
        .cone
        .unwrap_or(if action == "set" { true } else { previous });
    let fold = cfg.get_bool("core", None, "ignorecase") == Some(true);
    let dir = WorkDir::open(repo.git_dir())?;
    let old = dir.read_file(FILE)?;
    let raw = old.as_deref().unwrap_or_default();
    match action {
        "check-rules" => return check(&opt, raw, cone, fold),
        "list" if !enabled => return Err("this worktree is not sparse".into()),
        "list" => {
            if let Some(dirs) = Sparse::parse(raw, previous, false).directories() {
                for path in dirs {
                    println!("{}", quote_path(path));
                }
            } else {
                emit(raw);
            }
            return Ok(());
        }
        "add" if !enabled => return Err("no sparse-checkout to add to".into()),
        "reapply" if !enabled => {
            return Err("must be in a sparse-checkout to reapply sparsity patterns".into());
        }
        "disable" if !enabled => return Ok(()),
        _ => (),
    }
    if opt.sparse == Some(true) {
        return Err("sparse index is not supported".into());
    }
    let active = action != "disable";
    let patterns = if active {
        definition(&repo, &opt, action, raw, cone)?
    } else {
        raw.to_vec()
    };
    let rules = active.then(|| Sparse::parse(&patterns, cone, fold));
    let plan = repo.plan_sparse(rules.as_ref())?;
    if !plan.modified().is_empty() {
        eprintln!(
            "warning: The following paths are not up to date and were left despite sparse patterns:"
        );
        for path in plan.modified() {
            eprintln!("\t{}", lossy(path));
        }
        eprintln!(
            "\nAfter fixing the above paths, you may want to run `git sparse-checkout reapply`."
        );
    }
    let common = repo.common_dir().join("config");
    let private = repo.git_dir().join("config.worktree");
    let mut keys = vec![
        ("core", "sparseCheckout", active),
        ("core", "sparseCheckoutCone", active && cone),
    ];
    if !active || opt.sparse == Some(false) {
        keys.push(("index", "sparse", false));
    }
    let shared = config::read(&common)?;
    let local = config::read(&private)?;
    let mut updated = edit(&shared, &[("extensions", "worktreeConfig", true)])?;
    // Once worktreeConfig is enabled, a shared core.worktree or core.bare
    // applies to linked worktrees too. Keep those on the main checkout only.
    let main = repo.common_dir().join("config.worktree");
    let original = config::read(&main)?;
    let mut migrated = original.clone();
    if updated != shared {
        let mut common_cfg = Config::parse(&updated)?;
        let mut main_cfg = Config::parse(&original)?;
        for key in ["worktree", "bare"] {
            if key == "bare" && common_cfg.get_bool("core", None, key) != Some(true) {
                continue;
            }
            if let Some(value) = common_cfg.get("core", None, key) {
                main_cfg.set("core", None, key, value);
                common_cfg.unset("core", None, key);
                let name = format!("core.{key}");
                migrated = main_cfg.edit_text(&migrated, &name)?;
                updated = common_cfg.edit_text(&updated, &name)?;
            }
        }
    }
    let settings = edit(if main == private { &migrated } else { &local }, &keys)?;
    let changed = active && old.as_deref() != Some(&patterns);
    if changed {
        dir.create_dir_all(b"info")?;
        dir.write_atomic_with(FILE, 0o666, |file| {
            if dir.read_file(FILE)? != old {
                return Err(puregit::Error::Reference(
                    "sparse patterns changed concurrently".into(),
                ));
            }
            file.write_all(&patterns)?;
            Ok(())
        })?;
    }
    let mut migrated_main = false;
    let mut shared_written = false;
    let mut local_written = false;
    let result = (|| {
        if main != private && migrated != original {
            config::write(&main, &original, &migrated)?;
            migrated_main = true;
        }
        if local != settings {
            config::write(&private, &local, &settings)?;
            local_written = true;
        }
        if shared != updated {
            config::write(&common, &shared, &updated)?;
            shared_written = true;
        }
        plan.apply()?;
        Ok(())
    })();
    if result.is_err() {
        if shared_written {
            let _ = config::write(&common, &updated, &shared);
        }
        if local_written {
            let _ = config::write(&private, &settings, &local);
        }
        if migrated_main {
            let _ = config::write(&main, &migrated, &original);
        }
        if changed && dir.read_file(FILE)?.as_deref() == Some(&patterns) {
            if let Some(before) = old {
                dir.write_atomic(FILE, &before, 0o666)?;
            } else {
                dir.remove_file(FILE)?;
            }
        }
    }
    result
}
