//! Three-way merge of stand-alone files or blobs.
use super::*;
use puregit::diff::{Algorithm, ConflictStyle, Favor, Merge3Options, merge3_with};

const SYN: &str = "[<options>] [-L <name1> [-L <orig> [-L <name2>]]] <file1> <orig-file> <file2>";

pub(super) fn run(args: &[String]) -> CmdResult {
    let mut paths = Vec::new();
    let mut labels = Vec::new();
    let (mut print, mut quiet, mut objects) = (false, false, false);
    let mut opts = Merge3Options::new();
    opts.algorithm = Algorithm::Myers;
    let mut style = None;
    let mut rest = args.iter().map(String::as_str);
    let usage = || usage("merge-file", SYN);
    while let Some(arg) = rest.next() {
        let mut value = |option: &str| {
            arg.strip_prefix(option)
                .filter(|s| !s.is_empty())
                .map(|s| s.strip_prefix('=').unwrap_or(s))
                .or_else(|| rest.next())
                .ok_or_else(usage)
        };
        match arg {
            "--" => {
                paths.extend(rest);
                break;
            }
            "-p" | "--stdout" => print = true,
            "--no-stdout" => print = false,
            "--object-id" => objects = true,
            "--no-object-id" => objects = false,
            "-q" | "--quiet" => quiet = true,
            "--no-quiet" => quiet = false,
            "--diff3" => style = Some(ConflictStyle::Diff3),
            "--zdiff3" => style = Some(ConflictStyle::ZDiff3),
            "--no-diff3" | "--no-zdiff3" => style = Some(ConflictStyle::Merge),
            "--ours" | "--theirs" | "--union" => {
                opts.union = arg == "--union";
                opts.favor = match arg {
                    "--ours" => Some(Favor::Ours),
                    "--theirs" => Some(Favor::Theirs),
                    _ => None,
                };
            }
            s if s == "--diff-algorithm" || s.starts_with("--diff-algorithm=") => {
                opts.algorithm = Algorithm::parse(value("--diff-algorithm")?).ok_or_else(usage)?;
            }
            s if s == "--marker-size" || s.starts_with("--marker-size=") => {
                let n = value("--marker-size")?
                    .parse::<i32>()
                    .map_err(|_| usage())?;
                opts.marker_size = if n <= 0 { 7 } else { n as usize };
                if opts.marker_size > 1024 * 1024 {
                    return Err("conflict marker size too large".into());
                }
            }
            s if s.starts_with("-L") => labels.push(value("-L")?),
            s if s.starts_with('-') => return Err(unknown_option("merge-file", s, SYN)),
            path => paths.push(path),
        }
    }
    if labels.len() > 3 {
        return Err(Fail::Usage(
            "error: too many labels on the command line".into(),
        ));
    }
    if paths.len() != 3 {
        return Err(usage());
    }
    let repo = if objects {
        Some(open_here()?)
    } else {
        open_here().ok()
    };
    if let Some(repo) = &repo
        && style.is_none()
    {
        style = match repo.effective_config()?.get("merge", None, "conflictstyle") {
            Some("diff3") => Some(ConflictStyle::Diff3),
            Some("zdiff3") => Some(ConflictStyle::ZDiff3),
            _ => None,
        };
    }
    opts.style = style.unwrap_or_default();
    let failed = |why: String| {
        Fail::Code(
            255,
            if quiet {
                String::new()
            } else {
                format!("error: {why}")
            },
        )
    };
    let mut inputs = Vec::new();
    let mut destination = None;
    for (i, &path) in paths.iter().enumerate() {
        opts.labels[i] = labels.get(i).copied().unwrap_or(path).as_bytes();
        let bytes = if let Some(repo) = repo.as_ref().filter(|_| objects) {
            let id = resolve_object(repo, path)
                .map_err(|_| failed(format!("object '{path}' does not exist")))?;
            repo.history()
                .read_typed(&id, ObjectType::Blob)
                .map_err(|_| Fail::Fatal(format!("unable to read blob object {id}")))?
        } else {
            let (dir, name) = location(repo.as_ref(), path)?;
            let entry = dir
                .read(&name)?
                .filter(|f| f.mode != FileMode::Symlink)
                .ok_or_else(|| {
                    failed(format!("Could not stat {path}: No such file or directory"))
                })?;
            if i == 0 && !print {
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    entry.metadata.permissions().mode()
                };
                #[cfg(not(unix))]
                let mode = 0o666;
                destination = Some((dir, name, mode));
            }
            entry.content
        };
        if puregit::diff::is_binary(&bytes) {
            return Err(failed(format!("Cannot merge binary files: {path}")));
        }
        inputs.push(bytes);
    }
    let result = merge3_with(&inputs[1], &inputs[0], &inputs[2], &opts);
    if print {
        emit(&result.merged);
    } else if let Some((dir, name, mode)) = destination {
        dir.write_atomic(&name, &result.merged, mode)?;
    } else if let Some(repo) = repo {
        println!("{}", repo.write_object(ObjectType::Blob, &result.merged)?);
    }
    if result.conflicted {
        return Err(Fail::Code(result.conflicts.min(127) as u8, String::new()));
    }
    Ok(())
}

fn location(repo: Option<&Repository>, path: &str) -> Result<(WorkDir, Vec<u8>), Fail> {
    if let Some(repo) = repo {
        let cwd = Cwd::of(repo)?;
        if cwd.inside
            && let Some(name) = cwd.locate(path)
        {
            return Ok((WorkDir::open(&cwd.root)?, name));
        }
    }
    let path = Path::new(path);
    if path.is_relative()
        && let Some((name, _)) = pathspec::normalize(b"", &path_bytes(path))
    {
        return Ok((WorkDir::open(Path::new("."))?, name));
    }
    let parent = path.parent().ok_or("invalid path")?;
    let name = path.file_name().ok_or("invalid file name")?;
    Ok((WorkDir::open(parent)?, path_bytes(Path::new(name))))
}
