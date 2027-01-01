//! Read and write full and incremental Git bundles using the pack machinery.
use super::*;
use puregit::bundle::Header;
use puregit::protocol::AdvertisedRef;
use std::io::{BufRead, BufReader, BufWriter, Read};

const SYN: &str = "(create|verify|list-heads|unbundle) [<options>] <file> [<rev>...]";

pub(super) fn input(path: &Path) -> Result<std::fs::File, Fail> {
    let path = std::env::current_dir()?.join(path);
    let dir = WorkDir::open(path.parent().ok_or("invalid file path")?)?;
    Ok(dir.open_file(&path_bytes(Path::new(
        path.file_name().ok_or("invalid file name")?,
    )))?)
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let bad = || usage("bundle", SYN);
    let (action, rest) = args.split_first().ok_or_else(bad)?;
    let mut quiet = false;
    let mut version = None;
    let mut args = rest.iter();
    let file = loop {
        let arg = args.next().ok_or_else(bad)?;
        match arg.as_str() {
            "-q" | "--quiet" => quiet = true,
            "--progress" | "--no-progress" if action == "create" => (),
            "--version" if action == "create" => {
                version = Some(
                    args.next()
                        .ok_or_else(bad)?
                        .parse::<u8>()
                        .map_err(|_| bad())?,
                )
            }
            _ if arg.starts_with("--version=") && action == "create" => {
                version = Some(arg[10..].parse::<u8>().map_err(|_| bad())?)
            }
            "--" => break args.next().ok_or_else(bad)?,
            _ if arg.starts_with('-') && arg != "-" => {
                return Err(unknown_option("bundle", arg, SYN));
            }
            _ => break arg,
        }
    };
    let revs = args.as_slice();
    if action == "create" {
        return create(file, version, revs);
    }
    if !matches!(action.as_str(), "verify" | "list-heads" | "unbundle") {
        return Err(bad());
    }
    let input: Box<dyn Read> = if file == "-" {
        Box::new(std::io::stdin().lock())
    } else {
        Box::new(
            input(Path::new(file))
                .map_err(|_| Fail::Code(1, format!("error: could not open '{file}'")))?,
        )
    };
    let mut input = BufReader::new(input);
    let header = Header::read(&mut input).map_err(|_| {
        Fail::Code(
            1,
            format!("error: '{file}' does not look like a v2 or v3 bundle file"),
        )
    })?;
    let list = || {
        for r in &header.refs {
            if revs.is_empty() || revs.contains(&r.name) {
                println!("{} {}", r.id, r.name);
            }
        }
    };
    if action == "list-heads" {
        list();
        return Ok(());
    }
    let repo = open_here()?;
    let missing = header.missing(&repo)?;
    if !missing.is_empty() {
        eprintln!("error: Repository lacks these prerequisite commits:");
        for id in missing {
            eprintln!("error: {id} ");
        }
        return Err(Fail::Code(1, String::new()));
    }
    if action == "unbundle" {
        repo.index_pack_stream(input, true)?;
        list();
        return Ok(());
    }
    if !quiet {
        let count = |n| {
            if n == 1 {
                "this ref".into()
            } else {
                format!("these {n} refs")
            }
        };
        println!("The bundle contains {}:", count(header.refs.len()));
        list();
        if header.prerequisites.is_empty() {
            println!("The bundle records a complete history.");
        } else {
            println!("The bundle requires {}:", count(header.prerequisites.len()));
            for (id, _) in &header.prerequisites {
                println!("{id} ");
            }
        }
        println!(
            "The bundle uses this hash algorithm: {}",
            header.algo.name()
        );
        if let Some(filter) = header.filter {
            println!("The bundle uses this filter: {filter}");
        }
    }
    eprintln!("{file} is okay");
    Ok(())
}

fn create(file: &str, version: Option<u8>, args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let algo = repo.algo();
    let version = version.unwrap_or(if algo == HashAlgo::Sha1 { 2 } else { 3 });
    if !matches!(version, 2 | 3) || version == 2 && algo != HashAlgo::Sha1 {
        return Err("unsupported bundle version".into());
    }
    let mut refs = Vec::new();
    let mut negative = Vec::new();
    let mut invert = false;
    let mut seen = BTreeSet::new();
    let mut select = |name: String, id: ObjectId, exclude: bool| -> CmdResult {
        if exclude {
            negative.push(peel_tags(&repo, id).map_err(|_| "cannot peel bundle prerequisite")?);
        } else if seen.insert(name.clone()) {
            refs.push(AdvertisedRef { name, id });
        }
        Ok(())
    };
    let mut revisions = Vec::new();
    for arg in args {
        if arg == "--stdin" {
            for line in std::io::stdin().lock().lines() {
                revisions.push(line?);
            }
        } else {
            revisions.push(arg.clone());
        }
    }
    for arg in &revisions {
        if arg == "--not" {
            invert = !invert;
            continue;
        }
        let (key, pattern) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        let prefix = match key {
            "--all" => Some("refs/"),
            "--branches" => Some("refs/heads/"),
            "--tags" => Some("refs/tags/"),
            "--remotes" => Some("refs/remotes/"),
            _ => None,
        };
        if let Some(prefix) = prefix {
            for (name, id) in repo.refs().list()? {
                if let Some(short) = name.strip_prefix(prefix)
                    && pattern.is_none_or(|p| {
                        puregit::ignore::glob_seg(p.as_bytes(), short.as_bytes(), false)
                    })
                {
                    select(name, id, invert)?;
                }
            }
            if key == "--all"
                && let Ok(id) = repo.head_id()
            {
                select("HEAD".into(), id, invert)?;
            }
            continue;
        }
        if arg.starts_with('-') {
            return Err(unknown_option("bundle", arg, SYN));
        }
        let mut specs = Vec::new();
        if let Some((a, b)) = arg.split_once("..") {
            specs.push((a, !invert));
            specs.push((b, invert));
        } else if let Some(name) = arg.strip_prefix('^') {
            specs.push((name, !invert));
        } else {
            specs.push((arg.as_str(), invert));
        }
        for (spec, exclude) in specs {
            let spec = if spec.is_empty() { "HEAD" } else { spec };
            if let Some((name, id)) = dwim_ref(&repo, spec) {
                select(name, id, exclude)?;
            } else {
                let id = resolve_object(&repo, spec)?;
                if exclude {
                    select(String::new(), id, true)?;
                }
            }
        }
    }
    let mut prerequisites = Vec::new();
    if !negative.is_empty() {
        let excluded = log::ancestors(&repo, &negative)?;
        refs.retain(|r| !excluded.contains(&r.id));
        let mut pending: Vec<_> = refs
            .iter()
            .map(|r| peel_tags(&repo, r.id).map_err(|_| "cannot peel bundle tip"))
            .collect::<Result<_, _>>()?;
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let commit = read_commit(&repo, &id)?;
            if excluded.contains(&id) {
                let mut subject = subject_bytes(&commit.message);
                subject.retain(|b| !matches!(b, 0 | b'\r' | b'\n'));
                prerequisites.push((id, subject));
            } else {
                pending.extend(commit.parents);
            }
        }
    }
    if refs.is_empty() {
        return Err("Refusing to create empty bundle.".into());
    }
    let header = Header {
        algo,
        version,
        refs,
        prerequisites,
        filter: None,
    };
    if file == "-" {
        let mut out = BufWriter::new(std::io::stdout().lock());
        header.write(&repo, &mut out)?;
        out.flush()?;
    } else {
        let path = std::env::current_dir()?.join(file);
        let wd = WorkDir::open(path.parent().ok_or("invalid bundle path")?)?;
        let name = path_bytes(Path::new(
            path.file_name().ok_or("invalid bundle filename")?,
        ));
        wd.write_atomic_with(&name, 0o666, |file| {
            let mut writer = BufWriter::new(file);
            header.write(&repo, &mut writer)?;
            Ok(writer.flush()?)
        })?;
    }
    Ok(())
}
