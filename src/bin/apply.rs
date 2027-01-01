//! Apply patches to the checkout, the index, or both. Read and validate
//! the complete input before publishing any changes.
mod threeway;
use super::*;
use puregit::diff::{ConflictStyle, Favor};
use puregit::index::{EXT_INTENT_TO_ADD, EXT_SKIP_WORKTREE, Index, is_safe_index_path};
use puregit::patch::{FilePatch, Line};
use std::io::Read;

const SYN: &str = "[--check] [--reject | --3way] [--index | --cached] [-R] [-p<n>] [--stat] [--numstat] [--summary] [<patch>...]";

#[derive(Default)]
struct Options {
    index: bool,
    mail_base: Option<ObjectId>,
    rerere: Option<bool>,
    mail_subject: Option<String>,
    threeway: bool,
    style: ConflictStyle,
    favor: Option<Favor>,
    union: bool,
    quiet: bool,
    cached: bool,
    check: bool,
    apply: bool,
    reverse: bool,
    reject: bool,
    recount: bool,
    zero: bool,
    empty: bool,
    stat: bool,
    numstat: bool,
    summary: bool,
    nul: bool,
    verbose: bool,
    strip: usize,
    directory: Vec<u8>,
    whitespace: String,
    filters: Vec<(bool, Pathspec)>,
}

fn problem(text: impl AsRef<str>) -> Fail {
    Fail::Code(1, format!("error: {}", text.as_ref()))
}
fn invalid(text: impl AsRef<str>) -> Fail {
    Fail::Code(128, format!("error: {}", text.as_ref()))
}
fn path(file: &FilePatch) -> &[u8] {
    file.new.as_deref().or(file.old.as_deref()).unwrap()
}

impl Options {
    fn parse(args: &[String]) -> Result<(Self, Vec<&str>), Fail> {
        let mut opt = Self {
            strip: 1,
            ..Self::default()
        };
        let mut patches = Vec::new();
        let mut args = args.iter().map(String::as_str);
        let bad = || usage("apply", SYN);
        while let Some(arg) = args.next() {
            let (key, attached) = arg
                .split_once('=')
                .map_or((arg, None), |(k, v)| (k, Some(v)));
            let mut value = || attached.or_else(|| args.next()).ok_or_else(bad);
            match key {
                "--" => {
                    patches.extend(args);
                    break;
                }
                "--index" => opt.index = true,
                "--3way" | "-3" => {
                    opt.index = true;
                    opt.threeway = true;
                }
                "--ours" | "--theirs" | "--union" => {
                    opt.union = key == "--union";
                    opt.favor = match key {
                        "--ours" => Some(Favor::Ours),
                        "--theirs" => Some(Favor::Theirs),
                        _ => None,
                    };
                }
                "--cached" => {
                    opt.index = true;
                    opt.cached = true;
                }
                "--check" => opt.check = true,
                "--reject" => opt.reject = true,
                "--apply" => opt.apply = true,
                "-R" | "--reverse" => opt.reverse = true,
                "--stat" => opt.stat = true,
                "--numstat" => opt.numstat = true,
                "--summary" => opt.summary = true,
                "-z" => opt.nul = true,
                "--allow-empty" => opt.empty = true,
                "--recount" => opt.recount = true,
                "--unidiff-zero" => opt.zero = true,
                "-v" | "--verbose" => opt.verbose = true,
                "--binary" | "--allow-binary-replacement" => (),
                "--quiet" | "-q" => opt.quiet = true,
                "--directory" => opt.directory = value()?.trim_end_matches('/').as_bytes().to_vec(),
                "--whitespace" => {
                    let mode = value()?;
                    if !matches!(
                        mode,
                        "warn" | "nowarn" | "fix" | "strip" | "error" | "error-all"
                    ) {
                        return Err(bad());
                    }
                    opt.whitespace = mode.into();
                }
                "-p" => opt.strip = value()?.parse().map_err(|_| bad())?,
                _ if arg.starts_with("-p") => opt.strip = arg[2..].parse().map_err(|_| bad())?,
                "--include" | "--exclude" => {
                    let pattern = value()?;
                    let item = PathspecItem::new(
                        pattern.as_bytes(),
                        pathspec::Magic::default(),
                        pattern.as_bytes().to_vec(),
                        0,
                    );
                    opt.filters
                        .push((key == "--include", Pathspec::from_items(vec![item])));
                }
                _ if arg.starts_with('-') && arg != "-" => {
                    return Err(unknown_option("apply", arg, SYN));
                }
                _ => patches.push(arg),
            }
        }
        if opt.threeway && opt.reject {
            return Err(invalid(
                "options '--reject' and '--3way' cannot be used together",
            ));
        }
        if !opt.threeway && (opt.union || opt.favor.is_some()) {
            return Err("--ours, --theirs, and --union require --3way".into());
        }
        if patches.is_empty() {
            patches.push("-");
        }
        Ok((opt, patches))
    }

    fn parse_files(&self, data: &[u8]) -> Result<Vec<FilePatch>, Fail> {
        let mut files = FilePatch::parse_all(data, self.strip, self.recount)
            .map_err(|e| invalid(e.to_string()))?;
        if files.is_empty() && !self.empty {
            return Err(invalid(
                "No valid patches in input (allow with \"--allow-empty\")",
            ));
        }
        if self.reverse {
            files.reverse();
            for file in &mut files {
                file.reverse();
            }
        }
        for file in &mut files {
            for path in [&mut file.old, &mut file.new].into_iter().flatten() {
                if !self.directory.is_empty() {
                    *path = [self.directory.as_slice(), b"/", path.as_slice()].concat();
                }
                if !is_safe_index_path(path) {
                    return Err(invalid(format!("invalid path '{}'", lossy(path))));
                }
            }
        }
        files.retain(|file| {
            self.filters
                .iter()
                .find(|(_, spec)| spec.matches(path(file)))
                .map_or_else(
                    || !self.filters.iter().any(|(include, _)| *include),
                    |(include, _)| *include,
                )
        });
        Ok(files)
    }

    fn reports(&self, files: &[FilePatch]) -> CmdResult {
        let mut out = Vec::new();
        if self.stat {
            let max = files
                .iter()
                .map(|f| quote_path(path(f)).chars().count())
                .max()
                .unwrap_or(0);
            let (mut add, mut del) = (0, 0);
            let largest = files
                .iter()
                .map(|f| {
                    let (a, d) = f.counts();
                    a + d
                })
                .max()
                .unwrap_or(0);
            let width = 80usize.saturating_sub(max + 10).max(6);
            for file in files {
                let name = quote_path(path(file));
                write!(out, " {name:<max$} | ")?;
                if file.binary {
                    out.extend(b" Bin\n");
                    continue;
                }
                let (a, d) = file.counts();
                add += a;
                del += d;
                write!(out, "{:4} ", a + d)?;
                let scale = |n: usize| {
                    if largest <= width || n == 0 {
                        n
                    } else {
                        (n * width / largest).max(1)
                    }
                };
                out.extend(std::iter::repeat_n(b'+', scale(a)));
                out.extend(std::iter::repeat_n(b'-', scale(d)));
                out.push(b'\n');
            }
            out.extend(change_totals(files.len(), add, del).bytes());
        }
        if self.numstat {
            for file in files {
                if file.binary {
                    out.extend(b"-\t-\t");
                } else {
                    let (a, d) = file.counts();
                    write!(out, "{a}\t{d}\t")?;
                }
                if self.nul {
                    out.extend(path(file));
                    out.push(0);
                } else {
                    writeln!(out, "{}", quote_path(path(file)))?;
                }
            }
        }
        if self.summary {
            for file in files {
                let name = path(file);
                let old = file.old_mode.unwrap_or(FileMode::Regular).as_octal();
                let new = file.new_mode.unwrap_or(FileMode::Regular).as_octal();
                match (&file.old, &file.new) {
                    (None, _) => {
                        write!(out, " create mode {new} ")?;
                        out.extend(name);
                        out.push(b'\n');
                    }
                    (_, None) => {
                        write!(out, " delete mode {old} ")?;
                        out.extend(name);
                        out.push(b'\n');
                    }
                    (Some(a), Some(b)) => {
                        if a != b {
                            write!(out, " {} ", if file.copy { "copy" } else { "rename" })?;
                            out.extend(a);
                            out.extend(b" => ");
                            out.extend(b);
                            writeln!(out, " ({}%)", file.similarity.unwrap_or(0))?;
                        }
                        if old != new {
                            write!(out, " mode change {old} => {new} ")?;
                            out.extend(name);
                            out.push(b'\n');
                        }
                    }
                }
            }
        }
        emit(&out);
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Image {
    pub mode: FileMode,
    pub data: Vec<u8>,
}

pub(super) fn read(wd: &WorkDir, path: &[u8]) -> Result<Option<Image>, Fail> {
    match wd.kind(path)? {
        None => Ok(None),
        Some(FileType::File | FileType::Symlink) => Ok(wd.read(path)?.map(|e| Image {
            mode: e.mode,
            data: e.content,
        })),
        _ => Err(problem(format!("{}: not a regular file", lossy(path)))),
    }
}

fn write(wd: &WorkDir, path: &[u8], image: Option<&Image>) -> CmdResult {
    if let Some(image) = image {
        if let Some(i) = path.iter().rposition(|&b| b == b'/') {
            wd.create_dir_all(&path[..i])?;
        }
        if image.mode == FileMode::Symlink {
            wd.write_symlink_atomic(path, &image.data)?;
        } else {
            wd.write_atomic(
                path,
                &image.data,
                if image.mode == FileMode::Executable {
                    0o777
                } else {
                    0o666
                },
            )?;
        }
    } else {
        wd.remove_file(path)?;
        wd.remove_empty_parents(path);
    }
    Ok(())
}

fn transform(
    file: &mut FilePatch,
    opts: &Options,
    base: &[u8],
    algo: HashAlgo,
    rejects: &mut Images,
) -> Result<Vec<u8>, Fail> {
    let name = lossy(path(file)).into_owned();
    let fail = || problem(format!("{name}: patch does not apply"));
    if file.binary {
        let (old, new) = file.ids.as_ref().ok_or_else(fail)?;
        let oid = |b: &[u8]| puregit::hash::hash_object(algo, ObjectType::Blob, b).to_hex();
        if file.old.is_some() && old != oid(base).as_bytes() {
            return Err(fail());
        }
        let data = file
            .forward
            .as_ref()
            .ok_or_else(fail)?
            .apply(base)
            .map_err(|_| fail())?;
        if file.new.is_some() && new != oid(&data).as_bytes() {
            return Err(fail());
        }
        return Ok(data);
    }
    let mut whitespace = 0;
    let mut limit = None;
    for h in &mut file.hunks {
        if !opts.zero && file.old.is_some() && file.new.is_some() {
            if !matches!(h.lines.first(), Some(Line::Context(_))) && h.old != 0 {
                return Err(fail());
            }
            let n = h
                .lines
                .iter()
                .filter(|l| !matches!(l, Line::Add(_)))
                .count();
            if !matches!(h.lines.last(), Some(Line::Context(_)))
                && h.old.saturating_add(n)
                    != *limit.get_or_insert_with(|| base.split_inclusive(|&b| b == b'\n').count())
            {
                return Err(fail());
            }
        }
        for line in &mut h.lines {
            if let Line::Add(data) = line {
                let newline = data.ends_with(b"\n");
                let body = data.strip_suffix(b"\n").unwrap_or(data);
                let good = body.trim_ascii_end();
                if good.len() < body.len() {
                    whitespace += 1;
                    if matches!(opts.whitespace.as_str(), "fix" | "strip") {
                        data.truncate(good.len());
                        if newline {
                            data.push(b'\n');
                        }
                    }
                }
            }
        }
    }
    if whitespace > 0 && opts.whitespace.starts_with("error") {
        return Err(invalid(format!(
            "{whitespace} lines add whitespace errors."
        )));
    }
    if whitespace > 0 && opts.whitespace != "nowarn" {
        eprintln!("warning: {whitespace} lines add whitespace errors.");
    }
    if opts.reject && file.old == file.new {
        let (data, failed) = puregit::patch::apply_with_rejects(base, &file.hunks, true)?;
        if !failed.is_empty() {
            let key = [path(file), b".rej"].concat();
            let mut out = [
                b"diff a/".as_slice(),
                path(file),
                b" b/",
                path(file),
                b"\t(rejected hunks)\n",
            ]
            .concat();
            for n in failed {
                let mut hunk = file.hunks[n].clone();
                eprintln!("error: patch failed: {name}:{}", hunk.old.saturating_add(1));
                if opts.reverse {
                    hunk.reverse();
                }
                out.extend(hunk.serialize());
            }
            if !is_safe_index_path(&key)
                || rejects
                    .insert(
                        key,
                        Some(Image {
                            mode: FileMode::Regular,
                            data: out,
                        }),
                    )
                    .is_some()
            {
                return Err(problem("invalid or duplicate reject path"));
            }
        }
        return Ok(data);
    }
    puregit::patch::apply(base, &file.hunks, true).map_err(|_| {
        let line = file.hunks.first().map_or(1, |h| h.old.saturating_add(1));
        problem(format!(
            "patch failed: {name}:{line}\nerror: {name}: patch does not apply"
        ))
    })
}

pub(super) type Images = BTreeMap<Vec<u8>, Option<Image>>;

#[derive(Default)]
struct Prepared {
    original: Images,
    ready: Images,
    rejects: Images,
    conflicts: threeway::Conflicts,
    mail_fallback: bool,
}

fn conflict(path: &[u8]) -> Fail {
    problem(format!("{}: does not match index", lossy(path)))
}

fn prepare(
    repo: Option<&Repository>,
    wd: Option<&WorkDir>,
    index: Option<&Index>,
    files: &mut [FilePatch],
    opts: &Options,
) -> Result<Prepared, Fail> {
    let mut state = Prepared::default();
    let algo = repo.map_or(HashAlgo::Sha1, Repository::algo);
    let mut original = Images::new();
    let mut result = Images::new();
    let mut paths = BTreeSet::new();
    for file in files.iter() {
        for p in [&file.old, &file.new].into_iter().flatten() {
            paths.insert(p.as_slice());
        }
    }
    let mut entries = BTreeMap::new();
    if let Some(index) = index {
        for entry in &index.entries {
            if !paths.contains(entry.path.as_slice()) {
                continue;
            }
            if entry.stage != 0 || entry.extended_flags & EXT_SKIP_WORKTREE != 0 {
                return Err(conflict(&entry.path));
            }
            if entry.extended_flags & EXT_INTENT_TO_ADD == 0 {
                entries.insert(entry.path.as_slice(), entry);
            }
        }
    }
    for p in &paths {
        let expected = entries.get(*p).map(|e| (e.mode, e.id));
        if expected.is_some_and(|(mode, _)| mode == 0o160000) {
            return Err(problem("cannot patch submodule contents"));
        }
        let content = if let Some(wd) = wd {
            let raw = read(wd, p)?;
            let work = raw
                .as_ref()
                .map(|image| -> Result<Image, Fail> {
                    let mode = image.mode;
                    let data = if let Some(repo) = repo
                        && mode != FileMode::Symlink
                    {
                        repo.convert_to_repository(p, &image.data, false)?
                    } else {
                        image.data.clone()
                    };
                    Ok(Image { mode, data })
                })
                .transpose()?;
            // Verify the normalized preimage by id. There is no need to
            // inflate a second copy of every tracked blob to compare it.
            if index.is_some()
                && work.as_ref().map(|image| {
                    (
                        mode_num(image.mode),
                        puregit::hash::hash_object(algo, ObjectType::Blob, &image.data),
                    )
                }) != expected
            {
                return Err(conflict(p));
            }
            original.insert(p.to_vec(), raw);
            work
        } else if let (Some(repo), Some((bits, id))) = (repo, expected) {
            let mode = FileMode::from_mode_bits(bits)?;
            Some(Image {
                mode,
                data: repo.history().read_typed(&id, ObjectType::Blob)?,
            })
        } else {
            None
        };
        result.insert(p.to_vec(), content);
    }
    let mut changed = BTreeSet::new();
    for file in files {
        if opts.verbose || opts.reject {
            eprintln!("Checking patch {}...", lossy(path(file)));
        }
        let old = file.old.clone();
        let new = file.new.clone();
        let prior = if let Some(p) = old.as_ref() {
            let prior = result[p]
                .as_ref()
                .ok_or_else(|| problem(format!("{}: No such file or directory", lossy(p))))?;
            if let Some(mode) = file.old_mode
                && (prior.mode == FileMode::Symlink) != (mode == FileMode::Symlink)
            {
                return Err(problem(format!("{}: wrong file type", lossy(p))));
            }
            Some(prior)
        } else {
            None
        };
        if old
            .iter()
            .chain(&new)
            .any(|p| state.conflicts.contains_key(p))
        {
            return Err(problem("cannot patch an unmerged path twice"));
        }
        let add_conflict =
            opts.threeway && old.is_none() && new.as_ref().is_some_and(|p| result[p].is_some());
        if let Some(p) = new.as_ref()
            && old.as_ref() != Some(p)
            && result[p].is_some()
            && !add_conflict
        {
            return Err(problem(format!(
                "{}: already exists in working directory",
                lossy(p)
            )));
        }
        let mode = file
            .new_mode
            .filter(|m| Some(*m) != file.old_mode)
            .or_else(|| prior.map(|i| i.mode))
            .unwrap_or(FileMode::Regular);
        if matches!(mode, FileMode::Gitlink | FileMode::Tree) {
            return Err(problem("unsupported patch mode"));
        }
        let base = prior.map_or(&[][..], |img| img.data.as_slice());
        let bytes = if opts.threeway
            && (add_conflict || (old == new && file.ids.is_some()))
            && let (Some(repo), Some(ours)) = (repo, result[path(file)].as_ref())
        {
            let same_base = !changed.contains(path(file))
                && entries.get(path(file)).is_some_and(|e| {
                    file.ids.as_ref().is_some_and(|(prefix, _)| {
                        prefix.len() >= 4 && e.id.to_hex().as_bytes().starts_with(prefix)
                    })
                });
            if same_base {
                let data = transform(file, opts, base, algo, &mut state.rejects)?;
                if !opts.quiet && opts.mail_base.is_none() {
                    eprintln!("Applied patch to '{}' cleanly.", lossy(path(file)));
                }
                data
            } else {
                threeway::apply(repo, file, ours, mode, opts, &mut state)?
            }
        } else {
            transform(file, opts, base, algo, &mut state.rejects)?
        };
        if new.is_none() && !bytes.is_empty() {
            return Err(problem("removal patch leaves file contents"));
        }
        if mode == FileMode::Symlink && new.is_some() && (bytes.is_empty() || bytes.contains(&0)) {
            return Err(problem("invalid symlink target"));
        }
        if !file.copy
            && let Some(p) = old
            && new.as_ref() != Some(&p)
        {
            changed.insert(p.clone());
            result.insert(p, None);
        }
        if let Some(p) = new {
            changed.insert(p.clone());
            result.insert(p, Some(Image { mode, data: bytes }));
        }
    }
    result.retain(|path, _| changed.contains(path));
    for (p, item) in &result {
        if parents(p)
            .any(|d| (item.is_some() && result.contains_key(d)) || state.rejects.contains_key(d))
        {
            return Err(problem("patch has overlapping file and directory paths"));
        }
    }
    for reject in state.rejects.keys() {
        if result.contains_key(reject)
            || parents(reject).any(|p| result.contains_key(p) || state.rejects.contains_key(p))
        {
            return Err(problem("reject path overlaps patch"));
        }
    }
    state.original = original;
    state.ready = result;
    Ok(state)
}

fn rollback<'a>(
    wd: &WorkDir,
    original: &Images,
    ready: &Images,
    paths: impl Iterator<Item = &'a Vec<u8>>,
) {
    for previous in paths {
        if read(wd, previous).is_ok_and(|v| v == ready[previous])
            && let Err(failure) = write(wd, previous, original[previous].as_ref())
        {
            eprintln!("error: could not restore {}: {failure:?}", lossy(previous));
        }
    }
}

fn worktree(wd: &WorkDir, original: &Images, ready: &Images) -> CmdResult {
    let mut written: Vec<&Vec<u8>> = Vec::new();
    // Put destinations in place before removing sources. Recheck preimages
    // and roll back installed files if publication fails part way through.
    for (path, image) in ready
        .iter()
        .filter(|(_, v)| v.is_some())
        .chain(ready.iter().filter(|(_, v)| v.is_none()))
    {
        let install = || -> CmdResult {
            if read(wd, path)? != original[path] {
                return Err(problem(format!("{} changed during apply", lossy(path))));
            }
            write(wd, path, image.as_ref())
        };
        if let Err(e) = install() {
            rollback(wd, original, ready, written.into_iter().rev());
            return Err(e);
        }
        written.push(path);
    }
    Ok(())
}

/// Publish prepared edits and restore preimages on a late lock failure.
pub(super) fn publish(
    wd: Option<&WorkDir>,
    original: &Images,
    ready: &Images,
    lock: Option<puregit::repository::IndexLock<'_>>,
) -> CmdResult {
    if let Some(wd) = wd {
        worktree(wd, original, ready)?;
    }
    if let Some(lock) = lock
        && let Err(e) = lock.publish()
    {
        if let Some(wd) = wd {
            rollback(wd, original, ready, ready.keys().rev());
        }
        return Err(e.into());
    }
    Ok(())
}

fn execute(
    repo: Option<&Repository>,
    opts: &Options,
    files: &mut [FilePatch],
) -> Result<Option<ObjectId>, Fail> {
    let cwd = repo.map(Cwd::of).transpose()?;
    let root = cwd
        .as_ref()
        .map(|c| c.root.clone())
        .unwrap_or(std::env::current_dir()?);
    let wd = if opts.cached {
        None
    } else {
        if repo.is_some_and(|r| r.work_tree().is_none()) {
            return Err("this operation must be run in a work tree".into());
        }
        let symlinks = repo
            .map(Repository::effective_config)
            .transpose()?
            .and_then(|cfg| cfg.get_bool("core", None, "symlinks"))
            .unwrap_or(cfg!(unix));
        Some(WorkDir::open(&root)?.with_symlinks(symlinks))
    };
    let indexed = if opts.index {
        Some(repo.ok_or("--index outside a repository")?)
    } else {
        None
    };
    let mut lock = if !opts.check {
        indexed.map(Repository::lock_index).transpose()?
    } else {
        None
    };
    let mut index = indexed.map(Repository::index).transpose()?;
    let mut snapshot = None;
    if let (Some(base), Some(repo), Some(index)) = (opts.mail_base, indexed, index.as_ref())
        && puregit::tree_builder::write_tree_from_index(repo.objects(), index)? != base
    {
        return Err("Dirty index: cannot apply patches".into());
    }
    let Prepared {
        mut original,
        mut ready,
        rejects,
        conflicts,
        ..
    } = prepare(repo, wd.as_ref(), index.as_ref(), files, opts)?;
    if opts.check {
        return Ok(None);
    }
    let rejected = !rejects.is_empty();
    // Git leaves the index as it was if any hunk was rejected.
    if !rejected
        && let (Some(repo), Some(index), Some(lock)) = (indexed, index.as_mut(), lock.as_mut())
    {
        index.entries.retain(|e| !ready.contains_key(&e.path));
        for (p, image) in &ready {
            if let Some(stages) = conflicts.get(p) {
                for (n, stage) in stages.iter().enumerate() {
                    if let Some(image) = stage {
                        let id = repo.write_object(ObjectType::Blob, &image.data)?;
                        let mut entry = puregit::checkout::fresh_entry(p, image.mode, id);
                        entry.stage = n as u8 + 1;
                        index.entries.push(entry);
                    }
                }
            } else if let Some(image) = image {
                let id = repo.write_object(ObjectType::Blob, &image.data)?;
                index
                    .entries
                    .push(puregit::checkout::fresh_entry(p, image.mode, id));
            }
        }
        index
            .entries
            .sort_by(|a, b| a.path.cmp(&b.path).then(a.stage.cmp(&b.stage)));
        for e in &index.entries {
            if parents(&e.path).any(|p| {
                index
                    .entries
                    .binary_search_by(|e| e.path.as_slice().cmp(p))
                    .is_ok()
            }) {
                return Err(problem("patch would create a file/directory conflict"));
            }
        }
        if opts.mail_base.is_some() && conflicts.is_empty() {
            snapshot = Some(puregit::tree_builder::write_tree_from_index(
                repo.objects(),
                index,
            )?);
        }
        lock.prepare(index)?;
    }
    if wd.is_some()
        && let Some(repo) = repo
    {
        for (path, image) in &mut ready {
            if let Some(image) = image
                && image.mode != FileMode::Symlink
            {
                image.data = repo.convert_to_work_tree(path, std::mem::take(&mut image.data))?;
            }
        }
    }
    let wd = if rejected && wd.is_none() {
        Some(WorkDir::open(&root)?)
    } else {
        wd
    };
    if rejected && let Some(wd) = &wd {
        if opts.cached {
            ready.clear();
        }
        for (name, image) in rejects {
            if wd.kind(&name)?.is_some() {
                return Err(problem(format!("{} already exists", lossy(&name))));
            }
            original.insert(name.clone(), None);
            ready.insert(name, image);
        }
    }
    if rejected {
        publish(wd.as_ref(), &original, &ready, None)?;
        return Err(Fail::Code(1, String::new()));
    }
    publish(wd.as_ref(), &original, &ready, lock)?;
    if !conflicts.is_empty() {
        if !opts.cached
            && let Some(repo) = repo
        {
            rerere::record(repo, opts.rerere)?;
        }
        if opts.mail_base.is_some() {
            return Err(problem("Failed to merge in the changes."));
        }
        if !opts.quiet {
            for p in conflicts.keys() {
                eprintln!("U {}", lossy(p));
            }
        }
        return Err(Fail::Code(1, String::new()));
    }
    Ok(snapshot)
}

/// Capture precisely the tree prepared under the index lock for this mail.
pub(super) fn mail(
    repo: &Repository,
    data: &[u8],
    base: ObjectId,
    options: &[String],
    fallback: Option<&str>,
    quiet: bool,
    rerere: Option<bool>,
) -> Result<ObjectId, Fail> {
    let (mut opts, _) = Options::parse(options)?;
    opts.quiet = quiet;
    opts.mail_base = Some(base);
    opts.rerere = rerere;
    if let Some(title) = fallback {
        opts.threeway = true;
        opts.mail_subject = Some(title.to_owned());
        threeway::configure(repo, &mut opts)?;
    }
    opts.index = true;
    let mut files = opts.parse_files(data)?;
    execute(Some(repo), &opts, &mut files)?.ok_or_else(|| "missing mail snapshot".into())
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let (mut opts, patches) = Options::parse(args)?;
    let repo = open_optional()?;
    if opts.threeway {
        threeway::configure(
            repo.as_ref().ok_or("--3way outside a repository")?,
            &mut opts,
        )?;
    }
    let mut files = Vec::new();
    for name in patches {
        let mut data = Vec::new();
        if name == "-" {
            std::io::stdin().read_to_end(&mut data)?;
        } else {
            bundle::input(Path::new(name))?.read_to_end(&mut data)?;
        }
        files.extend(opts.parse_files(&data)?);
    }
    if let Some(repo) = &repo {
        let cwd = Cwd::of(repo)?;
        if !cwd.prefix.is_empty() {
            files.retain(|f| {
                [&f.old, &f.new]
                    .into_iter()
                    .flatten()
                    .all(|p| p.starts_with(&cwd.prefix))
            });
        }
    }
    if opts.apply || opts.check || !(opts.stat || opts.numstat || opts.summary) {
        execute(repo.as_ref(), &opts, &mut files)?;
    }
    opts.reports(&files)
}
