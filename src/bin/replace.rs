//! Replacement refs are edited against the real objects, even when the
//! replacement itself is a commit with a different set of parents.
use super::*;

const SYN: &str = "[-f] <object> <replacement> | --graft <commit> [<parent>...] | -d <object>... | -l [<pattern>]";
fn error(msg: impl std::fmt::Display) -> Fail {
    Fail::Code(255, format!("error: {msg}"))
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let mut repo = open_here()?;
    repo.disable_replacements();
    let mut mode = None;
    let mut force = false;
    let mut format = None;
    let mut names = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let op = match arg {
            "--" => {
                names.extend(args);
                break;
            }
            "-f" | "--force" => {
                force = true;
                continue;
            }
            "--format" => {
                format = Some(args.next().ok_or_else(|| usage("replace", SYN))?);
                continue;
            }
            v if v.starts_with("--format=") => {
                format = Some(&v[9..]);
                continue;
            }
            "-d" | "--delete" => "delete",
            "-l" | "--list" => "list",
            "-g" | "--graft" => "graft",
            v if v.starts_with('-') => return Err(unknown_option("replace", arg, SYN)),
            v => {
                names.push(v);
                continue;
            }
        };
        if mode.replace(op).is_some_and(|old| old != op) {
            return Err(usage("replace", SYN));
        }
    }
    let mode = mode.unwrap_or(if names.is_empty() { "list" } else { "replace" });
    if format.is_some() && mode != "list" {
        return Err(usage("replace", SYN));
    }
    let resolve_name = |s: &str| {
        resolve_rev(&repo, s).map_err(|_| error(format!("not a valid object name: '{s}'")))
    };
    let kind = |id: &ObjectId| {
        repo.objects()
            .read(id)
            .map(|(ty, _)| ty.as_str())
            .unwrap_or("unknown")
    };
    match mode {
        "list" if names.len() <= 1 && !force => {
            let pat = Pathspec::parse(b"", names.iter().map(|s| s.as_bytes()))
                .map_err(|_| usage("replace", SYN))?;
            let fmt = format.unwrap_or("short");
            if !matches!(fmt, "short" | "medium" | "long") {
                return Err(error(format!("invalid replace format '{fmt}'")));
            }
            for (name, target) in repo.refs().list()? {
                let Some(hex) = name.strip_prefix("refs/replace/") else {
                    continue;
                };
                if !pat.matches(hex.as_bytes()) {
                    continue;
                }
                match fmt {
                    "short" => println!("{hex}"),
                    "medium" => println!("{hex} -> {target}"),
                    _ => println!(
                        "{hex} ({}) -> {target} ({})",
                        kind(&ObjectId::from_hex(repo.algo(), hex)?),
                        kind(&target)
                    ),
                }
            }
            Ok(())
        }
        "delete" if !names.is_empty() && !force => {
            let mut failed = false;
            for name in names {
                let id = resolve_name(name)?;
                let reference = format!("refs/replace/{id}");
                if let Ok(old) = repo.refs().resolve(&reference) {
                    repo.refs().delete_if(&reference, &Expected::from(old))?;
                    println!("Deleted replace ref '{id}'");
                } else {
                    eprintln!("error: replace ref '{id}' not found");
                    failed = true;
                }
            }
            if failed {
                return Err(Fail::Code(1, String::new()));
            }
            Ok(())
        }
        "replace" if names.len() == 2 => {
            let id = resolve_name(names[0])?;
            let target = resolve_name(names[1])?;
            let (from, to) = (kind(&id), kind(&target));
            if !force && from != to {
                return Err(error(format!(
                    "Objects must be of the same type.\n'{}' points to a replaced object of type '{from}'\nwhile '{}' points to a replacement object of type '{to}'.",
                    names[0], names[1]
                )));
            }
            if to == "unknown" {
                return Err(error(format!("not a valid object name: '{}'", names[1])));
            }
            install(&repo, id, target, force)
        }
        "graft" if !names.is_empty() => {
            let id = resolve_commit(&repo, names[0])?;
            let Object::Commit(mut c) = repo.objects().read_object(&id)? else {
                return Err(error("expected a commit"));
            };
            c.parents = names[1..]
                .iter()
                .map(|p| resolve_commit(&repo, p))
                .collect::<Result<_, _>>()?;
            if c.extra_headers
                .split(|b| *b == b'\n')
                .any(|line| line.starts_with(b"mergetag "))
            {
                return Err(error("cannot graft a commit containing a mergetag"));
            }
            let target = repo.write_object(ObjectType::Commit, &c.signed_payload())?;
            if target == id {
                return Err(error(format!(
                    "new commit is the same as the old one: '{id}'"
                )));
            }
            install(&repo, id, target, force)
        }
        _ => Err(usage("replace", SYN)),
    }
}

fn install(repo: &Repository, id: ObjectId, target: ObjectId, force: bool) -> CmdResult {
    let name = format!("refs/replace/{id}");
    let expected = match repo.refs().resolve(&name) {
        Ok(old) if force => Expected::from(old),
        Ok(_) => return Err(error(format!("replace ref '{name}' already exists"))),
        Err(puregit::Error::NotFound(_)) => Expected::Missing,
        Err(e) => return Err(e.into()),
    };
    repo.refs()
        .update_if(&name, &Reference::Direct(target), &expected)?;
    Ok(())
}
