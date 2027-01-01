use super::*;

pub(super) fn cmd_hash_object(args: &[String]) -> CmdResult {
    const SYN: &str = "hash-object [-t <type>] [-w] [--path=<file> | --no-filters] [--stdin] \
                       [--] <file>...";
    let mut write = false;
    let mut stdin = false;
    let mut filters = true;
    let mut as_path: Option<String> = None;
    let mut only_files = false;
    let mut ty = ObjectType::Blob;
    let mut files = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            s if only_files => files.push(s.to_string()),
            "-w" => write = true,
            "--stdin" => stdin = true,
            "--no-filters" => filters = false,
            "--filters" => filters = true,
            "--path" => {
                i += 1;
                as_path = Some(
                    args.get(i)
                        .ok_or_else(|| usage("hash-object", SYN))?
                        .clone(),
                );
            }
            "--literally" => {}
            "--" => only_files = true,
            "-t" => {
                i += 1;
                let t = args.get(i).ok_or_else(|| usage("hash-object", SYN))?;
                ty = ObjectType::from_str(t)
                    .map_err(|_| Fail::Fatal(format!("invalid object type \"{t}\"")))?;
            }
            s if s.starts_with("--path=") => as_path = Some(s["--path=".len()..].to_string()),
            s if s.starts_with('-') => return Err(unknown_option("hash-object", s, SYN)),
            s => files.push(s.to_string()),
        }
        i += 1;
    }
    if as_path.is_some() && !filters {
        return Err(Fail::Usage(format!(
            "error: Can't use --path with --no-filters\nusage: git {SYN}"
        )));
    }
    let repo = open_here().ok();
    if write && repo.is_none() {
        return Err(open_here().err().unwrap());
    }
    // Content with a path is what a file there would be staged as. (Outside a
    // repository there are no rules to go by.)
    let cwd = match &repo {
        Some(repo) => Some(Cwd::of(repo)?),
        None => None,
    };
    let converted = |path: &str, content: Vec<u8>| -> Result<Vec<u8>, Fail> {
        match (&repo, &cwd) {
            (Some(repo), Some(cwd)) if filters && ty == ObjectType::Blob => {
                let at = cwd.locate(path).unwrap_or_else(|| path.as_bytes().to_vec());
                Ok(repo.convert_to_repository(&at, &content, write)?)
            }
            _ => Ok(content),
        }
    };
    let algo = repo.as_ref().map(|r| r.algo()).unwrap_or(HashAlgo::Sha1);
    let hash = |content: Vec<u8>| -> Result<_, Fail> {
        // A non-blob payload must parse as that type (git's validation).
        if ty != ObjectType::Blob {
            Object::parse(algo, ty, &content).map_err(|_| Fail::Fatal(format!("corrupt {ty}")))?;
        }
        let id = match (&repo, write) {
            (Some(r), true) => r.write_object(ty, &content)?,
            _ => puregit::hash::hash_object(algo, ty, &content),
        };
        Ok(id)
    };
    let mut out = String::new();
    if stdin {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf)?;
        let id = hash(match &as_path {
            Some(path) => converted(path, buf)?,
            None => buf,
        })?;
        out.push_str(&format!("{id}\n"));
    }
    for f in &files {
        let mut file = std::fs::File::open(f).map_err(|_| {
            Fail::Fatal(format!(
                "could not open '{f}' for reading: No such file or directory"
            ))
        })?;
        let metadata = file.metadata()?;
        let id = if ty == ObjectType::Blob
            && (!filters || repo.is_none())
            && metadata.is_file()
            && metadata.len() >= 128 * 1024
        {
            match (&repo, write) {
                (Some(r), true) => r.write_blob_stream(metadata.len(), file)?,
                _ => puregit::hash::hash_object_reader(algo, ty, metadata.len(), file)?,
            }
        } else {
            let mut content = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut content)?;
            hash(converted(as_path.as_ref().unwrap_or(f), content)?)?
        };
        out.push_str(&format!("{id}\n"));
    }
    emit(out.as_bytes());
    Ok(())
}
