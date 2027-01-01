//! Pack plumbing. Only explicit file arguments are interpreted as OS paths.
use super::*;
use puregit::vfs::{StdFs, Vfs};
use std::io::Read;

fn write(path: &Path, data: &[u8]) -> CmdResult {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid file name")?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    StdFs::new(dir).write(name, data)?;
    Ok(())
}

pub(super) fn index_pack(args: &[String]) -> CmdResult {
    const SYN: &str = "[--stdin [--fix-thin]] [-o <index>] [<pack>]";
    let mut stdin = false;
    let mut fix = false;
    let mut file = None;
    let mut output = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--stdin" => stdin = true,
            "--fix-thin" => fix = true,
            "-o" => {
                output = Some(PathBuf::from(
                    args.next().ok_or_else(|| usage("index-pack", SYN))?,
                ))
            }
            s if s.starts_with('-') => return Err(unknown_option("index-pack", s, SYN)),
            path if file.is_none() => file = Some(PathBuf::from(path)),
            _ => return Err(usage("index-pack", SYN)),
        }
    }
    if !stdin && (file.is_none() || fix) || file.is_none() && output.is_some() {
        return Err(usage("index-pack", SYN));
    }
    let repo = if stdin {
        Some(open_here()?)
    } else {
        open_here().ok()
    };
    let algo = repo.as_ref().map_or(HashAlgo::Sha1, Repository::algo);
    let mut bytes = Vec::new();
    if stdin {
        std::io::stdin().read_to_end(&mut bytes)?;
    } else {
        bytes = std::fs::read(file.as_ref().unwrap())?;
    }
    let lookup = |id: &ObjectId| match &repo {
        Some(repo) if fix => repo.objects().read(id),
        _ => Err(puregit::Error::NotFound(
            puregit::error::ObjectKindHint::Object(id.to_hex()),
        )),
    };
    let (out, _, end) = puregit::pack::index_pack_prefix(&bytes, algo, fix, &lookup)?;
    if end != bytes.len() {
        return Err("pack has trailing junk".into());
    }
    if let Some(file) = file {
        let idx = match output {
            Some(idx) => idx,
            None if file.extension().is_some_and(|s| s == "pack") => file.with_extension("idx"),
            None => return Err("packfile name does not end with '.pack'".into()),
        };
        if file == idx {
            return Err("index and pack paths are the same".into());
        }
        if stdin {
            let name = file
                .file_name()
                .and_then(|v| v.to_str())
                .ok_or("invalid pack name")?;
            StdFs::new(file.parent().unwrap_or(Path::new("."))).create_new(name, &out.pack)?;
        }
        write(&idx, &out.idx)?;
    } else {
        repo.as_ref().unwrap().write_pack(&out)?;
    }
    if stdin {
        print!("pack\t");
    }
    println!("{}", out.hash);
    Ok(())
}

/// Read object ids (with optional path hints), or revision tips with --revs.
pub(super) fn pack_objects(args: &[String]) -> CmdResult {
    const SYN: &str = "[--revs] (--stdout | <base-name>)";
    let repo = open_here()?;
    let (mut stdout, mut revs, mut all, mut base) = (false, false, false, None);
    for arg in args {
        match arg.as_str() {
            "--stdout" => stdout = true,
            "--revs" => revs = true,
            "--all" => {
                all = true;
                revs = true;
            }
            "--delta-base-offset" | "-q" | "--quiet" => {}
            s if s.starts_with('-') => return Err(unknown_option("pack-objects", s, SYN)),
            s if base.is_none() => base = Some(s),
            _ => return Err(usage("pack-objects", SYN)),
        }
    }
    if stdout == base.is_some() {
        return Err(usage("pack-objects", SYN));
    }
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    let mut wants = Vec::new();
    let mut haves = Vec::new();
    if all {
        wants.extend(repo.refs().list()?.into_values());
        wants.extend(repo.head_id().ok());
    }
    for line in input.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let head = line
            .split(u8::is_ascii_whitespace)
            .next()
            .unwrap_or_default();
        let text = std::str::from_utf8(head).map_err(|_| "invalid object name")?;
        if revs {
            if let Some(neg) = text.strip_prefix('^') {
                haves.push(resolve_object(&repo, neg)?);
            } else {
                wants.push(resolve_object(&repo, text)?);
            }
        } else {
            wants.push(ObjectId::from_hex(repo.algo(), text)?);
        }
    }
    if revs {
        wants = puregit::walk::objects_to_send(repo.objects(), &wants, &haves)?
            .into_iter()
            .collect();
    }
    let mut writer = puregit::pack::PackWriter::new(repo.algo());
    for id in wants {
        let (ty, data) = repo.objects().read(&id)?;
        if writer.add_owned(ty, data) != id {
            return Err(format!("corrupt object {id}").into());
        }
    }
    let out = writer.finish()?;
    if let Some(prefix) = base {
        let stem = format!("{prefix}-{}", out.hash);
        write(Path::new(&format!("{stem}.pack")), &out.pack)?;
        write(Path::new(&format!("{stem}.idx")), &out.idx)?;
        println!("{}", out.hash);
    } else {
        std::io::stdout().lock().write_all(&out.pack)?;
    }
    Ok(())
}
