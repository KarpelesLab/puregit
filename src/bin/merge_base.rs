use super::*;

pub(super) fn cmd_merge_base(args: &[String]) -> CmdResult {
    const SYN: &str = "merge-base [-a | --all] <commit> <commit>...\n   or: git merge-base --is-ancestor <commit> <commit>";
    let mut is_ancestor = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "--is-ancestor" => is_ancestor = true,
            s if s.starts_with('-') => return Err(unknown_option("merge-base", s, SYN)),
            s => positional.push(s.to_string()),
        }
    }
    if positional.len() != 2 {
        return Err(usage("merge-base", SYN));
    }
    let repo = open_here()?;
    let resolve_c = |spec: &str| -> Result<ObjectId, Fail> {
        let id = resolve_object(&repo, spec)?;
        peel_to(&repo, id, ObjectType::Commit)
            .map_err(|_| Fail::Fatal(format!("Not a valid commit name {spec}")))
    };
    let a = resolve_c(&positional[0])?;
    let b = resolve_c(&positional[1])?;

    if is_ancestor {
        // `--is-ancestor <a> <b>`: exit 0 if a is an ancestor of b, else 1 —
        // no output, matching git.
        return if puregit::walk::is_ancestor(repo.history(), &a, &b)? {
            Ok(())
        } else {
            Err(Fail::Code(1, String::new()))
        };
    }

    match puregit::walk::merge_base(repo.history(), &a, &b)? {
        Some(base) => {
            println!("{base}");
            Ok(())
        }
        // git prints nothing and exits 1 when there is no common ancestor.
        None => Err(Fail::Code(1, String::new())),
    }
}
