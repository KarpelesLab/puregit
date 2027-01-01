use super::*;

pub(super) fn cmd_tag(args: &[String]) -> CmdResult {
    const SYN: &str = "tag [-a] [-f] [-m <msg>] <tagname> [<commit>]\n   or: git tag -d <tagname>...\n   or: git tag -l [<pattern>...]";
    let mut annotate = false;
    let mut delete = false;
    let mut force = false;
    let mut list = false;
    let mut messages = Vec::new();
    let mut positional = Vec::new();
    let repo = open_here()?;
    let mut filter = ref_commands::Filter::default();
    let mut format = None;
    let mut i = 0;
    while i < args.len() {
        if filter.take(&repo, args, &mut i)? {
            list = true;
            i += 1;
            continue;
        }
        match args[i].as_str() {
            s if s.starts_with("--format=") => {
                format = Some(&s[9..]);
                list = true;
            }
            "-a" | "--annotate" => annotate = true,
            "-d" | "--delete" => delete = true,
            "-f" | "--force" => force = true,
            "-l" | "--list" => list = true,
            "-m" | "--message" => {
                i += 1;
                messages.push(args.get(i).ok_or_else(|| usage("tag", SYN))?.clone());
            }
            s if s.starts_with('-') => return Err(unknown_option("tag", s, SYN)),
            s => positional.push(s.to_string()),
        }
        i += 1;
    }
    if delete {
        let mut out = String::new();
        for name in &positional {
            let full = format!("refs/tags/{name}");
            let missing = |_| Fail::Code(1, format!("error: tag '{name}' not found."));
            let seen = repo.refs().lookup(&full).map_err(missing)?;
            let id = repo.refs().resolve(&full).map_err(missing)?;
            repo.refs().delete_if(&full, &Expected::Value(seen))?;
            out.push_str(&format!(
                "Deleted tag '{name}' (was {})\n",
                abbrev(&repo, &id)
            ));
        }
        emit(out.as_bytes());
        return Ok(());
    }
    if positional.is_empty() || list {
        let mut refs = repo
            .refs()
            .list()?
            .into_iter()
            .filter(|(name, _)| {
                name.strip_prefix("refs/tags/").is_some_and(|short| {
                    positional.is_empty()
                        || positional.iter().any(|p| {
                            puregit::ignore::glob_seg(p.as_bytes(), short.as_bytes(), false)
                        })
                })
            })
            .collect::<Vec<_>>();
        filter.apply(&repo, &mut refs)?;
        let mut out = Vec::new();
        for (name, id) in refs {
            if let Some(format) = format {
                out.extend(ref_commands::format_ref(&repo, &name, id, format)?);
            } else {
                out.extend_from_slice(&name.as_bytes()[10..]);
            }
            out.push(b'\n');
        }
        emit(&out);
        return Ok(());
    }
    if positional.len() > 2 {
        return Err(usage("tag", SYN));
    }
    let name = &positional[0];
    let full = format!("refs/tags/{name}");
    if !puregit::refs::is_valid_ref_name(&full) {
        return Err(format!("'{name}' is not a valid tag name.").into());
    }
    // Someone else's tag is not to be replaced, even one made meanwhile.
    let expected = match repo.refs().lookup(&full) {
        Ok(_) if !force => return Err(format!("tag '{name}' already exists").into()),
        Ok(seen) => Expected::Value(seen),
        Err(_) if force => Expected::Any,
        Err(_) => Expected::Missing,
    };
    let target = match positional.get(1) {
        Some(rev) => resolve_object(&repo, rev)?,
        None => repo
            .head_id()
            .map_err(|_| Fail::Fatal("Failed to resolve 'HEAD' as a valid ref.".into()))?,
    };
    let id = if annotate || !messages.is_empty() {
        if messages.is_empty() {
            return Err("puregit tag -a requires -m <message>".into());
        }
        let (ty, _) = read_raw(&repo, &target)?;
        let tag = Tag {
            object: target,
            object_type: ty,
            name: name.as_bytes().to_vec(),
            tagger: Some(ident(&repo, "COMMITTER")?),
            message: clean_message(&messages),
        };
        repo.write_object(ObjectType::Tag, &tag.serialize())?
    } else {
        target
    };
    repo.refs()
        .update_if(&full, &Reference::Direct(id), &expected)?;
    Ok(())
}
