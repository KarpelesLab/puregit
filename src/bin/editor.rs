//! Launch a user-selected editor after repository ownership checks.
use super::*;
use oscall::process::{Command, find_program_vec};

/// Split a simple command line without expanding shell substitutions.
pub(super) fn words(text: &str) -> Result<Vec<String>, Fail> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if quote.is_none() && ch.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else if ch == '\\'
            && quote != Some('\'')
            && chars
                .peek()
                .is_some_and(|c| matches!(c, '"' | '\'' | ' ' | '!' | '\\'))
        {
            current.push(chars.next().unwrap());
        } else {
            current.push(ch);
        }
    }
    if quote.is_some() {
        return Err("unterminated quote in editor command".into());
    }
    if !current.is_empty() {
        words.push(current);
    }
    Ok(words)
}

pub(super) fn run(repo: Option<&Repository>, file: &Path) -> CmdResult {
    select(repo, file, false)
}

pub(super) fn sequence(repo: &Repository, file: &Path) -> CmdResult {
    select(Some(repo), file, true)
}

fn select(repo: Option<&Repository>, file: &Path, sequence: bool) -> CmdResult {
    use std::io::IsTerminal;
    let config = match repo {
        Some(repo) => repo.effective_config()?,
        None => puregit::config::Config::of_user()?,
    };
    let sequence_editor = if sequence {
        std::env::var("GIT_SEQUENCE_EDITOR")
            .ok()
            .or_else(|| config.get("sequence", None, "editor").map(str::to_owned))
    } else {
        None
    };
    let value = sequence_editor
        .or_else(|| std::env::var("GIT_EDITOR").ok())
        .or_else(|| config.get("core", None, "editor").map(str::to_owned))
        .or_else(|| std::env::var("VISUAL").ok())
        .or_else(|| std::env::var("EDITOR").ok())
        .or_else(|| std::io::stdin().is_terminal().then(|| "vi".to_string()))
        .ok_or("Terminal is dumb, but EDITOR unset")?;
    if value == ":" {
        return Ok(());
    }
    let words = words(&value)?;
    let (name, args) = words.split_first().ok_or("empty editor command")?;
    let search = std::env::var_os("PATH").unwrap_or_default();
    let program = find_program_vec(name.as_str(), search.as_os_str())
        .map_err(|_| format!("cannot run {name}: No such file or directory"))?;
    let path = os_path(&program).canonicalize()?;
    if let Some(root) = repo.and_then(Repository::work_tree)
        && path.starts_with(root.canonicalize()?)
    {
        return Err("refusing to run an editor from the work tree".into());
    }
    let mut argv: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
    argv.push(file.as_os_str());
    let mut child = Command::new(path.as_path())
        .args(&argv)
        .spawn()
        .map_err(|e| format!("cannot run {name}: {e}"))?;
    if !child.wait().map_err(|e| e.to_string())?.success() {
        return Err(Fail::Code(
            1,
            format!("error: there was a problem with the editor '{value}'"),
        ));
    }
    Ok(())
}
