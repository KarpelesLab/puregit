//! Expand aliases before dispatch while retaining raw filename arguments.
use super::*;
use oscall::process::Command;
use std::ffi::OsString;

fn split(name: &str, value: &str) -> Result<Vec<Vec<u8>>, Fail> {
    let mut out = Vec::new();
    let mut word = Vec::new();
    let mut started = false;
    let mut quote = None;
    let mut input = value.bytes();
    while let Some(b) = input.next() {
        if quote.is_none() && b.is_ascii_whitespace() {
            if started {
                out.push(std::mem::take(&mut word));
                started = false;
            }
            continue;
        }
        started = true;
        if quote == Some(b) {
            quote = None;
        } else if quote.is_none() && matches!(b, b'\'' | b'"') {
            quote = Some(b);
        } else if b == b'\\' && quote != Some(b'\'') {
            word.push(
                input
                    .next()
                    .ok_or_else(|| format!("bad alias.{name} string: cmdline ends with \\"))?,
            );
        } else {
            word.push(b);
        }
    }
    if quote.is_some() {
        return Err(format!("bad alias.{name} string: unclosed quote").into());
    }
    if started || out.is_empty() {
        out.push(word);
    }
    Ok(out)
}

fn shell(repo: Option<&Repository>, script: &str, extra: &[Vec<u8>]) -> Result<ExitCode, Fail> {
    let shell = global::program(repo, "sh")?;
    let mut args: Vec<OsString> = vec!["-c".into()];
    args.push(if extra.is_empty() {
        script.into()
    } else {
        format!("{script} \"$@\"").into()
    });
    args.push(script.into());
    args.extend(extra.iter().map(|a| os_path(a).into_os_string()));
    let cwd = std::env::current_dir()?;
    let root = repo
        .map(|r| r.work_tree().unwrap_or(r.git_dir()))
        .unwrap_or(&cwd);
    let mut vars: BTreeMap<_, _> = std::env::vars_os().collect();
    if let Some(repo) = repo {
        vars.insert(
            "GIT_PREFIX".into(),
            os_path(&Cwd::of(repo)?.prefix).into_os_string(),
        );
        for (key, path) in [
            ("GIT_DIR", repo.git_dir()),
            ("GIT_WORK_TREE", root),
            ("GIT_COMMON_DIR", repo.common_dir()),
        ] {
            if vars.contains_key(std::ffi::OsStr::new(key)) {
                vars.insert(key.into(), path.into());
            }
        }
    }
    let env = global::environment(vars);
    let mut child = Command::new(shell.as_path())
        .args(&args)
        .env(&env)
        .current_dir(root)
        .spawn()
        .map_err(|e| format!("cannot run sh: {e}"))?;
    global::wait(&mut child)
}

pub(super) fn expand(raw: &mut Vec<Vec<u8>>) -> Result<Option<ExitCode>, Fail> {
    let mut stack = Vec::<String>::new();
    while let Some(first) = raw.first() {
        let Ok(name) = std::str::from_utf8(first) else {
            break;
        };
        if name.starts_with('-') || name == "help" || SUBCOMMANDS.contains(&name) {
            break;
        }
        let repo = open_optional()?;
        let config = match &repo {
            Some(r) => r.effective_config()?,
            None => puregit::config::Config::of_user()?,
        };
        let Some(value) = config.get("alias", None, name) else {
            if let Some(original) = stack.first() {
                return Err(Fail::Code(
                    1,
                    format!(
                        "expansion of alias '{original}' failed; '{name}' is not a git command"
                    ),
                ));
            }
            break;
        };
        if let Some(start) = stack.iter().position(|s| s == name) {
            let mut error = format!(
                "alias loop detected: expansion of '{}' does not terminate:",
                stack[0]
            );
            for (i, step) in stack.iter().enumerate() {
                let marker = if i == start {
                    " <=="
                } else if i + 1 == stack.len() {
                    " ==>"
                } else {
                    ""
                };
                error.push_str(&format!("\n  {step}{marker}"));
            }
            return Err(error.into());
        }
        if stack.len() >= 128 {
            return Err("too many nested aliases".into());
        }
        if let Some(script) = value.strip_prefix('!') {
            return shell(repo.as_ref(), script, &raw[1..]).map(Some);
        }
        let mut words = split(name, value)?;
        let mut i = 0;
        while let Some(word) = words.get(i) {
            match word.as_slice() {
                b"-c" | b"--config-env" => i += 2,
                b"--paginate" | b"-p" => i += 1,
                v if v.starts_with(b"--config-env=") => i += 1,
                b"-C"
                | b"--no-pager"
                | b"-P"
                | b"--no-replace-objects"
                | b"--bare"
                | b"--git-dir"
                | b"--work-tree" => return Err(environment_error(name)),
                v if v.starts_with(b"--git-dir=") || v.starts_with(b"--work-tree=") => {
                    return Err(environment_error(name));
                }
                _ => break,
            }
        }
        global::parse(&mut words)?;
        let next = words
            .first()
            .ok_or_else(|| format!("empty alias for {name}"))?;
        if next == first {
            return Err(format!("recursive alias: {name}").into());
        }
        stack.push(name.to_owned());
        raw.splice(..1, words);
    }
    Ok(None)
}

fn environment_error(name: &str) -> Fail {
    format!(
        "alias '{name}' changes environment variables.\nYou can use '!git' in the alias to do this"
    )
    .into()
}
