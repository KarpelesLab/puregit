//! The notes porcelain, and cached presentation for log and show.
use super::*;
mod merge;
mod rewrite;
use puregit::notes::Notes;
use puregit::vfs::{StdFs, Vfs};
pub(super) use rewrite::after_rewrite;
use std::io::{BufRead, Read};

const SYN: &str = "[--ref=<ref>] [list|show|add|append|edit|copy|remove|prune|merge|get-ref] [<options>] [<object>]";
const DEFAULT: &str = "refs/notes/commits";

fn full(name: &str) -> String {
    if name.starts_with("refs/notes/") {
        name.to_owned()
    } else if name.starts_with("notes/") {
        format!("refs/{name}")
    } else {
        format!("refs/notes/{name}")
    }
}
fn default_name(repo: &Repository) -> Result<String, Fail> {
    let config = repo.effective_config()?;
    Ok(std::env::var("GIT_NOTES_REF").unwrap_or_else(|_| {
        config
            .get("core", None, "notesref")
            .unwrap_or(DEFAULT)
            .into()
    }))
}
fn error(s: impl AsRef<str>) -> Fail {
    Fail::Code(1, format!("error: {}", s.as_ref()))
}
fn missing(id: ObjectId) -> Fail {
    error(format!("no note found for object {id}."))
}

fn join(data: &mut Vec<u8>, extra: &[u8], separator: &[u8]) {
    if !data.is_empty() && !extra.is_empty() {
        if !data.ends_with(b"\n") {
            data.push(b'\n');
        }
        data.extend(separator);
    }
    data.extend(extra);
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let bad = || usage("notes", SYN);
    let repo = open_here()?;
    let mut name = default_name(&repo)?;
    let mut args = args.iter().map(String::as_str).peekable();
    while let Some(&arg) = args.peek() {
        if let Some(value) = arg.strip_prefix("--ref=") {
            name = full(value);
            args.next();
        } else if arg == "--ref" {
            args.next();
            name = full(args.next().ok_or_else(bad)?);
        } else {
            break;
        }
    }
    let action = args.next().unwrap_or("list");
    if action == "merge" {
        return merge::run(&repo, &name, args);
    }
    if action == "get-ref" {
        println!("{name}");
        return Ok(());
    }
    if action == "copy"
        && args
            .clone()
            .any(|a| a == "--for-rewrite" || a.starts_with("--for-rewrite="))
    {
        return rewrite::copy(&repo, args);
    }
    let mut notes = Notes::open(&repo, &name)?;
    let mut values = Vec::new();
    let mut objects = Vec::new();
    let mut separator = b"\n".to_vec();
    let (mut force, mut ignore, mut empty, mut dry, mut verbose, mut stdin, mut edit) =
        (false, false, false, false, false, false, false);
    while let Some(arg) = args.next() {
        let (key, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let content = matches!(action, "add" | "edit" | "append");
        let valid = match key {
            "-m" | "--message" | "-F" | "--file" | "-C" | "--reuse-message" | "-c"
            | "--reedit-message" | "--separator" | "--no-separator" | "--allow-empty" => content,
            "-f" | "--force" => matches!(action, "add" | "copy"),
            "--ignore-missing" => action == "remove",
            "-n" | "--dry-run" | "-v" | "--verbose" => action == "prune",
            "--stdin" => matches!(action, "copy" | "remove"),
            _ => true,
        };
        if !valid {
            return Err(unknown_option("notes", arg, SYN));
        }
        let mut value = || attached.or_else(|| args.next()).ok_or_else(bad);
        match key {
            "--" => {
                objects.extend(args.map(str::to_owned));
                break;
            }
            "-m" | "--message" => values.push(commit::clean_prepared(value()?.as_bytes(), false)),
            "-F" | "--file" => {
                let path = value()?;
                let mut bytes = Vec::new();
                if path == "-" {
                    std::io::stdin().read_to_end(&mut bytes)?;
                } else {
                    bundle::input(Path::new(path))?.read_to_end(&mut bytes)?;
                }
                values.push(commit::clean_prepared(&bytes, false));
            }
            "-C" | "--reuse-message" | "-c" | "--reedit-message" => {
                let id = resolve_object(&repo, value()?)?;
                values.push(repo.objects().read_typed(&id, ObjectType::Blob)?);
                edit |= matches!(key, "-c" | "--reedit-message");
            }
            "--separator" => {
                separator = value()?.as_bytes().to_vec();
                if !separator.ends_with(b"\n") {
                    separator.push(b'\n');
                }
            }
            "--no-separator" => separator.clear(),
            "-f" | "--force" => force = true,
            "--ignore-missing" => ignore = true,
            "--allow-empty" => empty = true,
            "-n" | "--dry-run" => dry = true,
            "-v" | "--verbose" => verbose = true,
            "--stdin" => stdin = true,
            _ if arg.starts_with('-') => return Err(unknown_option("notes", arg, SYN)),
            _ => objects.push(arg.to_owned()),
        }
    }
    if !objects.is_empty() && (action == "prune" || (stdin && action == "copy")) {
        return Err(bad());
    }
    let resolve = |s: &str| {
        resolve_object(&repo, s)
            .map_err(|_| error(format!("Failed to resolve '{s}' as a valid ref.")))
    };
    let target = || -> Result<ObjectId, Fail> {
        if objects.len() > 1 {
            return Err(bad());
        }
        resolve(objects.first().map_or("HEAD", String::as_str))
    };
    let mut removing = false;
    let mut edited = None;
    match action {
        "list" => {
            if objects.is_empty() {
                for (object, note) in notes.iter() {
                    println!("{note} {object}");
                }
            } else {
                let id = target()?;
                println!("{}", notes.get(&id).ok_or_else(|| missing(id))?);
            }
            return Ok(());
        }
        "show" => {
            let id = target()?;
            emit(&notes.read(&id)?.ok_or_else(|| missing(id))?);
            return Ok(());
        }
        "add" | "append" | "edit" => {
            let id = target()?;
            let old = notes.read(&id)?;
            if action == "add" && old.is_some() && !values.is_empty() {
                if !force {
                    return Err(error(format!(
                        "Cannot add notes. Found existing notes for object {id}. Use '-f' to overwrite existing notes"
                    )));
                }
                eprintln!("Overwriting existing notes for object {id}");
            }
            let mut data = Vec::new();
            let implicit = values.is_empty();
            for value in values {
                join(&mut data, &value, &separator);
            }
            if implicit || edit || action == "edit" {
                if implicit && action != "append" {
                    data = old.clone().unwrap_or_default();
                }
                let wd = WorkDir::open(repo.git_dir())?;
                let file = format!("NOTES_EDITMSG.{}", std::process::id());
                data.extend_from_slice(b"\n# Write a note for the selected object.\n");
                StdFs::new(repo.git_dir()).create_new(&file, &data)?;
                editor::run(Some(&repo), &repo.git_dir().join(&file))?;
                data = commit::clean_prepared(
                    &wd.read_file(file.as_bytes())?
                        .ok_or("missing notes message")?,
                    true,
                );
                edited = Some((wd, file));
            }
            if action == "append"
                && let Some(mut previous) = old
            {
                join(&mut previous, &data, &separator);
                data = previous;
            }
            if data.is_empty() && !empty {
                eprintln!("Removing note for object {id}");
                if !notes.remove(&id) {
                    if let Some((wd, file)) = edited {
                        wd.remove_file(file.as_bytes())?;
                    }
                    return Ok(());
                }
                removing = true;
            } else {
                notes.set(id, &data)?;
            }
        }
        "copy" => {
            let mut copies = Vec::new();
            if stdin {
                for line in std::io::stdin().lock().lines() {
                    let line = line?;
                    let mut pair = line.split_whitespace();
                    copies.push((
                        resolve(pair.next().ok_or_else(bad)?)?,
                        resolve(pair.next().ok_or_else(bad)?)?,
                    ));
                }
            } else {
                if objects.is_empty() || objects.len() > 2 {
                    return Err(bad());
                }
                copies.push((
                    resolve(&objects[0])?,
                    resolve(objects.get(1).map_or("HEAD", String::as_str))?,
                ));
            }
            if copies.is_empty() {
                return Ok(());
            }
            for (src, dst) in copies {
                if notes.get(&dst).is_some() && !force {
                    return Err(error(format!(
                        "Cannot copy notes. Found existing notes for object {dst}. Use '-f' to overwrite existing notes"
                    )));
                }
                let blob = notes.get(&src).ok_or_else(|| {
                    error(format!(
                        "Missing notes on source object {src}. Cannot copy."
                    ))
                })?;
                notes.combine(dst, Some(blob), puregit::notes::Combine::Overwrite)?;
            }
        }
        "remove" => {
            if stdin {
                for line in std::io::stdin().lock().lines() {
                    objects.push(line?);
                }
            } else if objects.is_empty() {
                objects.push("HEAD".into());
            }
            for object in objects {
                if notes.remove(&resolve(&object)?) {
                    eprintln!("Removing note for object {object}");
                    removing = true;
                } else if !ignore {
                    return Err(Fail::Code(1, format!("Object {object} has no note")));
                }
            }
            if !removing {
                return Ok(());
            }
        }
        "prune" => {
            let stale: Vec<_> = notes
                .iter()
                .filter(|(id, _)| !repo.objects().contains(id))
                .map(|(id, _)| id)
                .collect();
            if stale.is_empty() {
                return Ok(());
            }
            for id in stale {
                if verbose || dry {
                    println!("{id}");
                }
                notes.remove(&id);
            }
            if dry {
                return Ok(());
            }
            removing = true;
        }
        _ => return Err(bad()),
    }
    let verb = if removing { "removed" } else { "added" };
    let msg = format!("Notes {verb} by 'git notes {action}'\n");
    notes.commit(
        ident(&repo, "AUTHOR")?,
        ident(&repo, "COMMITTER")?,
        msg.into_bytes(),
    )?;
    if let Some((wd, file)) = edited {
        wd.remove_file(file.as_bytes())?;
    }
    Ok(())
}

/// Select and open each requested notes history just once per log walk.
#[derive(Default)]
pub(super) struct Selection {
    explicit: bool,
    enabled: Option<bool>,
    defaults: bool,
    extra: Vec<String>,
}

impl Selection {
    pub(super) fn take(&mut self, arg: &str) -> bool {
        match arg {
            "--notes" | "--show-notes" => {
                self.enabled = Some(true);
                self.defaults = true;
            }
            "--no-notes" | "--no-show-notes" => {
                self.enabled = Some(false);
                self.defaults = false;
                self.extra.clear();
            }
            _ => {
                if let Some(name) = arg
                    .strip_prefix("--notes=")
                    .or_else(|| arg.strip_prefix("--show-notes="))
                {
                    self.enabled = Some(true);
                    self.extra.push(full(name));
                } else {
                    self.explicit |= arg == "--oneline"
                        || arg.starts_with("--pretty=")
                        || arg.starts_with("--format=");
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn load<'r>(
        self,
        repo: &'r Repository,
        pretty: &Pretty,
    ) -> Result<Option<Vec<Notes<'r>>>, Fail> {
        let raw = matches!(pretty, Pretty::Format { template, .. } if template.contains("%N"));
        if !self.enabled.unwrap_or(!self.explicit || raw)
            || (matches!(pretty, Pretty::Format { .. }) && !raw)
        {
            return Ok(None);
        }
        let mut names = Vec::new();
        if self.defaults || self.enabled.is_none() {
            names.push(default_name(repo)?);
            if let Ok(display) = std::env::var("GIT_NOTES_DISPLAY_REF") {
                names.extend(
                    display
                        .split(':')
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            } else {
                names.extend(
                    repo.effective_config()?
                        .get_all("notes", None, "displayref")
                        .into_iter()
                        .map(str::to_owned),
                );
            }
        }
        names.extend(self.extra);
        let mut out = Vec::<Notes>::new();
        for name in names {
            let refs = if let Some(prefix) = name.strip_suffix('*') {
                repo.refs()
                    .list()?
                    .into_keys()
                    .filter(|s| s.starts_with(prefix) && s.starts_with("refs/notes/"))
                    .collect()
            } else {
                vec![name]
            };
            for name in refs {
                if !out.iter().any(|n| n.name() == name) {
                    out.push(Notes::open(repo, &name)?);
                }
            }
        }
        Ok(Some(out))
    }
}

pub(super) fn render(notes: &[Notes<'_>], id: &ObjectId, pretty: &Pretty) -> Result<Vec<u8>, Fail> {
    let mut out = Vec::new();
    let one_line = matches!(pretty, Pretty::Oneline | Pretty::FullOneline);
    for notes in notes {
        let Some(bytes) = notes.read(id)? else {
            continue;
        };
        if matches!(pretty, Pretty::Format { .. }) {
            out.extend(bytes);
            continue;
        }
        if !one_line || !out.is_empty() {
            out.push(b'\n');
        }
        if notes.name() == DEFAULT {
            out.extend(b"Notes:\n");
        } else {
            out.extend(
                format!(
                    "Notes ({}):\n",
                    notes.name().trim_start_matches("refs/notes/")
                )
                .bytes(),
            );
        }
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            out.extend(b"    ");
            out.extend(line);
        }
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    if one_line && !out.is_empty() {
        out.push(b'\n');
    }
    Ok(out)
}
