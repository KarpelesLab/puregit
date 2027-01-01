//! Archive the selected tree in traversal order. The plan contains paths,
//! modes and object IDs. Read and convert each blob only as it is written.
use super::*;
use puregit::convert::{Conversion, ConvertSettings, Eol};
use puregit::lfs::attributes::{AttributeValue, Attributes};
use puregit::repository::identity::parse_git_date;
use std::io::{BufWriter, Read};
mod tar;
mod zip;

trait Output {
    fn entry(
        &mut self,
        name: &[u8],
        mode: FileMode,
        id: ObjectId,
        content: &[u8],
    ) -> puregit::Result<()>;
    fn finish(self) -> puregit::Result<()>;
}

enum Extra {
    File(PathBuf),
    Virtual(Vec<u8>),
}

struct Entry {
    path: Vec<u8>,
    name: Vec<u8>,
    mode: FileMode,
    id: ObjectId,
}

struct Archive<'a> {
    repo: &'a Repository,
    commit: Option<(ObjectId, Commit)>,
    entries: Vec<Entry>,
    extras: Vec<(Vec<u8>, Extra)>,
    attrs: Attributes,
    settings: ConvertSettings,
    time: u64,
    mask: u32,
    level: u8,
    format: &'a str,
    verbose: bool,
}

impl Archive<'_> {
    fn substitute(&self, bytes: Vec<u8>) -> Vec<u8> {
        let Some((id, commit)) = &self.commit else {
            return bytes;
        };
        let mut data = bytes.as_slice();
        let mut out = Vec::new();
        let mut decorations = None;
        let mut map = None;
        while let Some(i) = data.windows(8).position(|w| w == b"$Format:") {
            let rest = &data[i + 8..];
            let Some(end) = rest.iter().position(|&b| b == b'$') else {
                break;
            };
            out.extend(&data[..i]);
            let decor = decorations.get_or_insert_with(|| Decorations::load(self.repo, false));
            let aliases = map.get_or_insert_with(|| mailmap::load(self.repo).unwrap_or_default());
            out.extend(expand_format(
                self.repo,
                id,
                commit,
                &lossy(&rest[..end]),
                decor,
                aliases,
                (b'>', None, false),
            ));
            data = &rest[end + 1..];
        }
        if data.len() == bytes.len() {
            return bytes;
        }
        out.extend(data);
        out
    }
    fn emit(&self, mut out: impl Output) -> puregit::Result<()> {
        for e in &self.entries {
            if self.verbose {
                eprintln!("{}", lossy(&e.name));
            }
            let bytes = match e.mode {
                FileMode::Tree | FileMode::Gitlink => Vec::new(),
                FileMode::Symlink => self.repo.history().read_typed(&e.id, ObjectType::Blob)?,
                _ => {
                    let bytes = self.repo.history().read_typed(&e.id, ObjectType::Blob)?;
                    let conv = Conversion::new(&self.settings, &self.attrs, &e.path)?;
                    let bytes = conv
                        .to_work_tree(&e.path, bytes.into(), &e.id.to_hex(), &|_| {})
                        .into_owned();
                    if self.attrs.get(&e.path, "export-subst") == AttributeValue::Set {
                        self.substitute(bytes)
                    } else {
                        bytes
                    }
                }
            };
            out.entry(&e.name, e.mode, e.id, &bytes)?;
        }
        for (name, extra) in &self.extras {
            if self.verbose {
                eprintln!("{}", lossy(name));
            }
            let file;
            let (mode, data) = match extra {
                Extra::Virtual(data) => (FileMode::Regular, data.as_slice()),
                Extra::File(path) => {
                    let invalid = || puregit::Error::Io(format!("cannot read {}", path.display()));
                    let wd = WorkDir::open(path.parent().ok_or_else(invalid)?)?;
                    let leaf = path_bytes(Path::new(path.file_name().ok_or_else(invalid)?));
                    file = wd.read(&leaf)?.ok_or_else(invalid)?;
                    (file.mode, file.content.as_slice())
                }
            };
            out.entry(name, mode, ObjectId::zero(self.repo.algo()), data)?;
        }
        out.finish()
    }

    fn write(&self, out: &mut dyn Write) -> puregit::Result<()> {
        let id = self.commit.as_ref().map(|c| c.0);
        let mut writer = BufWriter::new(out);
        match self.format {
            "zip" => self.emit(zip::Zip::new(&mut writer, self.time, self.level, id))?,
            "tar" => self.emit(tar::Tar::new(&mut writer, self.time, self.mask, id)?)?,
            "tgz" | "tar.gz" => {
                let enc = compcol::gzip::Encoder::with_config(compcol::gzip::EncoderConfig {
                    level: self.level,
                });
                let mut gz = compcol::io::EncoderWriter::new(&mut writer, enc);
                self.emit(tar::Tar::new(&mut gz, self.time, self.mask, id)?)?;
                gz.finish()?;
            }
            _ => unreachable!(),
        }
        writer.flush()?;
        Ok(())
    }
}

pub(super) fn run(args: &[String]) -> CmdResult {
    const SYN: &str = "[--format=<fmt>] [--prefix=<prefix>] [-o <file>] <tree-ish> [<path>...]";
    let mut format = None;
    let mut output = None;
    let mut prefix = "";
    let mut extras = Vec::new();
    let mut level = 6;
    let (mut worktree, mut verbose, mut after) = (false, false, false);
    let mut time = None;
    let mut positional = Vec::new();
    let mut rest = args.iter().map(String::as_str);
    while let Some(arg) = rest.next() {
        if after {
            positional.push(arg);
            continue;
        }
        let (key, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let mut value = || {
            attached
                .or_else(|| rest.next())
                .ok_or_else(|| usage("archive", SYN))
        };
        match key {
            "--list" | "-l" => {
                println!("tar\ntgz\ntar.gz\nzip");
                return Ok(());
            }
            "--format" => format = Some(value()?),
            "-o" | "--output" => output = Some(value()?),
            "--prefix" => prefix = value()?,
            "--add-file" => {
                let path = std::env::current_dir()?.join(value()?);
                let leaf = path_bytes(Path::new(
                    path.file_name().ok_or("invalid additional file")?,
                ));
                extras.push(([prefix.as_bytes(), &leaf].concat(), Extra::File(path)));
            }
            "--add-virtual-file" => {
                let raw = value()?.as_bytes();
                let (name, rest) = if raw.starts_with(b"\"") {
                    puregit::lfs::attributes::unquote_c(raw).ok_or("invalid virtual file path")?
                } else {
                    let at = raw
                        .iter()
                        .position(|&b| b == b':')
                        .ok_or("missing colon in virtual file argument")?;
                    (raw[..at].to_vec(), &raw[at..])
                };
                extras.push((
                    name,
                    Extra::Virtual(
                        rest.strip_prefix(b":")
                            .ok_or("missing virtual file contents")?
                            .to_vec(),
                    ),
                ));
            }
            "--mtime" => {
                time = Some(
                    parse_git_date(value()?)
                        .ok_or("invalid archive timestamp")?
                        .0,
                )
            }
            "--worktree-attributes" => worktree = true,
            "-v" | "--verbose" => verbose = true,
            "--" => after = true,
            _ if arg.starts_with('-') && arg.len() == 2 && arg.as_bytes()[1].is_ascii_digit() => {
                level = arg.as_bytes()[1] - b'0'
            }
            _ if arg.starts_with('-') => return Err(unknown_option("archive", arg, SYN)),
            _ => positional.push(arg),
        }
    }
    let Some((rev, paths)) = positional.split_first() else {
        return Err(usage("archive", SYN));
    };
    let format = format.unwrap_or_else(|| match output {
        Some(name) if name.ends_with(".zip") => "zip",
        Some(name) if name.ends_with(".tar.gz") || name.ends_with(".tgz") => "tgz",
        _ => "tar",
    });
    if !matches!(format, "tar" | "zip" | "tar.gz" | "tgz") {
        return Err(format!("Unknown archive format '{format}'").into());
    }
    if prefix.starts_with('/')
        || prefix.contains('\\')
        || prefix.split('/').any(|part| part == "..")
    {
        return Err("invalid archive prefix".into());
    }
    if extras
        .iter()
        .any(|(name, _)| !is_trackable(name) || name.contains(&b'\\'))
    {
        return Err("invalid additional file name".into());
    }
    let repo = open_here()?;
    let cwd = Cwd::of(&repo)?;
    let tree = resolve_tree(&repo, rev)?;
    let commit = resolve_commit(&repo, rev)
        .ok()
        .map(|id| read_commit(&repo, &id).map(|c| (id, c)))
        .transpose()?;
    let time = time
        .or_else(|| commit.as_ref().map(|(_, c)| c.committer.time))
        .unwrap_or_else(|| repo.signature_now().time);
    let time = u64::try_from(time).map_err(|_| "invalid archive timestamp")?;
    let config = repo.effective_config()?;
    let mask = config
        .get("tar", None, "umask")
        .map(|s| u32::from_str_radix(s, 8).map_err(|_| "invalid tar.umask"))
        .transpose()?
        .unwrap_or(2);
    let spec = cwd.pathspec(paths)?.or_beneath(&cwd.prefix);
    let mut entries = Vec::new();
    let mut found = BTreeSet::new();
    let mut parents_needed = BTreeSet::new();
    puregit::walk::visit_tree(repo.history(), &tree, |path, e| {
        let dir = e.mode == FileMode::Tree;
        let selected = spec.matches(path);
        if selected {
            for item in spec.included().filter(|s| s.matches(path).is_some()) {
                found.insert(item.original());
            }
        }
        if !dir && !selected {
            return Ok(false);
        }
        if dir && !selected && !spec.may_match_beneath(path) {
            return Ok(false);
        }
        let Some(relative) = path.strip_prefix(cwd.prefix.as_slice()) else {
            return Ok(dir);
        };
        if !is_trackable(path) {
            return Err(puregit::Error::Io("invalid archive path".into()));
        }
        let mut name = [prefix.as_bytes(), relative].concat();
        if dir || e.mode == FileMode::Gitlink {
            name.push(b'/');
        }
        if selected && !dir {
            parents_needed.extend(parents(path).map(<[u8]>::to_vec));
        }
        entries.push(Entry {
            path: path.to_vec(),
            name,
            mode: e.mode,
            id: e.id,
        });
        Ok(dir)
    })?;
    for item in spec.included() {
        if !item.path().is_empty() && !found.contains(item.original()) {
            return Err(format!(
                "pathspec '{}' did not match any files",
                lossy(item.original())
            )
            .into());
        }
    }
    entries.retain(|e| {
        e.mode != FileMode::Tree || parents_needed.contains(&e.path) || spec.matches(&e.path)
    });
    let paths = entries.iter().map(|e| e.path.as_slice());
    let attrs = if worktree {
        repo.attributes_for(paths)?
    } else {
        repo.snapshot_attributes(Some(&tree), paths)?
    };
    let mut skip = None::<Vec<u8>>;
    entries.retain(|e| {
        if skip.as_ref().is_some_and(|p| under(&e.path, p)) {
            return false;
        }
        skip = None;
        if attrs.get(&e.path, "export-ignore") == AttributeValue::Set {
            if e.mode == FileMode::Tree {
                skip = Some(e.path.clone());
            }
            false
        } else {
            true
        }
    });
    if prefix.ends_with('/') {
        entries.insert(
            0,
            Entry {
                path: Vec::new(),
                name: prefix.as_bytes().to_vec(),
                mode: FileMode::Tree,
                id: tree,
            },
        );
    }
    // Wait for pathspec and export-ignore filtering before requesting data.
    repo.prefetch_objects(
        entries.iter().filter_map(|e| {
            (!matches!(e.mode, FileMode::Tree | FileMode::Gitlink)).then_some(e.id)
        }),
    )?;
    let settings = ConvertSettings::from_config(&config, Eol::NATIVE)?;
    let archive = Archive {
        repo: &repo,
        commit,
        entries,
        extras,
        attrs,
        settings,
        time,
        mask,
        level,
        format,
        verbose,
    };
    if let Some(file) = output {
        let path = std::env::current_dir()?.join(file);
        let wd = WorkDir::open(path.parent().ok_or("invalid archive path")?)?;
        let name = path_bytes(Path::new(path.file_name().ok_or("invalid archive path")?));
        wd.write_atomic_with(&name, 0o666, |out| archive.write(out))?;
    } else {
        archive.write(&mut std::io::stdout().lock())?;
    }
    Ok(())
}

pub(super) fn tar_commit(args: &[String]) -> CmdResult {
    if !args.is_empty() {
        return Err(usage("get-tar-commit-id", ""));
    }
    let mut header = [0; 1024];
    if std::io::stdin().read_exact(&mut header).is_ok() && header[156] == b'g' {
        for (algo, start) in [
            (HashAlgo::Sha1, b"52 comment="),
            (HashAlgo::Sha256, b"76 comment="),
        ] {
            if let Some(value) = header[512..].strip_prefix(start)
                && let Ok(id) = ObjectId::from_hex(algo, &lossy(&value[..algo.hex_len()]))
            {
                println!("{id}");
                return Ok(());
            }
        }
    }
    Err(Fail::Code(1, String::new()))
}
