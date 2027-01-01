//! Stream objects into the object database. Publish refs only at checkpoints
//! and successful completion, after verifying their previous values.
use super::*;
use puregit::refs::{RefChange, RefEdit};
use puregit::tree_builder::TreeEditor;
use stream::{Input, pair, path, split};

const SYN: &str = "[--date-format=<f>] [--export-marks=<file>] [--import-marks=<file>]";

#[derive(Default)]
struct Options {
    force: bool,
    protect_ntfs: bool,
    done: bool,
    date: String,
    export: Option<String>,
    quiet: bool,
}

struct Import<'a, R> {
    repo: &'a Repository,
    input: Input<R>,
    options: Options,
    marks: Marks,
    // Validate references to objects just created without inflating
    // every blob and parent commit again.
    blobs: BTreeSet<ObjectId>,
    trees: BTreeMap<ObjectId, ObjectId>,
    // Only branches seen in this stream contribute an implicit parent.
    tips: BTreeMap<String, Option<ObjectId>>,
    expected: BTreeMap<String, Option<ObjectId>>,
    counts: [usize; 3],
}

pub(crate) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut options = Options::default();
    #[cfg(windows)]
    {
        options.protect_ntfs = repo
            .effective_config()?
            .get_bool("core", None, "protectntfs")
            .unwrap_or(true);
    }
    let mut marks = Marks::new();
    for arg in args {
        let (key, value) = arg.split_once('=').unwrap_or((arg, ""));
        match key {
            "--force" => options.force = true,
            "--quiet" => options.quiet = true,
            "--stats" => options.quiet = false,
            "--done" => options.done = true,
            "--date-format" => options.date = date_format(value)?,
            "--export-marks" if !value.is_empty() => options.export = Some(value.to_owned()),
            "--import-marks" | "--import-marks-if-exists" if !value.is_empty() => {
                marks.extend(read_marks(&repo, value, key.ends_with("-if-exists"))?);
            }
            _ => return Err(unknown_option("fast-import", arg, SYN)),
        }
    }
    Import {
        repo: &repo,
        input: Input::new(std::io::stdin().lock()),
        options,
        marks,
        blobs: BTreeSet::new(),
        trees: BTreeMap::new(),
        tips: BTreeMap::new(),
        expected: BTreeMap::new(),
        counts: [0; 3],
    }
    .run()
}

// Git for Windows checks the unquoted destination of M, C and R commands.
// A source path may still name an existing file from a different platform.
fn check_destination(path: &[u8], protect_ntfs: bool) -> CmdResult {
    if protect_ntfs
        && path.split(|&b| b == b'/').any(|part| {
            if part.ends_with(b".")
                || part.ends_with(b" ")
                || part.iter().any(|&b| b < 32 || b"<>\":|?*".contains(&b))
            {
                return true;
            }
            let base = part.split(|&b| b == b'.').next().unwrap().trim_ascii_end();
            [
                b"aux".as_slice(),
                b"con",
                b"conin$",
                b"conout$",
                b"nul",
                b"prn",
            ]
            .iter()
            .any(|name| base.eq_ignore_ascii_case(name))
                || (base.len() == 4
                    && (base[..3].eq_ignore_ascii_case(b"com") && matches!(base[3], b'1'..=b'9')
                        || base[..3].eq_ignore_ascii_case(b"lpt") && base[3].is_ascii_digit()))
        })
    {
        return Err(format!("invalid path '{}'", lossy(path)).into());
    }
    Ok(())
}

fn date_format(name: &str) -> Result<String, Fail> {
    match name {
        "raw" | "raw-permissive" | "rfc2822" | "now" => Ok(name.to_owned()),
        _ => Err(format!("unknown date format {name}").into()),
    }
}

fn refname(raw: &[u8]) -> Result<String, Fail> {
    let name = text(raw)?;
    if !name.starts_with("refs/") || !puregit::refs::is_valid_ref_name(name) {
        return Err(format!("Branch name doesn't conform to GIT standards: {name}").into());
    }
    Ok(name.to_owned())
}

impl<R: BufRead> Import<'_, R> {
    fn run(mut self) -> CmdResult {
        loop {
            let Some(line) = self.input.line()? else {
                if self.options.done {
                    return Err("stream ends early".into());
                }
                break;
            };
            if line.is_empty() {
                continue;
            }
            if line == b"done" {
                break;
            }
            if line == b"blob" {
                let n = self.header()?;
                let id = self.blob()?;
                if n.is_some() {
                    self.blobs.insert(id);
                }
                self.save(n, id);
            } else if let Some(name) = line.strip_prefix(b"commit ") {
                self.commit(refname(name)?)?;
            } else if let Some(name) = line.strip_prefix(b"tag ") {
                self.tag(name)?;
            } else if let Some(name) = line.strip_prefix(b"reset ") {
                let name = refname(name)?;
                let from = self.input.field(b"from ")?;
                if let Some(target) = from {
                    let id = self.target(&target)?;
                    self.track(&name)?;
                    self.tips.insert(name, Some(id));
                } else {
                    self.tips.insert(name, None);
                }
            } else if line == b"alias" {
                let n = mark(
                    &self
                        .input
                        .field(b"mark ")?
                        .ok_or("Expected 'mark' command")?,
                )?;
                let target = self.input.field(b"to ")?.ok_or("Expected 'to' command")?;
                self.marks.insert(n, self.parent(&target)?);
            } else if line == b"checkpoint" {
                self.publish()?;
            } else if line.starts_with(b"progress ") {
                emit(&line);
                emit(b"\n");
            } else if let Some(value) = line.strip_prefix(b"feature ") {
                self.feature(text(value)?)?;
            } else if let Some(value) = line.strip_prefix(b"option ") {
                if let Some(v) = value.strip_prefix(b"git ") {
                    match text(v)? {
                        "quiet" => self.options.quiet = true,
                        "stats" => self.options.quiet = false,
                        s => return Err(format!("unsupported option git {s}").into()),
                    }
                }
            } else if let Some(value) = line.strip_prefix(b"ls ") {
                self.ls(value)?;
            } else if !self.query(&line)? {
                return Err(format!("unsupported command: {}", lossy(&line)).into());
            }
        }
        self.publish()?;
        if !self.options.quiet {
            let [blobs, commits, tags] = self.counts;
            eprintln!("fast-import: {blobs} blobs, {commits} commits, {tags} tags");
        }
        Ok(())
    }

    fn feature(&mut self, s: &str) -> CmdResult {
        match s {
            "done" => self.options.done = true,
            "force" => self.options.force = true,
            "cat-blob" | "ls" | "get-mark" | "notes" | "relative-marks" | "no-relative-marks" => (),
            s if s.starts_with("date-format=") => self.options.date = date_format(&s[12..])?,
            s if s.starts_with("export-marks=")
                || s.starts_with("import-marks=")
                || s.starts_with("import-marks-if-exists=") =>
            {
                return Err("marks files must be specified on the command line".into());
            }
            _ => {
                return Err(
                    format!("this version of fast-import does not support feature {s}.").into(),
                );
            }
        }
        Ok(())
    }

    fn signature(&self, raw: &[u8]) -> Result<Signature, Fail> {
        if raw.contains(&0) {
            return Err("invalid identity".into());
        }
        if self.options.date == "now" || self.options.date == "rfc2822" {
            let end = raw
                .iter()
                .position(|&b| b == b'>')
                .ok_or("invalid identity")?
                + 1;
            let mut sig = Signature::parse(&[&raw[..end], b" 0 +0000"].concat())?;
            let value = text(&raw[end..])?.trim();
            if self.options.date == "now" && value == "now" {
                let now = self.repo.signature_now();
                (sig.time, sig.tz) = (now.time, now.tz);
            } else {
                (sig.time, sig.tz) =
                    puregit::repository::identity::parse_git_date(value).ok_or("invalid date")?;
            }
            return Ok(sig);
        }
        let sig = Signature::parse(raw)?;
        if self.options.date != "raw-permissive"
            && (sig.tz.len() != 5
                || !matches!(sig.tz[0], b'+' | b'-')
                || !sig.tz[1..].iter().all(u8::is_ascii_digit))
        {
            return Err("invalid time zone".into());
        }
        Ok(sig)
    }

    fn header(&mut self) -> Result<Option<u64>, Fail> {
        let n = self.input.field(b"mark ")?.map(|v| mark(&v)).transpose()?;
        self.input.field(b"original-oid ")?;
        Ok(n)
    }
    fn save(&mut self, n: Option<u64>, id: ObjectId) {
        if let Some(n) = n {
            self.marks.insert(n, id);
        }
    }
    fn blob(&mut self) -> Result<ObjectId, Fail> {
        let data = self.input.data()?;
        self.counts[0] += 1;
        Ok(self.repo.write_object(ObjectType::Blob, &data)?)
    }
    fn target(&self, raw: &[u8]) -> Result<ObjectId, Fail> {
        if raw.starts_with(b":") {
            let n = mark(raw)?;
            return self
                .marks
                .get(&n)
                .copied()
                .ok_or_else(|| format!("mark :{n} not declared").into());
        }
        let name = text(raw)?;
        if let Some(Some(id)) = self.tips.get(name) {
            return Ok(*id);
        }
        if let Ok(id) = ObjectId::from_hex(self.repo.algo(), name) {
            return Ok(id);
        }
        resolve_object(self.repo, name)
    }
    fn parent(&self, raw: &[u8]) -> Result<ObjectId, Fail> {
        let id = self.target(raw)?;
        if id.is_zero() || self.trees.contains_key(&id) {
            return Ok(id);
        }
        peel_to(self.repo, id, ObjectType::Commit)
            .map_err(|_| format!("not a commit: {}", lossy(raw)).into())
    }

    fn track(&mut self, name: &str) -> CmdResult {
        if !self.expected.contains_key(name) {
            let old = match self.repo.refs().lookup(name) {
                Ok(Reference::Direct(id)) => Some(id),
                Ok(Reference::Symbolic(_)) => {
                    return Err(format!("refusing to replace symbolic ref {name}").into());
                }
                Err(puregit::Error::NotFound(_)) => None,
                Err(e) => return Err(e.into()),
            };
            self.expected.insert(name.to_owned(), old);
        }
        Ok(())
    }

    fn publish(&mut self) -> CmdResult {
        let mut edits = Vec::new();
        for (name, &old) in &self.expected {
            let Some(Some(new)) = self.tips.get(name).copied() else {
                continue;
            };
            if Some(new) == old || (new.is_zero() && old.is_none()) {
                continue;
            }
            if !new.is_zero() {
                if !self.repo.objects().contains(&new) {
                    return Err(format!("object not found: {new}").into());
                }
                if name.starts_with("refs/heads/") {
                    read_commit(self.repo, &new)?;
                }
                if let Some(old) = old
                    && !self.options.force
                    && !puregit::walk::is_ancestor(self.repo.objects(), &old, &new)?
                {
                    return Err(Fail::Code(
                        1,
                        format!(
                            "warning: not updating {name} (new tip {new} does not contain {old})"
                        ),
                    ));
                }
            }
            edits.push(RefEdit {
                name: name.clone(),
                expected: old.map_or(Expected::Missing, Expected::from),
                change: if new.is_zero() {
                    RefChange::Delete
                } else {
                    RefChange::Set(Reference::Direct(new))
                },
            });
        }
        if !edits.is_empty() {
            self.repo.refs().prepare(&edits)?.commit()?;
        }
        self.expected.clear();
        if let Some(file) = &self.options.export {
            write_marks(file, &self.marks)?;
        }
        Ok(())
    }

    fn commit(&mut self, name: String) -> CmdResult {
        self.track(&name)?;
        let mark = self.header()?;
        let author = self
            .input
            .field(b"author ")?
            .map(|s| self.signature(&s))
            .transpose()?;
        let raw = self
            .input
            .field(b"committer ")?
            .ok_or("Expected committer")?;
        let committer = self.signature(&raw)?;
        let mut extra_headers = Vec::new();
        let mut signatures = BTreeSet::new();
        while let Some(kind) = self.input.field(b"gpgsig ")? {
            let (algo, _format) = split(&kind)?;
            let header = match algo {
                b"sha1" => b"gpgsig ".as_slice(),
                b"sha256" => b"gpgsig-sha256 ",
                _ => return Err("unknown signature algorithm".into()),
            };
            let data = self.input.data()?;
            if signatures.insert(header) {
                extra_headers.extend(header);
                for &byte in &data {
                    extra_headers.push(byte);
                    if byte == b'\n' {
                        extra_headers.push(b' ');
                    }
                }
                extra_headers.push(b'\n');
            }
        }
        if let Some(encoding) = self.input.field(b"encoding ")? {
            extra_headers.extend(b"encoding ");
            extra_headers.extend(encoding);
            extra_headers.push(b'\n');
        }
        let message = self.input.data()?;
        let mut parents = Vec::new();
        let from = match self.input.field(b"from ")? {
            Some(raw) => Some(self.parent(&raw)?),
            None => self.tips.get(&name).copied().flatten(),
        };
        if let Some(id) = from.filter(|id| !id.is_zero()) {
            parents.push(id);
        }
        while let Some(raw) = self.input.field(b"merge ")? {
            let id = self.parent(&raw)?;
            if id.is_zero() {
                return Err("invalid merge parent".into());
            }
            parents.push(id);
        }
        let base = parents
            .first()
            .map(|p| {
                self.trees
                    .get(p)
                    .copied()
                    .map_or_else(|| read_commit(self.repo, p).map(|c| c.tree), Ok)
            })
            .transpose()?;
        let mut editor = TreeEditor::new(self.repo.objects(), base);
        while let Some(line) = self.input.line()? {
            if line.is_empty() {
                break;
            }
            if line == b"deleteall" {
                editor.reset(None);
            } else if let Some(raw) = line.strip_prefix(b"D ") {
                let path = path(raw)?;
                if path.is_empty() {
                    editor.reset(None);
                } else {
                    editor.remove(&path)?;
                }
            } else if let Some(raw) = line.strip_prefix(b"M ") {
                let (mode, tail) = split(raw)?;
                let mode = match mode {
                    b"644" => FileMode::Regular,
                    b"755" => FileMode::Executable,
                    v => FileMode::from_octal(v)?,
                };
                let (data, raw) = split(tail)?;
                let path = path(raw)?;
                let id = self.content(mode, data)?;
                if path.is_empty() && mode == FileMode::Tree {
                    editor.reset(Some(id));
                } else {
                    check_destination(&path, self.options.protect_ntfs)?;
                    editor.set(&path, mode, id)?;
                }
            } else if line.starts_with(b"R ") || line.starts_with(b"C ") {
                let (a, b) = pair(&line[2..])?;
                let (mode, id) = editor
                    .get(&a)?
                    .ok_or_else(|| format!("Path {} not in branch", lossy(&a)))?;
                check_destination(&b, self.options.protect_ntfs)?;
                if line[0] == b'R' {
                    editor.remove(&a)?;
                }
                editor.set(&b, mode, id)?;
            } else if let Some(raw) = line.strip_prefix(b"N ") {
                let (data, object) = split(raw)?;
                let target = self.target(object)?.to_hex();
                if data.iter().all(|&c| c == b'0') && data.len() == self.repo.algo().hex_len() {
                    editor.remove(target.as_bytes())?;
                } else {
                    let id = self.content(FileMode::Regular, data)?;
                    editor.set(target.as_bytes(), FileMode::Regular, id)?;
                }
            } else if let Some(raw) = line.strip_prefix(b"ls ") {
                if raw.starts_with(b"\"") {
                    let file = path(raw)?;
                    Self::show(&file, editor.get(&file)?);
                } else {
                    self.ls(raw)?;
                }
            } else if !self.query(&line)? {
                self.input.put(line);
                break;
            }
        }
        let commit = Commit {
            tree: editor.write()?,
            parents,
            author: author.unwrap_or_else(|| committer.clone()),
            committer,
            extra_headers,
            message,
        };
        let id = self
            .repo
            .write_object(ObjectType::Commit, &commit.serialize())?;
        self.trees.insert(id, commit.tree);
        self.counts[1] += 1;
        self.save(mark, id);
        self.tips.insert(name, Some(id));
        Ok(())
    }

    fn content(&mut self, mode: FileMode, data: &[u8]) -> Result<ObjectId, Fail> {
        if data == b"inline" {
            if matches!(mode, FileMode::Gitlink | FileMode::Tree) {
                return Err("expected an object id".into());
            }
            return self.blob();
        }
        let id = self.target(data)?;
        if mode != FileMode::Gitlink {
            let want = if mode == FileMode::Tree {
                ObjectType::Tree
            } else {
                ObjectType::Blob
            };
            if want != ObjectType::Blob || !self.blobs.contains(&id) {
                self.repo.objects().read_typed(&id, want)?;
            }
        }
        Ok(id)
    }

    fn tag(&mut self, raw: &[u8]) -> CmdResult {
        let name = refname(&[b"refs/tags/", raw].concat())?;
        self.track(&name)?;
        let n = self.input.field(b"mark ")?.map(|s| mark(&s)).transpose()?;
        let value = self.input.field(b"from ")?.ok_or("Expected from command")?;
        let object = self.target(&value)?;
        let object_type = self.repo.objects().read(&object)?.0;
        self.input.field(b"original-oid ")?;
        let tagger = self
            .input
            .field(b"tagger ")?
            .map(|s| self.signature(&s))
            .transpose()?;
        let message = self.input.data()?;
        let tag = Tag {
            object,
            object_type,
            name: raw.to_vec(),
            tagger,
            message,
        };
        let id = self.repo.write_object(ObjectType::Tag, &tag.serialize())?;
        self.counts[2] += 1;
        self.save(n, id);
        self.tips.insert(name, Some(id));
        Ok(())
    }

    fn show(path: &[u8], entry: Option<(FileMode, ObjectId)>) {
        let p = quote_path(path);
        match entry {
            Some((mode, id)) => println!("{:06o} {} {id}\t{p}", mode_num(mode), mode_kind(mode)),
            None => println!("missing {p}"),
        }
    }

    fn ls(&self, raw: &[u8]) -> CmdResult {
        let (value, file) = split(raw)?;
        let id = self.target(value)?;
        let root = peel_to(self.repo, id, ObjectType::Tree).map_err(|_| "not a tree")?;
        let path = path(file)?;
        Self::show(
            &path,
            TreeEditor::new(self.repo.objects(), Some(root)).get(&path)?,
        );
        Ok(())
    }

    fn query(&self, line: &[u8]) -> Result<bool, Fail> {
        if let Some(value) = line.strip_prefix(b"get-mark ") {
            println!("{}", self.target(value)?);
        } else if let Some(value) = line.strip_prefix(b"cat-blob ") {
            let id = self.target(value)?;
            let bytes = self.repo.objects().read_typed(&id, ObjectType::Blob)?;
            println!("{id} blob {}", bytes.len());
            emit(&bytes);
            emit(b"\n");
        } else {
            return Ok(false);
        }
        Ok(true)
    }
}
