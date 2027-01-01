use super::*;
mod batch;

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
    const SYN: &str = "cat-file <type> <object>\n   or: git cat-file (-e | -p) <object>\n   or: git cat-file (-t | -s) <object>\n   or: git cat-file (--batch | --batch-check | --batch-command) [--batch-all-objects] [--buffer] [-Z]";
    let mut flag: Option<&str> = None;
    let mut batch = batch::Options::default();
    let mut positional = Vec::new();
    let mut path = None;
    for a in args {
        match a.as_str() {
            s if s.starts_with("--path=") => path = Some(&s[7..]),
            "-t" | "-s" | "-p" | "-e" | "--filters" | "--textconv" => flag = Some(a.as_str()),
            s if batch.parse(s)? => (),
            s if s.starts_with('-') => return Err(unknown_option("cat-file", s, SYN)),
            s => positional.push(s),
        }
    }
    if path.is_some() && !matches!(flag, Some("--filters" | "--textconv")) {
        return Err(usage("cat-file", SYN));
    }
    if batch.active() {
        if !positional.is_empty() || flag.is_some() {
            return Err(usage("cat-file", SYN));
        }
        return batch.run();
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
    let object = repo.history().open_stream(&id)?;
    let ty = object.object_type();
    match flag {
        "--filters" | "--textconv" => {
            let (_, payload) = read_raw(&repo, &id)?;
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
        "-s" => println!("{}", object.size()),
        "-p" if ty == ObjectType::Tree => {
            let (_, payload) = read_raw(&repo, &id)?;
            emit(tree_lines(&Tree::parse(repo.algo(), &payload)?).as_bytes());
        }
        "-p" => object.copy_to(std::io::stdout().lock())?,
        want => {
            let want_ty = ObjectType::from_str(want)
                .map_err(|_| Fail::Fatal(format!("invalid object type \"{want}\"")))?;
            let object = if ty == want_ty {
                object
            } else {
                let peeled = peel_to(&repo, id, want_ty)
                    .map_err(|_| Fail::Fatal(format!("git cat-file {spec}: bad file")))?;
                repo.history().open_stream(&peeled)?
            };
            object.copy_to(std::io::stdout().lock())?;
        }
    }
    Ok(())
}
