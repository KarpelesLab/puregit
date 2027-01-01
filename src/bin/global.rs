//! Git options preceding the command. Apply them once at process startup
//! so the CLI, library and any child processes see the same environment.
use super::*;

pub(super) fn parse(args: &mut Vec<Vec<u8>>) -> CmdResult {
    let mut i = 0;
    let mut settings = Vec::new();
    while let Some(arg) = args.get(i) {
        let mut next = || {
            i += 1;
            args.get(i).map(Vec::as_slice).ok_or_else(|| {
                Fail::Usage(format!("error: option '{}' requires a value", lossy(arg)))
            })
        };
        match arg.as_slice() {
            b"--no-lazy-fetch" => set("GIT_NO_LAZY_FETCH", "1"),
            b"--no-replace-objects" => NO_REPLACE.set(true),
            b"--no-pager" | b"-P" => PAGINATE.set(Some(false)),
            b"--paginate" | b"-p" => PAGINATE.set(Some(true)),
            b"-C" => {
                let dir = next()?;
                if !dir.is_empty() {
                    oscall::fs::set_current_dir(os_path(dir).as_path())
                        .map_err(|e| format!("cannot change to '{}': {e}", lossy(dir)))?;
                }
            }
            b"-c" => settings.push((next()?, false)),
            b"--config-env" => settings.push((next()?, true)),
            b"--bare" => set("GIT_DIR", std::env::current_dir()?),
            _ if arg.starts_with(b"--config-env=") => settings.push((&arg[13..], true)),
            _ => {
                let mut found = false;
                for (flag, variable) in [("--git-dir", "GIT_DIR"), ("--work-tree", "GIT_WORK_TREE")]
                {
                    let value = if arg == flag.as_bytes() {
                        next()?
                    } else if let Some(value) = arg
                        .strip_prefix(flag.as_bytes())
                        .and_then(|v| v.strip_prefix(b"="))
                    {
                        value
                    } else {
                        continue;
                    };
                    set(variable, os_path(value));
                    found = true;
                    break;
                }
                if !found {
                    break;
                }
            }
        }
        i += 1;
    }
    if !settings.is_empty() {
        let mut count = std::env::var("GIT_CONFIG_COUNT")
            .unwrap_or_else(|_| "0".into())
            .parse::<u32>()
            .map_err(|_| "bogus count in GIT_CONFIG_COUNT")?;
        for (spec, env) in settings {
            let spec = std::str::from_utf8(spec).map_err(|_| "configuration is not UTF-8")?;
            let (key, value) = spec.split_once('=').unwrap_or((spec, "true"));
            puregit::config::Config::split_key(key)?;
            let value = if env {
                if !spec.contains('=') || value.is_empty() {
                    return Err("invalid config-env format".into());
                }
                std::env::var(value).map_err(|_| {
                    format!("missing environment variable '{value}' for configuration '{key}'")
                })?
            } else {
                value.to_owned()
            };
            set(&format!("GIT_CONFIG_KEY_{count}"), key);
            set(&format!("GIT_CONFIG_VALUE_{count}"), value);
            count = count
                .checked_add(1)
                .ok_or("too many configuration entries")?;
        }
        set("GIT_CONFIG_COUNT", count.to_string());
    }
    args.drain(..i);
    Ok(())
}

fn set(name: &str, value: impl AsRef<std::ffi::OsStr>) {
    // SAFETY: called only at the beginning of main, before starting any
    // threads or invoking code that can start threads.
    unsafe {
        std::env::set_var(name, value);
    }
}

thread_local! {
    static PAGINATE: std::cell::Cell<Option<bool>> = const {std::cell::Cell::new(None)};
}

use std::ffi::OsString;

pub(super) fn environment(vars: BTreeMap<OsString, OsString>) -> Vec<OsString> {
    vars.into_iter()
        .map(|(mut key, value)| {
            key.push("=");
            key.push(value);
            key
        })
        .collect()
}

pub(super) fn program(repo: Option<&Repository>, name: &str) -> Result<PathBuf, Fail> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let program = oscall::process::find_program_vec(name, path.as_os_str())
        .map_err(|_| format!("cannot run {name}: No such file or directory"))?;
    let path = discovery::real_path(os_path(&program))?;
    if let Some(root) = repo.and_then(Repository::work_tree)
        && path.starts_with(discovery::real_path(root)?)
    {
        return Err(format!("refusing to run '{name}' from the work tree").into());
    }
    Ok(path)
}

pub(super) fn wait(child: &mut oscall::process::Child) -> Result<ExitCode, Fail> {
    loop {
        match child.wait() {
            Err(e) if e.kind() == oscall::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string().into()),
            Ok(status) => return Ok(ExitCode::from(status.code().unwrap_or(1) as u8)),
        }
    }
}

/// Connect another invocation of this executable to the pager. This keeps
/// Rust's standard output handle intact and propagates the command's status.
pub(super) fn page(raw: &[Vec<u8>]) -> Result<Option<ExitCode>, Fail> {
    use oscall::{
        AsHandle,
        process::{Command, Stdio},
    };
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal()
        || PAGINATE.get() == Some(false)
        || std::env::var_os("GIT_PAGER_IN_USE").is_some()
    {
        return Ok(None);
    }
    let Some(cmd) = raw.first().and_then(|v| std::str::from_utf8(v).ok()) else {
        return Ok(None);
    };
    if cmd.starts_with('-') || !SUBCOMMANDS.contains(&cmd) {
        return Ok(None);
    }
    let repo = open_optional()?;
    let cfg = match &repo {
        Some(repo) => repo.effective_config()?,
        None => puregit::config::Config::of_user()?,
    };
    let by_command = cfg.get("pager", None, cmd);
    let default = matches!(
        cmd,
        "log"
            | "show"
            | "diff"
            | "blame"
            | "annotate"
            | "shortlog"
            | "reflog"
            | "range-diff"
            | "grep"
            | "cherry"
    );
    let enabled = PAGINATE
        .get()
        .or_else(|| by_command.map(|s| status_bool(s).unwrap_or(true)))
        .unwrap_or(default);
    if !enabled {
        return Ok(None);
    }
    let pager = std::env::var("GIT_PAGER")
        .ok()
        .or_else(|| {
            by_command
                .filter(|s| status_bool(s).is_none())
                .map(str::to_owned)
        })
        .or_else(|| cfg.get("core", None, "pager").map(str::to_owned))
        .or_else(|| std::env::var("PAGER").ok())
        .unwrap_or_else(|| "less".into());
    if matches!(pager.as_str(), "" | "cat") {
        return Ok(None);
    }
    let words = editor::words(&pager)?;
    let Some((name, options)) = words.split_first() else {
        return Ok(None);
    };
    let exe = match program(repo.as_ref(), name) {
        Ok(path) => path,
        Err(_) if name == "less" => return Ok(None),
        Err(e) => return Err(e),
    };
    let me = std::env::current_exe()?;
    let mut vars: BTreeMap<_, _> = std::env::vars_os().collect();
    vars.insert("GIT_PAGER_IN_USE".into(), "true".into());
    let command_env = environment(vars.clone());
    vars.entry("LESS".into()).or_insert_with(|| "FRX".into());
    vars.entry("LV".into()).or_insert_with(|| "-c".into());
    let pager_env = environment(vars);
    let (read, write) = oscall::io::pipe().map_err(|e| e.to_string())?;
    let mut pager = Command::new(exe.as_path())
        .args(options)
        .env(&pager_env)
        .stdin(Stdio::Handle(read.as_handle()))
        .spawn()
        .map_err(|e| format!("cannot start pager: {e}"))?;
    drop(read);
    let mut args: Vec<OsString> = vec!["--no-pager".into()];
    if NO_REPLACE.get() {
        args.push("--no-replace-objects".into());
    }
    args.extend(raw.iter().map(|v| os_path(v).into_os_string()));
    let command = Command::new(me.as_path())
        .args(&args)
        .env(&command_env)
        .stdout(Stdio::Handle(write.as_handle()))
        .spawn();
    drop(write);
    let result = command
        .map_err(|e| Fail::from(e.to_string()))
        .and_then(|mut child| wait(&mut child));
    let _ = wait(&mut pager)?;
    result.map(Some)
}
