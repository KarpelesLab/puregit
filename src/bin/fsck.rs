use super::*;

const SYN: &str = "[--tags] [--root] [--unreachable] [--cache] [--no-reflogs] [--strict] [--lost-found] [--connectivity-only] [<object>...]";

pub(super) fn cmd_fsck(args: &[String]) -> CmdResult {
    let mut opt = puregit::fsck::Options::default();
    let mut dangling = true;
    let mut lost = false;
    let repo = open_here()?;
    for arg in args {
        match arg.as_str() {
            "--no-dangling" | "--dangling" => dangling = arg == "--dangling",
            "--strict" | "--no-strict" => opt.strict = arg == "--strict",
            "--connectivity-only" | "--no-connectivity-only" => {
                opt.connectivity_only = arg == "--connectivity-only"
            }
            "--cache" | "--no-cache" => opt.no_cache = arg == "--no-cache",
            "--references" | "--no-references" => opt.no_references = arg == "--no-references",
            "--reflogs" | "--no-reflogs" => opt.no_reflogs = arg == "--no-reflogs",
            "--unreachable" | "--no-unreachable" => opt.unreachable = arg == "--unreachable",
            "--root" | "--no-root" => opt.root = arg == "--root",
            "--tags" | "--no-tags" => opt.tags = arg == "--tags",
            "--lost-found" | "--no-lost-found" => lost = arg == "--lost-found",
            "--no-progress" | "--progress" | "--full" => {}
            s if s.starts_with('-') => return Err(unknown_option("fsck", s, SYN)),
            rev => opt.heads.push(resolve_object(&repo, rev)?),
        }
    }
    opt.no_reflogs |= lost;
    let report = puregit::fsck::fsck_with(&repo, &opt).map_err(|error| match error {
        puregit::Error::Config(msg) => Fail::Fatal(msg),
        e => e.into(),
    })?;
    for diag in &report.diagnostics {
        let severity = if diag.error { "error" } else { "warning" };
        eprintln!(
            "{severity} in {} {}: {}: {}",
            diag.kind.as_str(),
            diag.id,
            diag.check,
            diag.message
        );
    }
    for diag in &report.references {
        let severity = if diag.error { "error" } else { "warning" };
        eprintln!(
            "{severity}: {}: {}: {}",
            diag.location, diag.check, diag.message
        );
    }
    let mut logs = BTreeMap::new();
    for id in &report.roots {
        logs.insert(id, format!("root {id}\n"));
    }
    for (id, ty, target, name) in &report.tags {
        logs.insert(
            id,
            format!(
                "tagged {} {target} ({}) in {id}\n",
                ty.as_str(),
                lossy(name)
            ),
        );
    }
    for line in logs.values() {
        emit(line.as_bytes());
    }
    for p in &report.problems {
        match &p.referenced_by {
            Some(parent) => println!("{} ({}, referenced by {parent})", p.message, p.id),
            None => println!("{} ({})", p.message, p.id),
        }
    }
    let (label, ids) = if opt.unreachable {
        ("unreachable", &report.unreachable)
    } else {
        ("dangling", &report.dangling)
    };
    let recovery = (lost && !opt.unreachable)
        .then(|| WorkDir::open(repo.common_dir()))
        .transpose()?;
    if opt.unreachable || dangling || lost {
        for id in ids {
            let Ok((ty, bytes)) = repo.objects().read(id) else {
                continue;
            };
            if opt.unreachable || dangling {
                println!("{label} {} {id}", ty.as_str());
            }
            if let Some(dir) = &recovery {
                let subdir = if ty == ObjectType::Commit {
                    "commit"
                } else {
                    "other"
                };
                let parent = format!("lost-found/{subdir}");
                dir.create_dir_all(parent.as_bytes())?;
                let path = format!("{parent}/{id}");
                let data = if ty == ObjectType::Blob {
                    bytes
                } else {
                    format!("{id}\n").into_bytes()
                };
                // Re-running recovery must not destroy a file edited since
                // the previous run.
                if dir.kind(path.as_bytes())?.is_none() {
                    dir.create_new(path.as_bytes(), &data, false)?;
                }
            }
        }
    }
    let code = (u8::from(report.references.iter().any(|d| d.error)) * 8)
        | u8::from(report.diagnostics.iter().any(|d| d.error));
    if !report.problems.is_empty() {
        return Err(Fail::Code(
            code | 2,
            format!(
                "error: {} integrity problem(s) found",
                report.problems.len()
            ),
        ));
    }
    if !report.is_ok() {
        return Err(Fail::Code(code, String::new()));
    }
    Ok(())
}
