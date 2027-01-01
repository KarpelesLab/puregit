use super::*;
use puregit::mailmap::Mailmap;
use puregit::vfs::{StdFs, Vfs};
use std::io::BufRead;

fn add_file(map: &mut Mailmap, path: &Path) -> CmdResult {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid mailmap path")?;
    let fs = StdFs::new(parent);
    if fs.exists(file) {
        map.extend(&fs.read(file)?);
    }
    Ok(())
}

fn add_blob(map: &mut Mailmap, repo: &Repository, name: &str) -> CmdResult {
    if let Ok(id) = resolve(repo, name)
        && let (ObjectType::Blob, data) = repo.history().read(&id)?
    {
        map.extend(&data);
    }
    Ok(())
}

pub(super) fn load(repo: &Repository) -> Result<Mailmap, Fail> {
    let mut map = Mailmap::default();
    if let Some(work) = repo.work_tree()
        && let Some(bytes) = WorkDir::open(work)?.read_file(b".mailmap")?
    {
        map.extend(&bytes);
    }
    let cfg = repo.effective_config()?;
    if let Some(blob) = cfg
        .get("mailmap", None, "blob")
        .or_else(|| repo.is_bare().then_some("HEAD:.mailmap"))
    {
        add_blob(&mut map, repo, blob)?;
    }
    if let Some(path) = cfg.get("mailmap", None, "file") {
        if let Some(work) = repo.work_tree()
            && !path.starts_with("~/")
            && !path.is_empty()
            && Path::new(path)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            if let Some(data) = WorkDir::open(work)?.read_file(path.as_bytes())? {
                map.extend(&data);
            }
            return Ok(map);
        }
        let path = if let Some(rest) = path.strip_prefix("~/") {
            std::env::home_dir().unwrap_or_default().join(rest)
        } else {
            repo.work_tree().unwrap_or(repo.git_dir()).join(path)
        };
        add_file(&mut map, &path)?;
    }
    Ok(map)
}

pub(super) fn contact(line: &[u8]) -> (&[u8], &[u8]) {
    if let Some(lt) = line.iter().position(|&b| b == b'<')
        && let Some(gt) = line[lt + 1..].iter().position(|&b| b == b'>')
    {
        return (line[..lt].trim_ascii_end(), &line[lt + 1..lt + 1 + gt]);
    }
    (&[], line)
}

pub(super) fn render(name: &[u8], email: &[u8]) -> Vec<u8> {
    let mut out = name.to_vec();
    if !name.is_empty() {
        out.push(b' ');
    }
    out.push(b'<');
    out.extend_from_slice(email);
    out.push(b'>');
    out
}

pub(super) fn here() -> Result<Mailmap, Fail> {
    if let Ok(repo) = open_here() {
        return load(&repo);
    }
    let mut map = Mailmap::default();
    if let Some(data) = WorkDir::open(Path::new("."))?.read_file(b".mailmap")? {
        map.extend(&data);
    }
    Ok(map)
}

pub(super) fn check(args: &[String]) -> CmdResult {
    const SYN: &str = "[--stdin] [--mailmap-file <file>] [--mailmap-blob <blob>] <contact>...";
    let mut map = here()?;
    let mut stdin = false;
    let mut input = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let (key, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let mut value = || {
            attached
                .or_else(|| args.next())
                .ok_or_else(|| usage("check-mailmap", SYN))
        };
        match key {
            "--stdin" => stdin = true,
            "--no-stdin" => stdin = false,
            "--mailmap-file" => add_file(&mut map, Path::new(value()?))?,
            "--mailmap-blob" => add_blob(&mut map, &open_here()?, value()?)?,
            "--" => {
                input.extend(args);
                break;
            }
            s if s.starts_with('-') => return Err(unknown_option("check-mailmap", arg, SYN)),
            _ => input.push(arg),
        }
    }
    if input.is_empty() && !stdin {
        return Err(usage("check-mailmap", SYN));
    }
    let mut out = std::io::stdout().lock();
    let mut show = |line: &[u8]| -> CmdResult {
        let (name, email) = contact(line);
        let (name, email) = map.resolve(name, email);
        out.write_all(&render(name, email))?;
        out.write_all(b"\n")?;
        Ok(())
    };
    for arg in input {
        show(arg.as_bytes())?;
    }
    if stdin {
        for line in std::io::stdin().lock().split(b'\n') {
            show(&line?)?;
        }
    }
    Ok(())
}

pub(super) struct Identities {
    pub map: Mailmap,
    enabled: bool,
}

impl Identities {
    pub fn new(repo: &Repository, plumbing: bool) -> Result<Self, Fail> {
        let enabled =
            !plumbing && repo.effective_config()?.get_bool("log", None, "mailmap") != Some(false);
        Ok(Self {
            map: load(repo)?,
            enabled,
        })
    }

    pub fn take(&mut self, arg: &str) -> bool {
        self.enabled = match arg {
            "--mailmap" | "--use-mailmap" => true,
            "--no-mailmap" | "--no-use-mailmap" => false,
            _ => return false,
        };
        true
    }

    pub fn person(&self, who: &Signature) -> Vec<u8> {
        if !self.enabled {
            return person(who);
        }
        let (name, email) = self.map.resolve(&who.name, &who.email);
        render(name, email)
    }
}
