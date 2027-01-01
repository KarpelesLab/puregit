//! Merge into the object database without changing the current checkout.
use super::*;
use puregit::diff::Favor;
use puregit::merge::MergeOptions;
use std::io::BufRead;

const SYN: &str = "[--write-tree] [<options>] <branch1> <branch2>\n   or: git merge-tree [--trivial-merge] <base-tree> <branch1> <branch2>";

#[derive(Default)]
struct Options {
    names: bool,
    zero: bool,
    quiet: bool,
    stdin: bool,
    unrelated: bool,
    messages: Option<bool>,
    favor: Option<Favor>,
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let mut opts = Options::default();
    let mut base = None;
    let mut trivial = None;
    let mut names = Vec::new();
    let mut rest = args.iter().map(String::as_str);
    let usage = || usage("merge-tree", SYN);
    while let Some(arg) = rest.next() {
        match arg {
            "--" => {
                names.extend(rest);
                break;
            }
            "--write-tree" => trivial = Some(false),
            "--trivial-merge" => trivial = Some(true),
            "--quiet" => opts.quiet = true,
            "--name-only" => opts.names = true,
            "-z" => opts.zero = true,
            "--allow-unrelated-histories" => opts.unrelated = true,
            "--messages" => opts.messages = Some(true),
            "--no-messages" => opts.messages = Some(false),
            "--stdin" => {
                opts.stdin = true;
                opts.zero = true;
            }
            "--merge-base" => base = Some(rest.next().ok_or_else(usage)?),
            s if s.starts_with("--merge-base=") => base = s.split_once('=').map(|(_, v)| v),
            s if s.starts_with("-X") || s.starts_with("--strategy-option") => {
                let v = s
                    .strip_prefix("-X")
                    .filter(|s| !s.is_empty())
                    .or_else(|| s.strip_prefix("--strategy-option="))
                    .or_else(|| rest.next())
                    .ok_or_else(usage)?;
                opts.favor = Some(match v {
                    "ours" => Favor::Ours,
                    "theirs" => Favor::Theirs,
                    _ => return Err(format!("unknown strategy option: -X{v}").into()),
                });
            }
            s if s.starts_with('-') => return Err(unknown_option("merge-tree", s, SYN)),
            name => names.push(name),
        }
    }
    let repo = open_here()?;
    if opts.stdin {
        if !names.is_empty() || trivial == Some(true) {
            return Err(usage());
        }
        for line in std::io::stdin().lock().lines() {
            let line = line?;
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            let (ancestor, ours, theirs) = match fields[..] {
                [ours, theirs] => (base, ours, theirs),
                [ancestor, "--", ours, theirs] => (Some(ancestor), ours, theirs),
                _ => return Err(format!("malformed input line: '{line}'.").into()),
            };
            merge(&repo, &opts, ancestor, ours, theirs)?;
        }
        return Ok(());
    }
    match names[..] {
        [original, ours, theirs] if trivial != Some(false) && base.is_none() => {
            legacy(&repo, original, ours, theirs)
        }
        [ours, theirs] if trivial != Some(true) => {
            if merge(&repo, &opts, base, ours, theirs)? {
                Ok(())
            } else {
                Err(Fail::Code(1, String::new()))
            }
        }
        _ => Err(usage()),
    }
}

fn merge(
    repo: &Repository,
    opts: &Options,
    base: Option<&str>,
    ours: &str,
    theirs: &str,
) -> Result<bool, Fail> {
    let mut settings = MergeOptions::new(theirs.as_bytes());
    settings.our_name = ours.as_bytes();
    settings.favor = opts.favor;
    let (bases, a, b) = if let Some(base) = base {
        settings.ancestor_name = Some(base.as_bytes());
        (
            vec![resolve_tree(repo, base)?],
            resolve_tree(repo, ours)?,
            resolve_tree(repo, theirs)?,
        )
    } else {
        let tip = |name: &str| {
            resolve_commit(repo, name).map_err(|_| {
                Fail::Code(
                    1,
                    format!("merge-tree: {name} - not something we can merge"),
                )
            })
        };
        let (a, b) = (tip(ours)?, tip(theirs)?);
        let bases = puregit::walk::merge_bases(repo.history(), &a, &b)?;
        if bases.is_empty() && !opts.unrelated {
            return Err("refusing to merge unrelated histories".into());
        }
        (
            bases,
            read_commit(repo, &a)?.tree,
            read_commit(repo, &b)?.tree,
        )
    };
    let merged = repo.merge_histories(&bases, &a, &b, &settings)?;
    let clean = merged.conflicts.is_empty();
    if opts.quiet {
        return Ok(clean);
    }
    let mut out = Vec::new();
    let end = if opts.zero { 0 } else { b'\n' };
    if opts.stdin {
        out.extend_from_slice(if clean { b"1\0" } else { b"0\0" });
    }
    out.extend_from_slice(merged.tree.to_hex().as_bytes());
    out.push(end);
    for c in &merged.conflicts {
        let name = if opts.zero {
            c.path.clone()
        } else {
            quote_path_bytes(&c.path, true)
        };
        for (n, slot) in c.stages.iter().enumerate() {
            let Some((mode, id)) = slot else {
                continue;
            };
            if !opts.names {
                write!(out, "{:06o} {id} {}\t", mode_num(*mode), n + 1)?;
            }
            out.extend_from_slice(&name);
            out.push(end);
            if opts.names {
                break;
            }
        }
    }
    if opts.messages.unwrap_or(!clean) {
        out.push(end);
        for (line, path) in merged.messages.iter().zip(&merged.message_paths) {
            if opts.zero {
                out.extend_from_slice(b"1\0");
                out.extend_from_slice(path);
                out.push(0);
                let kind: &[u8] = if line.starts_with(b"Auto-merging ") {
                    b"Auto-merging"
                } else if line.starts_with(b"CONFLICT (content)")
                    || line.starts_with(b"CONFLICT (add/add)")
                {
                    b"CONFLICT (contents)"
                } else if line.starts_with(b"warning: Cannot merge binary files") {
                    b"CONFLICT (binary)"
                } else {
                    line.split(|&b| b == b':').next().unwrap_or_default()
                };
                out.extend_from_slice(kind);
                out.push(0);
            }
            out.extend_from_slice(line);
            out.push(b'\n');
            if opts.zero {
                out.push(0);
            }
        }
    }
    if opts.stdin {
        out.push(0);
    }
    emit(&out);
    Ok(clean)
}

/// The original three-tree command reports changes from the remote
/// relative to the local tree. It neither detects renames nor writes objects.
fn legacy(repo: &Repository, base: &str, ours: &str, theirs: &str) -> CmdResult {
    use puregit::diff::{Algorithm, HunkOptions, Merge3Options, hunks, merge3_with};
    let tree = |spec| {
        Ok::<_, Fail>(puregit::walk::flatten_tree(
            repo.history(),
            &resolve_tree(repo, spec)?,
        )?)
    };
    let (base, ours, theirs) = (tree(base)?, tree(ours)?, tree(theirs)?);
    let paths: BTreeSet<_> = base.keys().chain(theirs.keys()).collect();
    let mut out = Vec::new();
    let mut opts = Merge3Options::new().with_labels(b".our", b".base", b".their");
    opts.algorithm = Algorithm::Myers;
    let hunk = HunkOptions::new()
        .with_headings(false)
        .with_indent_heuristic(false);
    for path in paths {
        let (a, b, c) = (
            base.get(path).copied(),
            ours.get(path).copied(),
            theirs.get(path).copied(),
        );
        if c == a || c == b {
            continue;
        }
        let kind = match (a, b, c) {
            (None, None, Some(_)) => "added in remote",
            (None, Some(_), Some(_)) => "added in both",
            (Some(_), None, Some(_)) => "removed in local",
            (Some(_), Some(_), None) => "removed in remote",
            _ if a == b => "merged",
            _ => "changed in both",
        };
        writeln!(out, "{kind}")?;
        let stages = if kind == "merged" {
            [("result", c), ("our", b), ("their", None)]
        } else {
            [("base", a), ("our", b), ("their", c)]
        };
        for (label, slot) in stages {
            if let Some((mode, id)) = slot {
                write!(out, "  {label:<6} {:06o} {id} ", mode_num(mode))?;
                out.extend_from_slice(path);
                out.push(b'\n');
            }
        }
        if b.is_none() && a.is_some() {
            continue;
        }
        let content = |e: Option<Entry>| side_content(repo, e.map(side_of));
        let old = content(b)?;
        let new = content(c)?;
        let result = if b.is_some() && c.is_some() && a != b {
            if is_binary(&old) || is_binary(&new) {
                continue;
            }
            merge3_with(&content(a)?, &old, &new, &opts).merged
        } else {
            new
        };
        out.extend(hunks(&old, &result, &hunk));
    }
    emit(&out);
    Ok(())
}
