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
            b"--no-replace-objects" => NO_REPLACE.set(true),
            b"--no-pager" | b"-P" => (),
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
