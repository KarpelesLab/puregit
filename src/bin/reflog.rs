use super::*;

/// `reflog [<ref>]` — print a ref's update log; `reflog expire [--expire=<secs>]
/// [<ref>]` — drop entries older than `<secs>` ago (default 90 days).
pub(super) fn cmd_reflog(args: &[String]) -> CmdResult {
    if args.first().map(String::as_str) == Some("expire") {
        return cmd_reflog_expire(&args[1..]);
    }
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

/// `reflog expire [--expire=<seconds>] [<ref>]` — drop entries in `logs/<ref>`
/// older than `<seconds>` ago (default 90 days), matching `git reflog expire`.
fn cmd_reflog_expire(args: &[String]) -> CmdResult {
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut seconds: i64 = 90 * 24 * 60 * 60; // 90 days
    let mut refname = "HEAD".to_string();
    for arg in args {
        if let Some(v) = arg.strip_prefix("--expire=") {
            seconds = v
                .parse()
                .map_err(|_| format!("reflog expire: bad --expire value {v:?}"))?;
        } else {
            refname = arg.clone();
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let repo = open_here()?;
    let removed = repo.reflog_expire(&refname, now - seconds)?;
    eprintln!(
        "reflog expire: dropped {removed} entr{}",
        if removed == 1 { "y" } else { "ies" }
    );
    Ok(())
}
