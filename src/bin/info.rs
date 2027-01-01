//! Read-only Git plumbing for script authors.
use super::*;
use puregit::config::Config;
use puregit::repository::identity::user_identity;

const VARS: &[&str] = &[
    "GIT_COMMITTER_IDENT",
    "GIT_AUTHOR_IDENT",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_DEFAULT_BRANCH",
    "GIT_SHELL_PATH",
    "GIT_ATTR_SYSTEM",
    "GIT_ATTR_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_GLOBAL",
];

pub(super) fn var(args: &[String]) -> CmdResult {
    let bad = || usage("var", "(-l | <variable>)");
    let [asked] = args else {
        return Err(bad());
    };
    let list = asked == "-l";
    if !list && !VARS.contains(&asked.as_str()) {
        return Err(bad());
    }
    let repo = open_optional()?;
    let config = if let Some(repo) = &repo {
        repo.effective_config()?
    } else {
        Config::of_user()?
    };
    if list {
        for (section, sub, key, value) in config.iter() {
            if let Some(sub) = sub {
                println!("{section}.{sub}.{key}={value}");
            } else {
                println!("{section}.{key}={value}");
            }
        }
    }
    let env = |key| std::env::var(key).ok();
    let cfg = |s, k| config.get(s, None, k).map(str::to_owned);
    let editor = || {
        env("GIT_EDITOR")
            .or_else(|| cfg("core", "editor"))
            .or_else(|| env("VISUAL").filter(|_| env("TERM").is_some_and(|t| t != "dumb")))
            .or_else(|| env("EDITOR"))
            .or_else(|| env("TERM").filter(|t| t != "dumb").map(|_| "vi".into()))
    };
    let path = |p: PathBuf| p.to_string_lossy().replace('\\', "/");
    let (system, attrs) = Config::system_paths();
    for &name in VARS {
        if !list && asked != name {
            continue;
        }
        let value = match name {
            "GIT_COMMITTER_IDENT" | "GIT_AUTHOR_IDENT" => {
                let role = if name == "GIT_COMMITTER_IDENT" {
                    Role::Committer
                } else {
                    Role::Author
                };
                let result = match &repo {
                    Some(repo) => repo.identity(role),
                    None => user_identity(role),
                };
                let identity = match result {
                    Ok(i) => i,
                    Err(_) if list => continue,
                    Err(e) => return Err(e.into()),
                };
                let mut bytes = Vec::new();
                identity.signature.write_to(&mut bytes);
                Some(String::from_utf8_lossy(&bytes).into_owned())
            }
            "GIT_EDITOR" => editor(),
            "GIT_SEQUENCE_EDITOR" => env("GIT_SEQUENCE_EDITOR")
                .or_else(|| cfg("sequence", "editor"))
                .or_else(editor),
            "GIT_PAGER" => Some(
                env("GIT_PAGER")
                    .or_else(|| cfg("core", "pager"))
                    .or_else(|| env("PAGER"))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "cat".into()),
            ),
            "GIT_DEFAULT_BRANCH" => {
                Some(cfg("init", "defaultbranch").unwrap_or_else(|| "main".into()))
            }
            "GIT_SHELL_PATH" => Some("/bin/sh".into()),
            "GIT_ATTR_SYSTEM" => attrs.clone().map(path),
            "GIT_ATTR_GLOBAL" => cfg("core", "attributesfile").or_else(|| {
                env("XDG_CONFIG_HOME")
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".config")))
                    .map(|p| path(p.join("git/attributes")))
            }),
            "GIT_CONFIG_SYSTEM" => system.clone().map(path),
            "GIT_CONFIG_GLOBAL" => {
                for p in Config::global_files() {
                    if list {
                        print!("{name}=");
                    }
                    println!("{}", path(p));
                }
                continue;
            }
            _ => unreachable!(),
        };
        if let Some(value) = value {
            if list {
                print!("{name}=");
            }
            println!("{value}");
        } else if !list {
            return Err(Fail::Code(1, String::new()));
        }
    }
    Ok(())
}

fn size(bytes: u64, human: bool) -> String {
    if !human {
        return (bytes / 1024).to_string();
    }
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut scaled = bytes as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        scaled /= 1024.;
        if scaled < 1024. {
            return format!("{scaled:.2} {unit}");
        }
    }
    unreachable!()
}

pub(super) fn count(args: &[String]) -> CmdResult {
    let mut verbose = false;
    let mut human = false;
    for arg in args {
        match arg.as_str() {
            "-v" | "--verbose" => verbose = true,
            "-H" | "--human-readable" => human = true,
            "-vH" | "-Hv" => {
                verbose = true;
                human = true;
            }
            _ => return Err(unknown_option("count-objects", arg, "[-v] [-H]")),
        }
    }
    let repo = open_here()?;
    let db = repo.objects();
    let local = repo.git_path("objects");
    let objects = WorkDir::open(&local)?;
    let cwd = std::env::current_dir()?;
    let (mut count, mut bytes, mut pack_bytes, mut prune, mut garbage, mut garbage_bytes) =
        (0, 0, 0, 0, 0, 0);
    let mut junk = |root: &Path, path: &[u8], len: u64| {
        garbage += 1;
        garbage_bytes += len;
        eprintln!(
            "warning: garbage found: {}",
            lossy(&path_bytes(
                &root.strip_prefix(&cwd).unwrap_or(root).join(os_path(path))
            ))
        );
    };
    // Git also reports stray files in alternate pack directories, but
    // only local packs contribute to the number of objects and bytes.
    if verbose {
        for (slot, root) in std::iter::once(local.as_path())
            .chain(db.alternate_stores().map(|s| s.root()))
            .enumerate()
        {
            let objects = WorkDir::open(root)?;
            if objects.kind(b"pack")? != Some(FileType::Directory) {
                continue;
            }
            let pack = objects.subdir(b"pack")?;
            let list = pack.list_root()?;
            let names: BTreeSet<_> = list
                .iter()
                .filter(|(_, k)| *k == FileType::File)
                .map(|(n, _)| n.as_slice())
                .collect();
            for &name in &names {
                if name.starts_with(b"multi-pack-index") {
                    continue;
                }
                let known = name.iter().rposition(|&c| c == b'.').and_then(|dot| {
                    let (stem, ext) = name.split_at(dot);
                    let pair = names.contains([stem, b".pack"].concat().as_slice())
                        && names.contains([stem, b".idx"].concat().as_slice());
                    if pair
                        && matches!(
                            ext,
                            b".pack"
                                | b".idx"
                                | b".rev"
                                | b".keep"
                                | b".bitmap"
                                | b".promisor"
                                | b".mtimes"
                        )
                    {
                        Some(ext)
                    } else {
                        None
                    }
                });
                let len = pack
                    .root()
                    .symlink_metadata(name)
                    .map_err(|e| e.to_string())?
                    .len();
                match known {
                    Some(b".pack" | b".idx") if slot == 0 => pack_bytes += len,
                    None => junk(root, &[b"pack/".as_slice(), name].concat(), len),
                    _ => (),
                }
            }
        }
    }
    for (prefix, kind) in objects.list_root()? {
        if kind != FileType::Directory
            || prefix.len() != 2
            || !prefix.iter().all(u8::is_ascii_hexdigit)
        {
            continue;
        }
        let dir = objects.subdir(&prefix)?;
        for (name, kind) in dir.list_root()? {
            if kind != FileType::File {
                continue;
            }
            let Some(meta) = dir.file_metadata(&name)? else {
                continue;
            };
            if name.len() + 2 != repo.algo().hex_len() || !name.iter().all(u8::is_ascii_hexdigit) {
                if verbose {
                    junk(&local, &[&prefix[..], b"/", &name].concat(), meta.len());
                }
                continue;
            }
            count += 1;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                bytes += meta.blocks() * 512;
            }
            #[cfg(not(unix))]
            {
                bytes += meta.len();
            }
            if verbose && db.pack_count() > 0 {
                let hex = [prefix.as_slice(), &name].concat();
                let id = ObjectId::from_hex(repo.algo(), &lossy(&hex))?;
                if db.contains_packed(&id) {
                    prune += 1;
                }
            }
        }
    }
    if verbose {
        println!(
            "count: {count}\nsize: {}\nin-pack: {}\npacks: {}\nsize-pack: {}\nprune-packable: {prune}\ngarbage: {garbage}\nsize-garbage: {}",
            size(bytes, human),
            db.packed_object_count(),
            db.pack_count(),
            size(pack_bytes, human),
            size(garbage_bytes, human)
        );
        for alternate in db.alternate_stores() {
            println!(
                "alternate: {}",
                lossy(&path_bytes(&discovery::real_path(alternate.root())?))
            );
        }
    } else {
        println!(
            "{count} objects, {}{}",
            size(bytes, human),
            if human { "" } else { " kilobytes" }
        );
    }
    Ok(())
}
