use super::*;

/// Display or expire one or more reflogs.
pub(super) fn cmd_reflog(args: &[String]) -> CmdResult {
    if args.first().map(String::as_str) == Some("expire") {
        return cmd_reflog_expire(&args[1..]);
    }
    let args = if args.first().is_some_and(|s| s == "show") {
        &args[1..]
    } else {
        args
    };
    let refname = args.first().map(String::as_str).unwrap_or("HEAD");
    let repo = open_here()?;
    let full = if refname == "HEAD" {
        "HEAD".to_string()
    } else {
        dwim_ref_name(&repo, refname).unwrap_or_else(|| refname.to_string())
    };
    if !safe_ref_name(&full) {
        return Err(format!("invalid ref name '{refname}'").into());
    }
    let content = read_log(&repo, &full).unwrap_or_default();

    // Entries are appended oldest-first; git numbers them newest-first as @{0}.
    let lines: Vec<&str> = content.lines().collect();
    let mut out = String::new();
    for (i, line) in lines.iter().rev().enumerate() {
        let Some((meta, message)) = line.split_once('\t') else {
            continue;
        };
        let new = meta.split_whitespace().nth(1).unwrap_or("");
        let short = match ObjectId::from_hex(repo.algo(), new) {
            Ok(id) => abbrev(&repo, &id),
            Err(_) => new.to_string(),
        };
        out.push_str(&format!("{short} {refname}@{{{i}}}: {message}\n"));
    }
    emit(out.as_bytes());
    Ok(())
}

fn cmd_reflog_expire(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let (mut expire, mut unreachable) = (None, None);
    let (mut dry, mut all) = (false, false);
    let mut refs = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--all" => all = true,
            "-n" | "--dry-run" => dry = true,
            s if s.starts_with("--expire=") => expire = Some(&s[9..]),
            s if s.starts_with("--expire-unreachable=") => unreachable = Some(&s[21..]),
            s if s.starts_with('-') => {
                return Err(usage(
                    "reflog",
                    "expire [--all] [--expire=<time>] [<ref>...]",
                ));
            }
            "HEAD" => refs.push("HEAD".to_owned()),
            s => {
                refs.push(dwim_ref_name(&repo, s).ok_or_else(|| format!("invalid ref name '{s}'"))?)
            }
        }
    }
    if all || !refs.is_empty() {
        repo.expire_reflogs(if all { &[] } else { &refs }, expire, unreachable, dry)?;
    }
    Ok(())
}
