use super::*;
use puregit::config::Config;
use puregit::vfs::{StdFs, Vfs};

const SYN: &str =
    "[--global|--system|--local|--worktree|--file <path>] [--show-origin] <name> [<value>]";

fn origin(path: Option<&Path>, repo: Option<&Repository>, null: bool) -> String {
    let Some(path) = path else {
        return "command line:".into();
    };
    let name = if let Some(repo) = repo
        && let Some(root) = repo.work_tree()
        && std::env::current_dir().is_ok_and(|cwd| cwd == root)
        && let Ok(short) = path.strip_prefix(root)
        && short.starts_with(".git")
    {
        lossy(&path_bytes(short)).into_owned()
    } else {
        path.display().to_string()
    };
    if null {
        format!("file:{name}")
    } else {
        format!("file:{}", quote_path(name.as_bytes()))
    }
}

pub(super) fn read(path: &Path) -> Result<String, Fail> {
    if !path.try_exists()? {
        return Ok(String::new());
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    let file = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid config path")?;
    Ok(String::from_utf8(StdFs::new(parent).read(file)?).map_err(|_| "invalid config encoding")?)
}

pub(super) fn write(path: &Path, before: &str, after: &str) -> CmdResult {
    let resolved = if path.is_symlink() {
        path.canonicalize()?
    } else {
        path.to_owned()
    };
    let parent = resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid config path")?;
    let lock = format!("{file}.lock");
    let dir = toctou::Dir::open(parent).map_err(|e| e.to_string())?;
    let opts = toctou::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600);
    let handle = dir
        .open_with(lock.as_str(), &opts)
        .map_err(|e| format!("could not lock config file {}: {e}", path.display()))?;
    let result = (move || -> CmdResult {
        if read(path)? != before {
            return Err("configuration changed during edit".into());
        }
        #[cfg(unix)]
        if let Ok(meta) = oscall::fs::metadata(path) {
            oscall::fs::set_handle_permissions(&handle, meta.permissions())
                .map_err(|e| e.to_string())?;
        }
        let mut bytes = after.as_bytes();
        while !bytes.is_empty() {
            let written = oscall::io::write(&handle, bytes).map_err(|e| e.to_string())?;
            if written == 0 {
                return Err("could not write config lock".into());
            }
            bytes = &bytes[written..];
        }
        Ok(())
    })();
    let result = result.and_then(|()| {
        dir.rename(lock.as_str(), &dir, file)
            .map_err(|e| Fail::Fatal(e.to_string()))
    });
    if result.is_err() {
        let _ = dir.remove_file(lock.as_str());
    }
    result
}

pub(super) fn cmd_config(args: &[String]) -> CmdResult {
    let mut action = "auto";
    let (mut regexp, mut show_names, mut all, mut fixed) = (false, false, false, false);
    let (mut value, mut default) = (None, None);
    let mut scope = None;
    let mut file = None;
    let mut positional = Vec::new();
    let (mut show_origin, mut null, mut names, mut boolean) = (false, false, false, false);
    let mut args = args.iter();
    let bad = || usage("config", SYN);
    while let Some(arg) = args.next() {
        let s = arg.as_str();
        match s {
            "--get" => action = "get",
            "--get-color" => action = "color",
            "--get-colorbool" => action = "colorbool",
            "--get-all" => action = "get-all",
            "--get-regexp" => {
                action = "get-all";
                regexp = true;
                show_names = true;
            }
            "--regexp" if action == "get" => regexp = true,
            "--all" if action == "get" => all = true,
            "--show-names" if action == "get" => show_names = true,
            "--fixed-value" => fixed = true,
            "--value" if action == "get" => value = Some(args.next().ok_or_else(bad)?.as_str()),
            s if s.starts_with("--value=") && action == "get" => value = Some(&s[8..]),
            "--default" => default = Some(args.next().ok_or_else(bad)?.as_str()),
            s if s.starts_with("--default=") => default = Some(&s[10..]),
            "--unset" => action = "unset",
            "--unset-all" => action = "unset-all",
            "--replace-all" => action = "replace-all",
            "--add" => action = "add",
            "--list" | "-l" => action = "list",
            "--edit" | "-e" => action = "edit",
            "--show-origin" => show_origin = true,
            "--null" | "-z" => null = true,
            "--name-only" => names = true,
            "--bool" | "--type=bool" => boolean = true,
            "--local" | "--system" | "--global" | "--worktree" | "-f" | "--file" => {
                if scope.replace(s).is_some() {
                    return Err(bad());
                }
                if matches!(s, "-f" | "--file") {
                    file = Some(PathBuf::from(args.next().ok_or_else(bad)?));
                }
            }
            s if s.starts_with("--file=") => {
                if scope.replace("--file").is_some() {
                    return Err(bad());
                }
                file = Some(PathBuf::from(&s[7..]));
            }
            "get" | "set" | "unset" | "list" | "edit"
                if positional.is_empty() && action == "auto" =>
            {
                action = s
            }
            "--" => {
                positional.extend(args.map(String::as_str));
                break;
            }
            s if s.starts_with('-') && positional.is_empty() => {
                return Err(unknown_option("config", s, SYN));
            }
            s => positional.push(s),
        }
    }
    if action == "auto" {
        action = match positional.len() {
            1 => "get",
            2 => "set",
            _ => return Err(bad()),
        };
    }
    if all {
        action = "get-all";
    }
    let reading = matches!(action, "get" | "get-all" | "list" | "color" | "colorbool");
    if (fixed || default.is_some()) && !reading {
        return Err(bad());
    }
    let repo = if matches!(scope, Some("--global" | "--system" | "--file" | "-f"))
        && action != "edit"
    {
        None
    } else if Location::from_environment(&std::env::current_dir()?, &Environment::from_process())?
        .is_some()
    {
        Some(open_here()?)
    } else {
        None
    };
    let path = match scope {
        Some("--global") => Some(Config::global_file().ok_or("$HOME not set")?),
        Some("--system") => Some(Config::system_file().ok_or("no system config file")?),
        Some("-f" | "--file") => file,
        None if reading => None,
        other => {
            let r = repo.as_ref().ok_or("not in a git directory")?;
            if other == Some("--worktree")
                && r.config()?.get_bool("extensions", None, "worktreeConfig") == Some(true)
            {
                Some(r.git_dir().join("config.worktree"))
            } else {
                if other == Some("--worktree") && r.worktree_list()?.len() > 1 {
                    return Err("--worktree cannot be used with multiple working trees unless extensions.worktreeConfig is enabled".into());
                }
                Some(r.common_dir().join("config"))
            }
        }
    };
    if action == "edit" {
        let path = path.as_deref().ok_or_else(bad)?;
        if !path.exists() {
            write(path, "", "")?;
        }
        return editor::run(repo.as_ref(), path);
    }
    let mut original = String::new();
    let (mut cfg, origins) = if let Some(path) = path.as_deref() {
        original = read(path)?;
        (Config::parse(&original)?, Vec::new())
    } else {
        Config::with_origins(repo.as_ref())?
    };
    let (section, sub, name) = if action == "list" || regexp {
        ("", None, "")
    } else {
        Config::split_key(positional.first().ok_or_else(bad)?)
            .map_err(|e| Fail::Code(1, format!("error: {e}")))?
    };
    if reading {
        if positional.len() > 2 {
            return Err(bad());
        }
        if action == "color" {
            let value = cfg
                .get(section, sub, name)
                .or_else(|| positional.get(1).copied())
                .unwrap_or("");
            emit(color::parse(value)?.as_bytes());
            return Ok(());
        }
        if action == "colorbool" {
            let tty =
                match positional.get(1) {
                    Some(s) => color::terminal_for(status_bool(s).ok_or_else(|| {
                        format!("bad boolean config value '{s}' for 'command line'")
                    })?),
                    None => color::terminal(),
                };
            let value = cfg
                .get(section, sub, name)
                .or_else(|| match positional[0] {
                    "color.diff" => cfg.get("diff", None, "color"),
                    _ => None,
                })
                .or_else(|| cfg.get("color", None, "ui"))
                .unwrap_or("auto");
            let enabled = color::enabled(value, tty)?;
            if positional.len() == 2 {
                println!("{enabled}");
            } else if !enabled {
                return Err(Fail::Code(1, String::new()));
            }
            return Ok(());
        }
        let key_match =
            if regexp {
                let original = *positional.first().ok_or_else(bad)?;
                let mut pattern = original.to_owned();
                // Section and variable names are case-insensitive. Subsections
                // such as remote and branch names keep their original case.
                if let Some(dot) = pattern.find('.') {
                    pattern[..dot].make_ascii_lowercase();
                    let last = pattern.rfind('.').unwrap();
                    pattern[last..].make_ascii_lowercase();
                } else {
                    pattern.make_ascii_lowercase();
                }
                Some(regex::Regex::new(&pattern).map_err(|_| {
                    Fail::Code(6, format!("error: invalid key pattern: {original}"))
                })?)
            } else {
                None
            };
        let value = value.or_else(|| positional.get(1).copied());
        let mut invert = false;
        let value_match = if let Some(text) = value
            && !fixed
        {
            invert = text.starts_with('!');
            let text = text.strip_prefix('!').unwrap_or(text);
            Some(
                regex::Regex::new(text)
                    .map_err(|_| Fail::Code(6, format!("error: invalid pattern: {text}")))?,
            )
        } else {
            None
        };
        let mut out = String::new();
        let mut found = false;
        for (i, (s, ss, n, v)) in cfg.iter().enumerate() {
            if let Some(pattern) = &key_match {
                let key = match ss {
                    Some(sub) => format!("{s}.{sub}.{n}"),
                    None => format!("{s}.{n}"),
                };
                if !pattern.is_match(&key) {
                    continue;
                }
            } else if action != "list"
                && !(s.eq_ignore_ascii_case(section) && ss == sub && n.eq_ignore_ascii_case(name))
            {
                continue;
            }
            if (fixed && value.is_some_and(|expected| expected != v))
                || value_match
                    .as_ref()
                    .is_some_and(|r| r.is_match(v) == invert)
            {
                continue;
            }
            found = true;
            if action == "get" {
                out.clear();
            }
            if show_origin {
                out.push_str(&origin(
                    path.as_deref()
                        .or_else(|| origins.get(i).and_then(Option::as_deref)),
                    repo.as_ref(),
                    null,
                ));
                out.push(if null { '\0' } else { '\t' });
            }
            if action == "list" || names || show_names {
                out.push_str(s);
                out.push('.');
                if let Some(sub) = ss {
                    out.push_str(sub);
                    out.push('.');
                }
                out.push_str(n);
                if !names {
                    out.push(if null {
                        '\n'
                    } else if action == "list" {
                        '='
                    } else {
                        ' '
                    });
                }
            }
            if !names {
                out.push_str(if boolean {
                    match status_bool(v) {
                        Some(true) => "true",
                        Some(false) => "false",
                        None => {
                            return Err(
                                format!("bad boolean config value '{v}' for '{s}.{n}'").into()
                            );
                        }
                    }
                } else {
                    v
                });
            }
            out.push(if null { '\0' } else { '\n' });
        }
        if !found && let Some(value) = default {
            found = true;
            if boolean {
                out.push_str(if status_bool(value).ok_or("bad boolean default")? {
                    "true"
                } else {
                    "false"
                });
            } else {
                out.push_str(value);
            }
            out.push(if null { '\0' } else { '\n' });
        }
        emit(out.as_bytes());
        return if found || action == "list" {
            Ok(())
        } else {
            Err(Fail::Code(1, String::new()))
        };
    }
    let count = cfg.get_all(section, sub, name).len();
    if count > 1 && matches!(action, "set" | "unset") {
        return Err(Fail::Code(
            5,
            format!("warning: {} has multiple values", positional[0]),
        ));
    }
    match action {
        "set" | "replace-all" | "add" if positional.len() == 2 => {
            if action == "add" {
                cfg.add(section, sub, name, positional[1]);
            } else {
                cfg.set(section, sub, name, positional[1]);
            }
        }
        "unset" | "unset-all" if positional.len() == 1 => {
            if count == 0 {
                return Err(Fail::Code(5, String::new()));
            }
            cfg.unset(section, sub, name);
        }
        _ => return Err(bad()),
    }
    write(
        path.as_deref().ok_or_else(bad)?,
        &original,
        &cfg.edit_text(&original, positional[0])?,
    )
}

/// Save a group of related key changes, checking that another process has
/// not replaced the source in the meantime.
pub(super) fn save(repo: &Repository, before: &Config, after: &Config) -> CmdResult {
    let path = repo.common_dir().join("config");
    let original = read(&path)?;
    if Config::parse(&original)?.serialize() != before.serialize() {
        return Err("configuration changed during edit".into());
    }
    let mut seen = BTreeSet::new();
    let keys = before
        .iter()
        .chain(after.iter())
        .map(|(s, ss, n, _)| (s, ss, n))
        .filter(|key| seen.insert(*key));
    let mut updated = original.clone();
    for (s, ss, n) in keys {
        if before.get_all(s, ss, n) != after.get_all(s, ss, n) {
            let key = match ss {
                Some(ss) => format!("{s}.{ss}.{n}"),
                None => format!("{s}.{n}"),
            };
            updated = after.edit_text(&updated, &key)?;
        }
    }
    if original != updated {
        write(&path, &original, &updated)?;
    }
    Ok(())
}
