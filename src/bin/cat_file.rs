use super::*;

/// The `ls-tree`-style lines for a tree (used by `cat-file -p` and `ls-tree`).
fn tree_lines(tree: &Tree) -> String {
    let mut s = String::new();
    for e in &tree.entries {
        s.push_str(&format!(
            "{:06o} {} {}\t{}\n",
            mode_num(e.mode),
            mode_kind(e.mode),
            e.id,
            quote_path(&e.name)
        ));
    }
    s
}

pub(super) fn cmd_cat_file(args: &[String]) -> CmdResult {
    const SYN: &str = "cat-file <type> <object>\n   or: git cat-file (-e | -p) <object>\n   or: git cat-file (-t | -s) <object>\n   or: git cat-file (--batch | --batch-check) [--batch-all-objects]";
    let mut flag: Option<&str> = None;
    let mut batch: Option<(bool, Option<String>)> = None;
    let mut positional = Vec::new();
    let mut path = None;
    for a in args {
        match a.as_str() {
            s if s.starts_with("--path=") => path = Some(&s[7..]),
            "-t" | "-s" | "-p" | "-e" | "--filters" | "--textconv" => flag = Some(a.as_str()),
            "--batch" => batch = Some((true, None)),
            "--batch-check" => batch = Some((false, None)),
            s if s.starts_with("--batch=") => batch = Some((true, Some(s[8..].to_string()))),
            s if s.starts_with("--batch-check=") => {
                batch = Some((false, Some(s["--batch-check=".len()..].to_string())))
            }
            s if s.starts_with('-') => return Err(unknown_option("cat-file", s, SYN)),
            s => positional.push(s),
        }
    }
    if path.is_some() && !matches!(flag, Some("--filters" | "--textconv")) {
        return Err(usage("cat-file", SYN));
    }
    if let Some((contents, fmt)) = batch {
        if !positional.is_empty() || flag.is_some() {
            return Err(usage("cat-file", SYN));
        }
        return cat_file_batch(contents, fmt.as_deref());
    }
    let (flag, spec) = match (flag, positional.as_slice()) {
        (Some(f), [spec]) => (f, *spec),
        (None, [ty, spec]) => (*ty, *spec),
        _ => return Err(usage("cat-file", SYN)),
    };
    let repo = open_here()?;
    if flag == "-e" {
        return match resolve(&repo, spec) {
            Ok(id) if repo.objects().contains(&id) || repo.history().contains(&id) => Ok(()),
            Ok(_) => Err(Fail::Code(1, String::new())),
            Err(e) => Err(Fail::Fatal(e.object_message(spec))),
        };
    }
    let id = resolve_object(&repo, spec)?;
    let (ty, payload) = read_raw(&repo, &id)?;
    match flag {
        "--filters" | "--textconv" => {
            let path = path
                .or_else(|| spec.split_once(':').map(|(_, path)| path))
                .filter(|path| !path.is_empty())
                .ok_or("git cat-file --filters requires <object>:<path>")?;
            if ty == ObjectType::Blob && flag == "--textconv" {
                emit(&diff_driver::textconv(&repo, path.as_bytes(), payload)?);
            } else if ty == ObjectType::Blob {
                emit(&repo.convert_to_work_tree(path.as_bytes(), payload)?);
            } else {
                emit(&payload);
            }
        }
        "-t" => println!("{ty}"),
        "-s" => println!("{}", payload.len()),
        "-p" => match ty {
            ObjectType::Tree => emit(tree_lines(&Tree::parse(repo.algo(), &payload)?).as_bytes()),
            _ => emit(&payload),
        },
        want => {
            let want_ty = ObjectType::from_str(want)
                .map_err(|_| Fail::Fatal(format!("invalid object type \"{want}\"")))?;
            let peeled = peel_to(&repo, id, want_ty)
                .map_err(|_| Fail::Fatal(format!("git cat-file {spec}: bad file")))?;
            let (_, payload) = read_raw(&repo, &peeled)?;
            emit(&payload);
        }
    }
    Ok(())
}

/// `cat-file --batch[=<fmt>]` / `--batch-check[=<fmt>]`: for each name on
/// stdin print `<oid> <type> <size>` (or the custom format), followed for
/// `--batch` by the contents and a LF. Unresolvable names print
/// `<name> missing`.
fn cat_file_batch(contents: bool, fmt: Option<&str>) -> CmdResult {
    use std::io::BufRead;
    let repo = open_here()?;
    let fmt = fmt.unwrap_or("%(objectname) %(objecttype) %(objectsize)");
    let mut out = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let name = line.trim_end_matches('\r');
        let found = resolve(&repo, name);
        if let Err(RevErr::BadRelativePath(message)) = found {
            emit(&out);
            return Err(Fail::Fatal(message));
        }
        let found = found
            .ok()
            .and_then(|id| read_raw(&repo, &id).ok().map(|(ty, p)| (id, ty, p)));
        match found {
            Some((id, ty, payload)) => {
                let header = fmt
                    .replace("%(objectname)", &id.to_hex())
                    .replace("%(objecttype)", ty.as_str())
                    .replace("%(objectsize)", &payload.len().to_string())
                    .replace("%(rest)", "");
                out.extend_from_slice(header.as_bytes());
                out.push(b'\n');
                if contents {
                    out.extend_from_slice(&payload);
                    out.push(b'\n');
                }
            }
            None => out.extend_from_slice(format!("{name} missing\n").as_bytes()),
        }
    }
    emit(&out);
    Ok(())
}
