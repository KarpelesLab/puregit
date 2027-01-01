//! Copy annotations across command-specific commit rewrites.
use super::*;
use puregit::notes::Combine;
use puregit::refs::{Expected, RefChange, RefEdit};

fn rewrite(
    repo: &Repository,
    command: &str,
    pairs: &[(ObjectId, ObjectId)],
    message: &[u8],
) -> CmdResult {
    let cfg = repo.effective_config()?;
    if pairs.is_empty() || cfg.get_bool("notes", Some("rewrite"), command) == Some(false) {
        return Ok(());
    }
    let env = std::env::var("GIT_NOTES_REWRITE_REF").ok();
    let patterns = match env.as_deref() {
        Some(list) => list.split(':').filter(|s| !s.is_empty()).collect(),
        None => cfg.get_all("notes", None, "rewriteref"),
    };
    if patterns.is_empty() {
        return Ok(());
    }
    let mode = std::env::var("GIT_NOTES_REWRITE_MODE").ok();
    let mode = mode
        .as_deref()
        .or_else(|| cfg.get("notes", None, "rewritemode"))
        .unwrap_or("concatenate");
    let strategy = match mode.to_ascii_lowercase().as_str() {
        "overwrite" => Combine::Overwrite,
        "ignore" => Combine::Ignore,
        "concatenate" => Combine::Concatenate,
        "cat_sort_uniq" => Combine::CatSortUniq,
        _ => return Err(error(format!("Bad notes.rewriteMode value: '{mode}'"))),
    };
    let mut names = BTreeSet::new();
    let mut refs = None;
    for pattern in patterns {
        if !pattern.starts_with("refs/notes/") {
            eprintln!("warning: refusing to rewrite notes in '{pattern}' (outside of refs/notes/)");
            continue;
        }
        if pattern.as_bytes().iter().any(|b| b"*?[".contains(b)) {
            if refs.is_none() {
                refs = Some(repo.refs().list()?);
            }
            names.extend(
                refs.as_ref()
                    .unwrap()
                    .keys()
                    .filter(|name| {
                        name.starts_with("refs/notes/")
                            && puregit::ignore::glob_seg(pattern.as_bytes(), name.as_bytes(), false)
                    })
                    .cloned(),
            );
        } else {
            names.insert(pattern.to_string());
        }
    }
    let mut edits = Vec::new();
    for name in names {
        let mut notes = Notes::open(repo, &name)?;
        let tip = notes.tip();
        let mut dirty = false;
        for &(old, new) in pairs {
            dirty |= notes.combine(new, notes.get(&old), strategy)?;
        }
        if dirty {
            let id = notes.write_commit(
                tip.into_iter().collect(),
                ident(repo, "AUTHOR")?,
                ident(repo, "COMMITTER")?,
                message.to_vec(),
            )?;
            edits.push(RefEdit {
                name,
                expected: tip.map_or(Expected::Missing, Expected::from),
                change: RefChange::Set(Reference::Direct(id)),
            });
        }
    }
    if !edits.is_empty() {
        repo.refs().prepare(&edits)?.commit()?;
    }
    Ok(())
}

const COPY: &[u8] = b"Notes added by 'git notes copy'\n";

pub(super) fn copy<'a>(repo: &Repository, mut args: impl Iterator<Item = &'a str>) -> CmdResult {
    let bad = || usage("notes", SYN);
    let mut operation = None;
    while let Some(arg) = args.next() {
        match arg {
            "--stdin" | "-f" | "--force" => (),
            "--for-rewrite" => operation = Some(args.next().ok_or_else(bad)?),
            s if s.starts_with("--for-rewrite=") => operation = Some(&s[14..]),
            _ => return Err(bad()),
        }
    }
    let mut pairs = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let mut parts = line.split_whitespace();
        let mut next = || resolve_object(repo, parts.next().ok_or_else(bad)?);
        pairs.push((next()?, next()?));
    }
    rewrite(repo, operation.ok_or_else(bad)?, &pairs, COPY)
}

/// Post-rewrite failures must not imply that the branch failed to move.
fn notify(repo: &Repository, command: &str, pairs: &[(ObjectId, ObjectId)]) -> CmdResult {
    let msg = if command == "amend" {
        b"Notes added by 'git commit --amend'\n".as_slice()
    } else {
        COPY
    };
    rewrite(repo, command, pairs, msg)
}

pub(crate) fn after_rewrite(repo: &Repository, command: &str, pairs: &[(ObjectId, ObjectId)]) {
    if let Err(e) = notify(repo, command, pairs) {
        let msg = match e {
            Fail::Fatal(s) | Fail::Code(_, s) | Fail::Usage(s) => s,
        };
        eprintln!("warning: could not rewrite notes: {msg}");
    }
    if let Ok(hooks) = hooks::Hooks::new(repo)
        && hooks.installed("post-rewrite").unwrap_or(false)
    {
        let input: String = pairs
            .iter()
            .map(|(old, new)| format!("{old} {new}\n"))
            .collect();
        hooks.notify("post-rewrite", &[command.as_ref()], Some(input.as_bytes()));
    }
}
