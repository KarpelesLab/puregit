use super::*;

pub(super) fn cmd_merge_base(args: &[String]) -> CmdResult {
    const SYN: &str = "merge-base [-a | --all] <commit> <commit>...\n   or: git merge-base --is-ancestor <commit> <commit>";
    let (mut all, mut independent, mut octopus) = (false, false, false);
    let mut is_ancestor = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "--all" | "-a" => all = true,
            "--independent" => independent = true,
            "--octopus" => octopus = true,
            "--is-ancestor" => is_ancestor = true,
            s if s.starts_with('-') => return Err(unknown_option("merge-base", s, SYN)),
            s => positional.push(s.to_string()),
        }
    }
    if positional.is_empty()
        || (!independent && !octopus && positional.len() < 2)
        || (is_ancestor && (positional.len() != 2 || all || independent || octopus))
        || (independent && (all || octopus))
    {
        return Err(usage("merge-base", SYN));
    }
    let repo = open_here()?;
    let resolve_c = |spec: &str| -> Result<ObjectId, Fail> {
        let id = resolve_object(&repo, spec)?;
        peel_to(&repo, id, ObjectType::Commit)
            .map_err(|_| Fail::Fatal(format!("Not a valid commit name {spec}")))
    };
    let ids = positional
        .iter()
        .map(|s| resolve_c(s))
        .collect::<Result<Vec<_>, _>>()?;
    let odb = repo.history();
    if is_ancestor {
        return if puregit::walk::is_ancestor(odb, &ids[0], &ids[1])? {
            Ok(())
        } else {
            Err(Fail::Code(1, String::new()))
        };
    }
    let mut bases = if independent {
        puregit::walk::independent(odb, &ids)?
    } else if octopus {
        // At each step keep the best ancestors common to every tip so
        // far. The next tip may reach any of these through a merge.
        let mut bases = vec![ids[0]];
        for tip in &ids[1..] {
            bases = puregit::walk::merge_bases_many(odb, tip, &bases)?;
            if bases.is_empty() {
                break;
            }
        }
        bases
    } else {
        puregit::walk::merge_bases_many(odb, &ids[0], &ids[1..])?
    };
    if bases.is_empty() {
        return Err(Fail::Code(1, String::new()));
    }
    if !independent && bases.len() > 1 {
        let mut dated = Vec::new();
        for id in bases {
            dated.push((
                std::cmp::Reverse(read_commit(&repo, &id)?.committer.time),
                id,
            ));
        }
        dated.sort_unstable();
        bases = dated.into_iter().map(|(_, id)| id).collect();
        if !all {
            bases.truncate(1);
        }
    }
    for base in bases {
        println!("{base}");
    }
    Ok(())
}
