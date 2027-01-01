use super::*;

/// `commit-tree <tree> [-p <parent>]... [-m <msg>]` — create a commit object for
/// an existing tree and print its id, without touching `HEAD` or the index.
/// The message comes from `-m` (repeatable, joined by blank lines) or, if none
/// is given, from stdin.
pub(super) fn cmd_commit_tree(args: &[String]) -> CmdResult {
    use std::io::Read;
    const SYN: &str = "commit-tree <tree> [(-p <parent>)...] [(-m <message>)...]";

    let mut signing = signing::Request::Off;
    let mut tree_arg = None;
    let mut parents_spec = Vec::new();
    let mut messages = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--no-gpg-sign" => {
                signing = signing::Request::Off;
                i += 1;
            }
            s if s.starts_with("-S") || s == "--gpg-sign" || s.starts_with("--gpg-sign=") => {
                let key = s
                    .strip_prefix("-S")
                    .or_else(|| s.strip_prefix("--gpg-sign="))
                    .unwrap_or("");
                signing = signing::Request::Sign(key.into());
                i += 1;
            }
            "-p" => {
                let p = args.get(i + 1).ok_or_else(|| usage("commit-tree", SYN))?;
                parents_spec.push(p.clone());
                i += 2;
            }
            "-m" => {
                let m = args.get(i + 1).ok_or_else(|| usage("commit-tree", SYN))?;
                messages.push(m.clone());
                i += 2;
            }
            other => {
                if tree_arg.is_some() {
                    return Err(usage("commit-tree", SYN));
                }
                tree_arg = Some(other.to_string());
                i += 1;
            }
        }
    }
    let tree_arg = tree_arg.ok_or_else(|| usage("commit-tree", SYN))?;

    let repo = open_here()?;
    let tree = resolve_tree(&repo, &tree_arg)?;
    let mut parents = Vec::new();
    for p in &parents_spec {
        parents.push(resolve_commit(&repo, p)?);
    }

    let mut message = if messages.is_empty() {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("commit-tree: reading stdin: {e}"))?;
        buf
    } else {
        messages.join("\n\n")
    };
    if !message.ends_with('\n') {
        message.push('\n');
    }

    let mut commit = Commit {
        tree,
        parents,
        author: ident(&repo, "AUTHOR")?,
        committer: ident(&repo, "COMMITTER")?,
        extra_headers: Vec::new(),
        message: message.into_bytes(),
    };
    let cfg = repo.effective_config()?;
    if let Some(key) = signing.key(&cfg, "commit")? {
        let armor = signing::sign(&repo, &cfg, &key, &commit.committer, &commit.serialize())?;
        commit.append_signature(&armor);
    }
    let id = repo.write_object(ObjectType::Commit, &commit.serialize())?;
    println!("{id}");
    Ok(())
}
