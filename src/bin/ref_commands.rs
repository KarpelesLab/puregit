//! Reference plumbing and ref formatting for scripts.
use super::*;
use puregit::refs::is_valid_ref_name;

fn unqualified(name: &str) -> &str {
    name.strip_prefix("main-worktree/")
        .or_else(|| {
            name.strip_prefix("worktrees/")?
                .split_once('/')
                .map(|(_, key)| key)
        })
        .unwrap_or(name)
}

fn valid_update(repo: &Repository, name: &str) -> bool {
    valid_ref(name)
        || (repo.refs().is_reftable() && is_valid_ref_name(name) && valid_ref(unqualified(name)))
}

fn valid_ref(name: &str) -> bool {
    (name.starts_with("refs/")
        || name == "HEAD"
        || matches!(
            name,
            "ORIG_HEAD"
                | "CHERRY_PICK_HEAD"
                | "REVERT_HEAD"
                | "MERGE_HEAD"
                | "BISECT_HEAD"
                | "AUTO_MERGE"
        ))
        && is_valid_ref_name(name)
}

pub(super) fn check_format(args: &[String]) -> CmdResult {
    let mut normalize = false;
    let mut branch = false;
    let mut one = false;
    let mut pattern = false;
    let mut name = None;
    let bad = || {
        usage(
            "check-ref-format",
            "[--normalize] [--allow-onelevel] [--refspec-pattern] <refname>",
        )
    };
    for arg in args {
        match arg.as_str() {
            "--branch" => branch = true,
            "--normalize" | "--print" => normalize = true,
            "--allow-onelevel" => one = true,
            "--no-allow-onelevel" => one = false,
            "--refspec-pattern" => pattern = true,
            s if name.is_none() && (branch || !s.starts_with('-')) => name = Some(s),
            _ => return Err(bad()),
        }
    }
    let name = name.ok_or_else(bad)?;
    if branch {
        if name == "HEAD"
            || name.starts_with('-')
            || !is_valid_ref_name(&format!("refs/heads/{name}"))
        {
            return Err(format!("'{name}' is not a valid branch name").into());
        }
        println!("{name}");
        return Ok(());
    }
    let mut normalized = name.to_string();
    if normalize {
        normalized = name
            .split('/')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        if name.ends_with('/') {
            normalized.push('/');
        }
    }
    let checked = if pattern {
        normalized.replacen('*', "x", 1)
    } else {
        normalized.clone()
    };
    if (!one && !checked.contains('/')) || !is_valid_ref_name(&checked) {
        return Err(Fail::Code(1, String::new()));
    }
    if normalize {
        println!("{normalized}");
    }
    Ok(())
}

pub(super) fn symbolic(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let (mut quiet, mut short, mut delete, mut follow) = (false, false, false, true);
    let mut reason = None;
    let mut values = Vec::new();
    let mut args = args.iter();
    let bad = || {
        usage(
            "symbolic-ref",
            "[-q] [--short] [--no-recurse] [-m <reason>] <name> [<ref>]",
        )
    };
    while let Some(s) = args.next() {
        match s.as_str() {
            "-q" | "--quiet" => quiet = true,
            "--short" => short = true,
            "--no-recurse" => follow = false,
            "--recurse" => follow = true,
            "-d" | "--delete" => delete = true,
            "-m" => reason = Some(args.next().ok_or_else(bad)?),
            s if s.starts_with('-') => return Err(bad()),
            s => values.push(s),
        }
    }
    let name = *values.first().ok_or_else(bad)?;
    if !valid_ref(name) {
        return Err(format!("invalid ref: {name}").into());
    }
    let value = repo.refs().lookup(name);
    if values.len() == 2 && !delete {
        let target = values[1];
        if !target.starts_with("refs/") || !is_valid_ref_name(target) {
            return Err(format!("Refusing to point {name} outside of refs/").into());
        }
        if name == target || repo.refs().follow(target)? == name {
            return Err("refusing to create a symbolic ref cycle".into());
        }
        let old = repo.refs().resolve(name).ok();
        let expected = match value {
            Ok(v) => Expected::Value(v),
            Err(puregit::Error::NotFound(_)) => Expected::Missing,
            Err(e) => return Err(e.into()),
        };
        repo.refs()
            .update_if(name, &Reference::Symbolic(target.to_owned()), &expected)?;
        if let Some(reason) = reason
            && let Ok(id) = repo.refs().resolve(name)
        {
            repo.write_reflog(
                name,
                &old.unwrap_or_else(|| ObjectId::zero(repo.algo())),
                &id,
                &reason.replace(['\r', '\n'], " "),
            );
        }
        return Ok(());
    }
    if values.len() != 1 {
        return Err(bad());
    }
    let Ok(Reference::Symbolic(target)) = value else {
        if quiet {
            return Err(Fail::Code(1, String::new()));
        }
        return Err(format!("ref {name} is not a symbolic ref").into());
    };
    if delete {
        if name == "HEAD" {
            return Err("deleting 'HEAD' is not allowed".into());
        }
        repo.refs()
            .delete_if(name, &Expected::Value(Reference::Symbolic(target)))?;
    } else {
        let target = if follow {
            repo.refs().follow(name)?
        } else {
            target
        };
        println!("{}", if short { shorten_ref(&target) } else { target });
    }
    Ok(())
}

use puregit::refs::{RefChange, RefEdit};

pub(super) fn update(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let (mut delete, mut deref, mut create_log) = (false, true, false);
    let (mut stdin, mut nul) = (false, false);
    let mut reason = "";
    let mut values = Vec::new();
    let bad = || {
        usage(
            "update-ref",
            "[-m <reason>] [--no-deref] ([-d] <ref> <new-oid> [<old-oid>] | --stdin [-z])",
        )
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-d" => delete = true,
            "--no-deref" => deref = false,
            "--create-reflog" => create_log = true,
            "--stdin" => stdin = true,
            "-z" => nul = true,
            "-m" => reason = args.next().ok_or_else(bad)?,
            s if s.starts_with('-') => return Err(bad()),
            s => values.push(s),
        }
    }
    let reason = reason.replace(['\r', '\n'], " ");
    if stdin {
        if !values.is_empty() || delete {
            return Err(bad());
        }
        return update_stdin(&repo, deref, create_log, &reason, nul);
    }
    if nul || !(if delete { 1..=2 } else { 2..=3 }).contains(&values.len()) {
        return Err(bad());
    }
    let edit = parse_edit(
        &repo,
        if delete { "delete" } else { "update" },
        &values,
        deref,
    )?;
    let result = apply_edits(&repo, &[edit], None, create_log, &reason);
    if delete && let Err(Fail::Fatal(message)) = &result {
        return Err(Fail::Code(1, format!("error: {message}")));
    }
    result
}

fn parse_edit(
    repo: &Repository,
    verb: &str,
    values: &[&str],
    deref: bool,
) -> Result<RefEdit, Fail> {
    let oid = |s: &str| {
        if s.is_empty() {
            Ok(ObjectId::zero(repo.algo()))
        } else {
            resolve_rev(repo, s)
        }
    };
    let (input, change, old) = match (verb, values) {
        ("update", [input, new, old @ ..]) if old.len() <= 1 => {
            let id = oid(new)?;
            (
                *input,
                if id.is_zero() {
                    RefChange::Delete
                } else {
                    RefChange::Set(Reference::Direct(id))
                },
                old.first().copied(),
            )
        }
        ("create", [input, new]) => {
            let id = oid(new)?;
            if id.is_zero() {
                return Err("create requires a non-zero object".into());
            }
            (*input, RefChange::Set(Reference::Direct(id)), Some(""))
        }
        ("verify", [input, old @ ..]) if old.len() <= 1 => (
            *input,
            RefChange::Verify,
            Some(old.first().copied().unwrap_or("")),
        ),
        ("delete", [input, old @ ..]) if old.len() <= 1 => {
            (*input, RefChange::Delete, old.first().copied())
        }
        _ => return Err(format!("invalid {verb} arguments").into()),
    };
    if !valid_update(repo, input) {
        return Err(format!("invalid ref format: {input}").into());
    }
    let name = if deref {
        repo.refs().follow(input)?
    } else {
        input.into()
    };
    if !valid_update(repo, &name) {
        return Err("invalid symbolic target".into());
    }
    let expected = match old {
        Some(v) => {
            let expected = oid(v)?;
            if expected.is_zero() {
                if verb == "delete" {
                    return Err("delete: zero <old-oid>".into());
                }
                Expected::Missing
            } else if !deref && let Ok(value @ Reference::Symbolic(_)) = repo.refs().lookup(&name) {
                if repo.refs().resolve(&name)? != expected {
                    return Err("old value does not match".into());
                }
                Expected::Value(value)
            } else {
                Expected::from(expected)
            }
        }
        None => Expected::Any,
    };
    if let RefChange::Set(Reference::Direct(new)) = &change {
        if !repo.objects().contains(new) {
            return Err(format!("cannot update ref '{name}' to nonexistent object {new}").into());
        }
        if (unqualified(&name) == "HEAD" || unqualified(&name).starts_with("refs/heads/"))
            && !matches!(repo.objects().read_object(new)?, Object::Commit(_))
        {
            return Err(format!("cannot update branch '{name}' to a non-commit object").into());
        }
    }
    Ok(RefEdit {
        name,
        change,
        expected,
    })
}

fn apply_edits(
    repo: &Repository,
    edits: &[RefEdit],
    prepared: Option<puregit::refs::RefTransaction<'_, puregit::vfs::StdFs>>,
    create_log: bool,
    reason: &str,
) -> CmdResult {
    let tx = match prepared {
        Some(tx) => tx,
        None => repo.refs().prepare(edits)?,
    };
    let old: Vec<_> = edits
        .iter()
        .map(|e| repo.refs().resolve(&e.name).ok())
        .collect();
    tx.commit()?;
    for (edit, old) in edits.iter().zip(old) {
        let name = &edit.name;
        match edit.change {
            RefChange::Delete if !repo.refs().is_reftable() => {
                let root = if puregit::refs::is_per_worktree_ref(name) {
                    repo.git_dir()
                } else {
                    repo.common_dir()
                };
                if let Ok(dir) = WorkDir::open(root) {
                    let _ = dir.remove_file(format!("logs/{name}").as_bytes());
                }
            }
            RefChange::Set(Reference::Direct(new))
                if old != Some(new)
                    && (create_log
                        || repo.reflog_path(name).exists()
                        || (!repo.is_bare()
                            && (unqualified(name) == "HEAD"
                                || name.starts_with("refs/heads/")
                                || name.starts_with("refs/remotes/")))) =>
            {
                repo.write_reflog(
                    name,
                    &old.unwrap_or_else(|| ObjectId::zero(repo.algo())),
                    &new,
                    reason,
                )
            }
            _ => (),
        }
    }
    Ok(())
}

fn update_stdin(
    repo: &Repository,
    deref: bool,
    create_log: bool,
    reason: &str,
    nul: bool,
) -> CmdResult {
    use std::io::BufRead;
    let mut fields = std::io::stdin().lock().split(if nul { 0 } else { b'\n' });
    let mut edits = Vec::new();
    let mut prepared = None;
    let (mut explicit, mut closed, mut follow) = (false, false, deref);
    while let Some(record) = fields.next() {
        let line = String::from_utf8(record?).map_err(|_| "non-UTF-8 reference command")?;
        let (verb, rest) = line.split_once(' ').unwrap_or((&line, ""));
        if closed && verb != "start" {
            return Err("transaction is closed".into());
        }
        if prepared.is_some() && !matches!(verb, "commit" | "abort") {
            return Err("transaction is already prepared".into());
        }
        match line.as_str() {
            "start" => {
                if explicit && !closed {
                    return Err("cannot restart ongoing transaction".into());
                }
                explicit = true;
                closed = false;
            }
            "prepare" => prepared = Some(repo.refs().prepare(&edits)?),
            "commit" | "abort" => {
                if line == "commit" {
                    apply_edits(repo, &edits, prepared.take(), create_log, reason)?;
                }
                prepared = None;
                edits.clear();
                closed = true;
            }
            "option no-deref" => {
                follow = false;
                continue;
            }
            _ => {
                let mut extra = Vec::new();
                let mut values = Vec::new();
                if nul {
                    let count = match verb {
                        "update" => 2,
                        "create" | "verify" | "delete" => 1,
                        _ => return Err(format!("unknown command: {verb}").into()),
                    };
                    values.push(rest);
                    for _ in 0..count {
                        let raw = fields.next().ok_or("incomplete update-ref record")??;
                        extra.push(String::from_utf8(raw).map_err(|_| "invalid object name")?);
                    }
                    if verb != "create" && extra.last().is_some_and(String::is_empty) {
                        extra.pop();
                    }
                    values.extend(extra.iter().map(String::as_str));
                } else {
                    values.extend(rest.split(' ').map(|s| {
                        s.strip_prefix('"')
                            .and_then(|v| v.strip_suffix('"'))
                            .unwrap_or(s)
                    }));
                }
                edits.push(parse_edit(repo, verb, &values, follow)?);
                follow = deref;
                continue;
            }
        }
        println!("{verb}: ok");
        std::io::stdout().flush()?;
    }
    if !explicit && !closed {
        apply_edits(repo, &edits, prepared, create_log, reason)?;
    }
    Ok(())
}

pub(super) fn show(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let (mut head, mut heads, mut tags, mut deref, mut quiet, mut verify, mut hash) =
        (false, false, false, false, false, false, false);
    let mut length = None;
    let mut patterns = Vec::new();
    let bad = || {
        usage(
            "show-ref",
            "[--head] [--heads] [--tags] [--verify] [-d] [-s] [<pattern>...]",
        )
    };
    for arg in args {
        match arg.as_str() {
            "--head" => head = true,
            "--heads" | "--branches" => heads = true,
            "--tags" => tags = true,
            "--dereference" | "-d" => deref = true,
            "--verify" => verify = true,
            "--quiet" | "-q" => quiet = true,
            "--hash" | "-s" => hash = true,
            "--abbrev" => length = Some(7),
            s if s.starts_with("--hash=") || s.starts_with("--abbrev=") => {
                hash |= s.starts_with("--hash=");
                let (_, n) = s.split_once('=').unwrap();
                length = Some(
                    n.parse::<usize>()
                        .map_err(|_| bad())?
                        .clamp(4, repo.algo().hex_len()),
                );
            }
            "--" => (),
            s if s.starts_with('-') => return Err(bad()),
            s => patterns.push(s),
        }
    }
    let mut found = false;
    let mut print = |name: &str, id: ObjectId| -> CmdResult {
        found = true;
        if quiet {
            return Ok(());
        }
        let display =
            |oid: &ObjectId| length.map_or_else(|| oid.to_hex(), |n| abbrev_len(&repo, oid, n));
        if hash {
            println!("{}", display(&id));
        } else {
            println!("{} {name}", display(&id));
        }
        if deref
            && let Ok(tip) = peel_tags(&repo, id)
            && tip != id
        {
            println!("{} {name}^{{}}", display(&tip));
        }
        Ok(())
    };
    if verify {
        if patterns.is_empty() {
            return Err("no pattern given with --verify".into());
        }
        for name in patterns {
            let Some(id) = valid_ref(name)
                .then(|| repo.refs().resolve(name).ok())
                .flatten()
            else {
                return if quiet {
                    Err(Fail::Code(1, String::new()))
                } else {
                    Err(format!("'{name}' - not a valid ref").into())
                };
            };
            print(name, id)?;
        }
    } else {
        if head && let Ok(id) = repo.head_id() {
            print("HEAD", id)?;
        }
        for (name, id) in repo.refs().list()? {
            if (heads || tags)
                && !(heads && name.starts_with("refs/heads/")
                    || tags && name.starts_with("refs/tags/"))
            {
                continue;
            }
            if patterns.is_empty()
                || patterns.iter().any(|p| {
                    name.strip_suffix(p)
                        .is_some_and(|pre| pre.is_empty() || pre.ends_with('/'))
                })
            {
                print(&name, id)?;
            }
        }
    }
    if !found {
        return Err(Fail::Code(1, String::new()));
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Filter {
    pub sort: Vec<String>,
    contains: Vec<ObjectId>,
    lacks: Vec<ObjectId>,
    merged: Vec<ObjectId>,
    unmerged: Vec<ObjectId>,
    points: Vec<ObjectId>,
}

impl Filter {
    pub(super) fn take(
        &mut self,
        repo: &Repository,
        args: &[String],
        i: &mut usize,
    ) -> Result<bool, Fail> {
        let option = args[*i].as_str();
        let (name, attached) = option
            .split_once('=')
            .map_or((option, None), |(k, v)| (k, Some(v)));
        if !matches!(
            name,
            "--sort" | "--contains" | "--no-contains" | "--merged" | "--no-merged" | "--points-at"
        ) {
            return Ok(false);
        }
        let arg = if let Some(v) = attached {
            v
        } else if let Some(v) = args
            .get(*i + 1)
            .filter(|v| !v.starts_with('-') || name == "--sort")
        {
            *i += 1;
            v
        } else if matches!(name, "--points-at" | "--sort") {
            return Err(format!("option '{name}' requires a value").into());
        } else {
            "HEAD"
        };
        match name {
            "--sort" => self.sort.push(arg.to_owned()),
            "--points-at" => self.points.push(resolve_rev(repo, arg)?),
            "--contains" => self.contains.push(resolve_commit(repo, arg)?),
            "--no-contains" => self.lacks.push(resolve_commit(repo, arg)?),
            "--merged" => self.merged.push(resolve_commit(repo, arg)?),
            _ => self.unmerged.push(resolve_commit(repo, arg)?),
        }
        Ok(true)
    }

    pub(super) fn apply(
        &self,
        repo: &Repository,
        entries: &mut Vec<(String, ObjectId)>,
    ) -> CmdResult {
        if !self.points.is_empty()
            || !self.contains.is_empty()
            || !self.lacks.is_empty()
            || !self.merged.is_empty()
            || !self.unmerged.is_empty()
        {
            let mut kept = Vec::new();
            for (name, id) in entries.drain(..) {
                let target = peel_tags(repo, id).map_err(|_| format!("cannot peel '{name}'"))?;
                if !self.points.is_empty()
                    && !(self.points.contains(&id) || self.points.contains(&target))
                {
                    continue;
                }
                if (!self.contains.is_empty()
                    || !self.lacks.is_empty()
                    || !self.merged.is_empty()
                    || !self.unmerged.is_empty())
                    && !matches!(repo.read_object(&target)?, Object::Commit(_))
                {
                    continue;
                }
                let any = |tips: &[ObjectId], reverse: bool| -> Result<bool, Fail> {
                    for tip in tips {
                        let (a, b) = if reverse {
                            (&target, tip)
                        } else {
                            (tip, &target)
                        };
                        if puregit::walk::is_ancestor(repo.history(), a, b)? {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                };
                if (!self.contains.is_empty() && !any(&self.contains, false)?)
                    || any(&self.lacks, false)?
                    || (!self.merged.is_empty() && !any(&self.merged, true)?)
                    || any(&self.unmerged, true)?
                {
                    continue;
                }
                kept.push((name, id));
            }
            *entries = kept;
        }
        for field in &self.sort {
            let key = field.strip_prefix('-').unwrap_or(field);
            let desc = field.starts_with('-');
            let mut keyed = Vec::new();
            for (name, id) in entries.drain(..) {
                let value = if key.ends_with("date") {
                    let raw = atom(repo, &name, id, &format!("{key}:unix"))?;
                    format!("{:020}", raw.parse::<i64>().unwrap_or_default())
                } else if key == "objectsize" {
                    format!(
                        "{:020}",
                        atom(repo, &name, id, key)?
                            .parse::<usize>()
                            .unwrap_or_default()
                    )
                } else {
                    atom(repo, &name, id, key)?
                };
                keyed.push((value, (name, id)));
            }
            keyed.sort_by(|a, b| if desc { b.0.cmp(&a.0) } else { a.0.cmp(&b.0) });
            entries.extend(keyed.into_iter().map(|(_, entry)| entry));
        }
        Ok(())
    }
}

fn atom(repo: &Repository, name: &str, id: ObjectId, field: &str) -> Result<String, Fail> {
    let (field, option) = field.split_once(':').unwrap_or((field, ""));
    let short = |s: &str| {
        if option == "short" {
            shorten_ref(s)
        } else {
            s.to_owned()
        }
    };
    match field {
        "refname" => return Ok(short(name)),
        "symref" => {
            return Ok(match repo.refs().lookup(name)? {
                Reference::Symbolic(target) => short(&target),
                _ => String::new(),
            });
        }
        "HEAD" => {
            return Ok(if head_branch(repo).as_deref() == Some(name) {
                "*"
            } else {
                " "
            }
            .into());
        }
        "upstream" => {
            return Ok(upstream_ref(repo, name)
                .map(|s| short(&s))
                .unwrap_or_default());
        }
        _ => (),
    }
    let (field, id) = if let Some(field) = field.strip_prefix('*') {
        let Object::Tag(tag) = repo.read_object(&id)? else {
            return Ok(String::new());
        };
        (field, tag.object)
    } else {
        (field, id)
    };
    if field == "objectname" {
        if option == "short" {
            return Ok(abbrev(repo, &id));
        }
        if let Some(n) = option.strip_prefix("short=") {
            return Ok(abbrev_len(
                repo,
                &id,
                n.parse().map_err(|_| "invalid abbreviation length")?,
            ));
        }
        return Ok(id.to_hex());
    }
    let (ty, data) = read_raw(repo, &id)?;
    if field == "objecttype" {
        return Ok(ty.to_string());
    }
    if field == "objectsize" {
        return Ok(data.len().to_string());
    }
    let object = Object::parse(repo.algo(), ty, &data)?;
    let mut sig = None;
    let mut message = &[][..];
    match &object {
        Object::Commit(c) => {
            match field {
                "tree" => return Ok(c.tree.to_hex()),
                "parent" => {
                    return Ok(c
                        .parents
                        .iter()
                        .map(ObjectId::to_hex)
                        .collect::<Vec<_>>()
                        .join(" "));
                }
                "numparent" => return Ok(c.parents.len().to_string()),
                s if s.starts_with("author") => sig = Some(&c.author),
                s if s.starts_with("committer") || s.starts_with("creator") => {
                    sig = Some(&c.committer)
                }
                _ => (),
            }
            message = &c.message;
        }
        Object::Tag(t) => {
            match field {
                "tag" => return Ok(lossy(&t.name).to_string()),
                "object" => return Ok(t.object.to_hex()),
                "type" => return Ok(t.object_type.to_string()),
                s if s.starts_with("tagger") || s.starts_with("creator") => sig = t.tagger.as_ref(),
                _ => (),
            }
            message = &t.message;
        }
        _ => (),
    }
    if let Some(who) = sig {
        if field.ends_with("name") {
            return Ok(lossy(&who.name).to_string());
        }
        if field.ends_with("email") {
            return Ok(if option == "trim" {
                lossy(&who.email).to_string()
            } else {
                format!("<{}>", lossy(&who.email))
            });
        }
        if field.ends_with("date") {
            return Ok(match option {
                "unix" => who.time.to_string(),
                "iso" | "iso8601" => fmt_date_iso(who),
                "short" => fmt_date_iso(who)[..10].into(),
                _ => fmt_date(who),
            });
        }
        let mut line = Vec::new();
        who.write_to(&mut line);
        return Ok(lossy(&line).to_string());
    }
    match field {
        "subject" => Ok(subject_of(message)),
        "contents" if option == "subject" => Ok(subject_of(message)),
        "contents" => Ok(lossy(message).to_string()),
        "body" => Ok(lossy(message)
            .split_once("\n\n")
            .map_or(String::new(), |(_, s)| s.into())),
        "tree" | "parent" | "numparent" | "tag" | "object" | "type" => Ok(String::new()),
        s if ["author", "committer", "creator", "tagger"]
            .iter()
            .any(|prefix| s.starts_with(prefix)) =>
        {
            Ok(String::new())
        }
        _ => Err(format!("unknown field name: {field}").into()),
    }
}

pub(super) fn format_ref(
    repo: &Repository,
    name: &str,
    id: ObjectId,
    format: &str,
) -> Result<Vec<u8>, Fail> {
    let mut rest = format;
    let mut out = Vec::new();
    while let Some(at) = rest.find('%') {
        out.extend_from_slice(&rest.as_bytes()[..at]);
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('(') {
            let (field, next) = after.split_once(')').ok_or("malformed format string")?;
            out.extend_from_slice(atom(repo, name, id, field)?.as_bytes());
            rest = next;
        } else if let Some(after) = rest.strip_prefix('%') {
            out.push(b'%');
            rest = after;
        } else if let Some(byte) = rest.get(..2).and_then(|n| u8::from_str_radix(n, 16).ok()) {
            out.push(byte);
            rest = &rest[2..];
        } else {
            out.push(b'%');
        }
    }
    out.extend_from_slice(rest.as_bytes());
    Ok(out)
}

pub(super) fn each(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut filter = Filter::default();
    let mut patterns = Vec::new();
    let mut limit = usize::MAX;
    let mut format = "%(objectname) %(objecttype)\t%(refname)";
    let mut i = 0;
    while i < args.len() {
        if filter.take(&repo, args, &mut i)? {
            i += 1;
            continue;
        }
        let bad = || {
            usage(
                "for-each-ref",
                "[--format=<format>] [--sort=<field>] [<pattern>...]",
            )
        };
        let (key, v) = args[i]
            .split_once('=')
            .map_or((args[i].as_str(), None), |(k, v)| (k, Some(v)));
        let mut value = || {
            v.or_else(|| {
                i += 1;
                args.get(i).map(String::as_str)
            })
            .ok_or_else(bad)
        };
        match key {
            "--format" => format = value()?,
            "--count" => {
                limit = value()?.parse().map_err(|_| bad())?;
                if limit == 0 {
                    limit = usize::MAX;
                }
            }
            "--" => (),
            arg if arg.starts_with('-') => return Err(bad()),
            _ => patterns.push(&args[i]),
        }
        i += 1;
    }
    let mut refs = repo
        .refs()
        .list()?
        .into_iter()
        .filter(|(name, _)| {
            patterns.is_empty()
                || patterns.iter().any(|pattern| {
                    let pattern = pattern.trim_end_matches('/');
                    name.strip_prefix(pattern)
                        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
                        || puregit::ignore::glob_seg(pattern.as_bytes(), name.as_bytes(), false)
                })
        })
        .collect::<Vec<_>>();
    filter.apply(&repo, &mut refs)?;
    let mut out = Vec::new();
    for (name, id) in refs.into_iter().take(limit) {
        out.extend(format_ref(&repo, &name, id, format)?);
        out.push(b'\n');
    }
    emit(&out);
    Ok(())
}

pub(super) fn refs(args: &[String]) -> CmdResult {
    let bad = || {
        usage(
            "refs",
            "migrate --ref-format=<files|reftable> [--no-reflog] [--dry-run]\n       puregit refs exists <ref>\n       puregit refs list [<options>]\n       puregit refs optimize [--all] [--no-prune]",
        )
    };
    let Some((verb, rest)) = args.split_first() else {
        return Err(bad());
    };
    match verb.as_str() {
        "list" => return each(rest),
        "optimize" => return maintenance::pack_refs(rest),
        "exists" => {
            let [name] = rest else {
                return Err(bad());
            };
            let repo = open_here()?;
            let missing = || Fail::Code(2, "error: reference does not exist".into());
            if !is_valid_ref_name(name) {
                return Err(missing());
            }
            return match repo.refs().lookup(name) {
                Ok(_) => Ok(()),
                Err(puregit::Error::NotFound(_)) => Err(missing()),
                Err(e) => Err(Fail::Code(1, format!("error: {e}"))),
            };
        }
        "migrate" => (),
        _ => return Err(bad()),
    }
    let (mut dry, mut logs, mut tables) = (false, true, None);
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--dry-run" => dry = true,
            "--no-dry-run" => dry = false,
            "--no-reflog" => logs = false,
            "--reflog" => logs = true,
            item => {
                let format = if item == "--ref-format" {
                    it.next().ok_or_else(bad)?.as_str()
                } else {
                    item.strip_prefix("--ref-format=").ok_or_else(bad)?
                };
                tables = Some(match format {
                    "files" => false,
                    "reftable" => true,
                    _ => return Err(bad()),
                });
            }
        }
    }
    let repo = open_here()?;
    if let Some(path) = repo
        .migrate_refs(tables.ok_or_else(bad)?, logs, dry)
        .map_err(|e| Fail::Code(255, format!("error: {e}")))?
    {
        let cwd = std::env::current_dir()?;
        println!(
            "Finished dry-run migration of refs, the result can be found at '{}'",
            path.strip_prefix(cwd).unwrap_or(&path).display()
        );
    }
    Ok(())
}
