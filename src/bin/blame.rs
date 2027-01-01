//! Pass unresolved lines to their parents. Skip the diff altogether for
//! unchanged blobs and only widen the tree comparison at a possible rename.
mod ignored;
mod movement;
use super::*;
use puregit::diff::{HunkOptions, Whitespace};
use std::io::Read;
use std::rc::Rc;

const SYN: &str = "[<options>] [-L <start>,<end>] [<rev>] [--] <file>";

#[derive(Default)]
struct Options {
    mode: Mode,
    reverse: bool,
    movement: movement::Detection,
    ignored: BTreeSet<ObjectId>,
    mark_ignored: bool,
    mark_unblamable: bool,
    first_parent: bool,
    no_follow: bool,
    email: bool,
    filename: bool,
    number: bool,
    root: bool,
    blank: bool,
    suppress: bool,
    abbrev: Option<usize>,
    default_abbrev: usize,
    long: bool,
    date: String,
    ranges: Vec<String>,
    contents: Option<String>,
    diff: HunkOptions,
}

#[derive(Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Normal,
    Annotate,
    Porcelain,
    Line,
    Incremental,
}

struct Source {
    id: ObjectId,
    commit: Commit,
    path: Vec<u8>,
    blob: ObjectId,
}

struct Origin {
    source: Source,
    boundary: bool,
    previous: Option<(ObjectId, Vec<u8>)>,
}

#[derive(Clone, Copy)]
struct Line {
    final_line: usize,
    source: usize,
    ignored: bool,
    unblamable: bool,
}

struct Task {
    source: Source,
    bytes: Rc<Vec<u8>>,
    lines: Vec<Line>,
}

struct Block {
    origin: Rc<Origin>,
    first: Line,
    count: usize,
}

fn lookup(repo: &Repository, root: ObjectId, path: &[u8]) -> Result<Option<ObjectId>, Fail> {
    let mut entry = (FileMode::Tree, root);
    for part in path.split(|&c| c == b'/') {
        if entry.0 != FileMode::Tree {
            return Ok(None);
        }
        let Object::Tree(tree) = repo.read_object(&entry.1)? else {
            return Err("expected a tree".into());
        };
        let Some(e) = tree.get(part) else {
            return Ok(None);
        };
        entry = (e.mode, e.id);
    }
    Ok((!matches!(entry.0, FileMode::Tree | FileMode::Gitlink)).then_some(entry.1))
}

fn lines_from_bytes(data: &[u8]) -> Vec<&[u8]> {
    data.split_inclusive(|&c| c == b'\n').collect()
}

fn blob(repo: &Repository, id: &ObjectId) -> Result<Rc<Vec<u8>>, Fail> {
    Ok(Rc::new(repo.history().read_typed(id, ObjectType::Blob)?))
}

// Transfer every line that aligns with the parent, using a linear pass over
// sorted source positions and zero-based edit ranges.
fn pass(pending: &mut Vec<Line>, edits: &[puregit::diff::Edit]) -> Vec<Line> {
    let mut inherited = Vec::new();
    let mut edits = edits.iter().peekable();
    let (mut before, mut after) = (0, 0);
    pending.retain(|line| {
        while let Some(edit) = edits.peek() {
            if edit.new.end > line.source {
                break;
            }
            (before, after) = (edit.old.end, edit.new.end);
            edits.next();
        }
        if edits
            .peek()
            .is_some_and(|edit| edit.new.contains(&line.source))
        {
            return true;
        }
        inherited.push(Line {
            source: before + (line.source - after),
            ..*line
        });
        false
    });
    inherited
}

fn groups(blocks: &mut Vec<Block>, origin: Origin, lines: &[Line]) {
    let origin = Rc::new(origin);
    for group in lines.chunk_by(|a, b| {
        a.source + 1 == b.source
            && a.final_line + 1 == b.final_line
            && a.ignored == b.ignored
            && a.unblamable == b.unblamable
    }) {
        blocks.push(Block {
            origin: origin.clone(),
            first: group[0],
            count: group.len(),
        });
    }
}

// Only the children inside the requested range can inherit a line. Walk
// back from the tip once, then follow these edges from the starting file.
fn children(
    repo: &Repository,
    start: ObjectId,
    tip: ObjectId,
    first_parent: bool,
    shallow: &BTreeSet<ObjectId>,
) -> Result<BTreeMap<ObjectId, Vec<ObjectId>>, Fail> {
    let graph = repo.commit_graph().ok().flatten();
    let mut edges = BTreeMap::<ObjectId, Vec<ObjectId>>::new();
    let mut seen = BTreeSet::new();
    let mut todo = std::collections::VecDeque::from([tip]);
    while let Some(id) = todo.pop_front() {
        if !seen.insert(id) || id == start || shallow.contains(&id) {
            continue;
        }
        let parents = if let Some(g) = &graph
            && let Some(pos) = g.position_of(&id)
        {
            g.parents_at(pos)
        } else {
            read_commit(repo, &id)?.parents
        };
        for parent in parents {
            edges.entry(parent).or_default().push(id);
            todo.push_back(parent);
            if first_parent {
                break;
            }
        }
    }
    if first_parent && !seen.contains(&start) {
        return Err(
            "--reverse --first-parent together require range along first-parent chain".into(),
        );
    }
    Ok(edges)
}

fn trace(
    repo: &Repository,
    opts: &Options,
    initial: Task,
    stop: Option<ObjectId>,
    mut discovered: impl FnMut(&[Block]) -> CmdResult,
) -> Result<Vec<Block>, Fail> {
    let mut settings = DiffOpts::porcelain(repo)?;
    settings.renames = true;
    settings.detect.copies = false;
    let differ = Differ::new(repo, settings);
    let shallow: BTreeSet<_> = repo.shallow()?.into_iter().collect();
    let start = initial.source.id;
    let forward = if opts.reverse {
        Some(children(
            repo,
            start,
            stop.ok_or("missing range end")?,
            opts.first_parent,
            &shallow,
        )?)
    } else {
        None
    };
    let graph = if !opts.reverse
        && repo
            .effective_config()?
            .get_bool("commitgraph", None, "readchangedpaths")
            != Some(false)
    {
        repo.commit_graph()
            .ok()
            .flatten()
            .filter(|g| g.has_changed_paths())
    } else {
        None
    };
    let mut todo = vec![initial];
    let mut blocks = Vec::new();
    while let Some(Task {
        mut source,
        bytes,
        mut lines,
    }) = todo.pop()
    {
        if lines.is_empty() {
            continue;
        }
        // A negative changed-path filter guarantees the same blob in
        // parent one. Cross an entire run before opening another commit.
        if let Some(graph) = &graph {
            let mut id = source.id;
            for _ in 0..graph.len() {
                if stop == Some(id) || shallow.contains(&id) {
                    break;
                }
                let Some(pos) = graph.position_of(&id) else {
                    break;
                };
                if graph.may_change_path(pos, &source.path) {
                    break;
                }
                let Some(parent) = graph.parents_at(pos).first().copied() else {
                    break;
                };
                id = parent;
            }
            if id != source.id {
                source.id = id;
                source.commit = read_commit(repo, &id)?;
            }
        }
        let (neighbors, boundary) = if let Some(edges) = &forward {
            (
                edges.get(&source.id).map_or(&[][..], Vec::as_slice),
                start == source.id,
            )
        } else if shallow.contains(&source.id)
            || stop == Some(source.id)
            || source.commit.parents.is_empty()
        {
            (&[][..], !opts.root || stop.is_some())
        } else {
            (source.commit.parents.as_slice(), false)
        };
        let mut parents = Vec::new();
        let mut copy_parents = Vec::new();
        for &id in neighbors {
            let commit = read_commit(repo, &id)?;
            let mut path = source.path.clone();
            let mut previous = if !source.id.is_zero() && source.commit.tree == commit.tree {
                Some(source.blob)
            } else {
                lookup(repo, commit.tree, &path)?
            };
            if previous.is_none() && !opts.no_follow && !source.id.is_zero() {
                let changes = differ.trees(
                    Some(commit.tree),
                    Some(source.commit.tree),
                    &Pathspec::default(),
                )?;
                if let Some(rename) = changes
                    .into_iter()
                    .find(|c| c.path == path && c.from.is_some())
                {
                    path = rename.old_path().to_vec();
                    previous = rename.old.map(|side| side.1);
                }
            }
            if opts.movement.copies > 0 {
                copy_parents.push(movement::Parent {
                    id,
                    tree: commit.tree,
                    path: previous.map(|_| path.clone()),
                });
            }
            if let Some(blob) = previous {
                parents.push(Source {
                    id,
                    commit,
                    path,
                    blob,
                });
            }
            if opts.first_parent || previous == Some(source.blob) {
                break;
            }
        }
        if let Some(i) = parents.iter().position(|p| p.blob == source.blob) {
            todo.push(Task {
                source: parents.swap_remove(i),
                bytes,
                lines,
            });
            continue;
        }
        let previous = parents.first().map(|p| (p.id, p.path.clone()));
        let ignore = !parents.is_empty() && opts.ignored.contains(&source.id);
        let data = if parents.is_empty() && copy_parents.is_empty() {
            Vec::new()
        } else {
            lines_from_bytes(&bytes)
        };
        let mut comparisons = Vec::new();
        for parent in parents {
            if lines.is_empty() {
                break;
            }
            let old = blob(repo, &parent.blob)?;
            let edits = puregit::diff::edits(&lines_from_bytes(&old), &data, &opts.diff);
            let inherited = pass(&mut lines, &edits);
            let task = Task {
                source: parent,
                bytes: old,
                lines: inherited,
            };
            if ignore || opts.movement.within.is_some() {
                comparisons.push((task, if ignore { edits } else { vec![] }));
            } else if !task.lines.is_empty() {
                todo.push(task);
            }
        }
        for (mut parent, edits) in comparisons {
            if ignore && !lines.is_empty() {
                ignored::reassign(&mut lines, &mut parent, &data, &edits);
            }
            movement::within(&mut lines, &mut parent, &data, opts)?;
            if !parent.lines.is_empty() {
                todo.push(parent);
            }
        }
        if !copy_parents.is_empty() && !lines.is_empty() {
            movement::across(
                repo,
                opts,
                &source,
                &copy_parents,
                &mut lines,
                &data,
                &mut todo,
            )?;
        }
        if ignore {
            for line in &mut lines {
                line.unblamable = true;
            }
        }
        if !lines.is_empty() {
            groups(
                &mut blocks,
                Origin {
                    source,
                    boundary,
                    previous,
                },
                &lines,
            );
            if opts.mode == Mode::Incremental {
                discovered(&blocks)?;
                blocks.clear();
            }
        }
    }
    if opts.mode != Mode::Incremental {
        blocks.sort_by_key(|b| b.first.final_line);
        // Multiple sides of a merge can converge on the same source range.
        let mut merged: Vec<Block> = Vec::new();
        for b in blocks {
            if let Some(prior) = merged.last_mut()
                && prior.origin.source.id == b.origin.source.id
                && prior.origin.source.path == b.origin.source.path
                && prior.first.ignored == b.first.ignored
                && prior.first.unblamable == b.first.unblamable
                && prior.first.source + prior.count == b.first.source
                && prior.first.final_line + prior.count == b.first.final_line
            {
                prior.count += b.count;
            } else {
                merged.push(b);
            }
        }
        return Ok(merged);
    }
    Ok(blocks)
}

fn selected(
    repo: &Repository,
    data: &[&[u8]],
    ranges: &[String],
    path: &[u8],
) -> Result<Vec<Line>, Fail> {
    let mut chosen = vec![ranges.is_empty(); data.len()];
    let mut driver = diff_driver::Driver::default();
    if ranges
        .iter()
        .any(|s| s.trim_start_matches('^').starts_with(':'))
        && let puregit::lfs::attributes::AttributeValue::Value(name) =
            repo.attributes_for([path])?.get(path, "diff")
    {
        driver = diff_driver::Driver::load(repo, &lossy(&name))?;
    }
    let mut next = 0;
    for range in ranges {
        if let Some(pattern) = range.trim_start_matches('^').strip_prefix(':') {
            let from = if range.starts_with('^') { 0 } else { next };
            let re = search::Syntax::Basic.compile(pattern, false)?;
            let is_function = |line: &&[u8]| driver.heading(line).is_some();
            let first = data
                .iter()
                .enumerate()
                .skip(from)
                .find(|(_, line)| is_function(line) && re.is_match(line))
                .map(|(n, _)| n)
                .ok_or_else(|| Fail::Fatal(format!("no match for {range}")))?;
            next = data[first + 1..]
                .iter()
                .position(is_function)
                .map_or(data.len(), |i| first + 1 + i);
            chosen[first..next].fill(true);
            continue;
        }
        let bad = || usage("blame", SYN);
        let locate = |s: &str, default: usize, from: usize| -> Result<usize, Fail> {
            if s.is_empty() {
                return Ok(default);
            }
            let (s, from) = s.strip_prefix('^').map_or((s, from), |s| (s, 0));
            if let Some(re) = s.strip_prefix('/').and_then(|p| p.strip_suffix('/')) {
                let re = search::Syntax::Basic.compile(re, false)?;
                return data
                    .iter()
                    .enumerate()
                    .skip(from)
                    .find(|(_, l)| re.is_match(l))
                    .map(|(n, _)| n + 1)
                    .ok_or_else(|| Fail::Fatal(format!("no match for {s}")));
            }
            s.parse::<usize>().map_err(|_| bad())
        };
        let (a, b) = range.split_once(',').unwrap_or((range, ""));
        let mut start = locate(a, 1, next)?.max(1);
        let mut end = if let Some(n) = b.strip_prefix('+') {
            start.saturating_add(
                n.parse::<usize>()
                    .map_err(|_| bad())?
                    .checked_sub(1)
                    .ok_or_else(bad)?,
            )
        } else if let Some(n) = b.strip_prefix('-') {
            let last = start;
            start = start
                .saturating_sub(
                    n.parse::<usize>()
                        .map_err(|_| bad())?
                        .checked_sub(1)
                        .ok_or_else(bad)?,
                )
                .max(1);
            last
        } else {
            locate(b, data.len(), start)?
        };
        if end == 0 {
            end = data.len();
        }
        if end < start {
            std::mem::swap(&mut start, &mut end);
        }
        if start > data.len() || start == 0 {
            return Err(format!("file {} has only {} lines", lossy(path), data.len()).into());
        }
        next = end.min(data.len());
        chosen[start - 1..next].fill(true);
    }
    Ok(chosen
        .into_iter()
        .enumerate()
        .filter(|(_, keep)| *keep)
        .map(|(i, _)| Line {
            final_line: i,
            source: i,
            ignored: false,
            unblamable: false,
        })
        .collect())
}

fn start(
    repo: &Repository,
    opts: &Options,
    path: Vec<u8>,
    rev: Option<&str>,
) -> Result<(Source, Rc<Vec<u8>>), Fail> {
    let id = resolve_commit(repo, rev.unwrap_or("HEAD"))?;
    let commit = read_commit(repo, &id)?;
    let file = lookup(repo, commit.tree, &path)?;
    if rev.is_some() {
        if opts.contents.is_some() {
            return Err("cannot use --contents with final commit object name".into());
        }
        let oid = file.ok_or_else(|| format!("no such path {} in {}", lossy(&path), id))?;
        let bytes = blob(repo, &oid)?;
        return Ok((
            Source {
                id,
                commit,
                path,
                blob: oid,
            },
            bytes,
        ));
    }
    if file.is_none() && repo.index()?.get(&path).is_none() {
        return Err(format!("no such path '{}' in HEAD", lossy(&path)).into());
    }
    let mut who = repo.signature_now();
    let (content, desc) = if let Some(name) = &opts.contents {
        who.name = b"External file (--contents)".to_vec();
        who.email = b"external.file".to_vec();
        let mut data = Vec::new();
        let desc = if name == "-" {
            std::io::stdin().read_to_end(&mut data)?;
            "standard input".to_owned()
        } else {
            bundle::input(Path::new(name))?.read_to_end(&mut data)?;
            name.clone()
        };
        (repo.convert_to_repository(&path, &data, false)?, desc)
    } else {
        let root = repo
            .work_tree()
            .ok_or("this operation must be run in a work tree")?;
        let entry = WorkDir::open(root)?
            .read(&path)?
            .ok_or_else(|| format!("cannot stat path '{}'", lossy(&path)))?;
        who.name = b"Not Committed Yet".to_vec();
        who.email = b"not.committed.yet".to_vec();
        let content = if entry.mode == FileMode::Symlink {
            entry.content
        } else {
            repo.convert_to_repository(&path, &entry.content, false)?
        };
        (content, lossy(&path).into_owned())
    };
    let oid = puregit::hash::hash_object(repo.algo(), ObjectType::Blob, &content);
    let fake = Commit {
        tree: commit.tree,
        parents: vec![id],
        author: who.clone(),
        committer: who,
        extra_headers: vec![],
        message: format!("Version of {} from {desc}", lossy(&path)).into_bytes(),
    };
    Ok((
        Source {
            id: ObjectId::zero(repo.algo()),
            commit: fake,
            path,
            blob: oid,
        },
        Rc::new(content),
    ))
}

fn date(sig: &Signature, format: &str) -> Result<String, Fail> {
    let iso = fmt_date_iso(sig);
    Ok(match format {
        "short" => iso[..10].to_owned(),
        "unix" => sig.time.to_string(),
        "raw" => format!("{} {}", sig.time, lossy(&sig.tz)),
        "default" => format!("{:<30}", fmt_date(sig)),
        "iso" | "iso8601" => iso,
        "iso-strict" | "iso8601-strict" => {
            let mut stamp = iso[..19].replace(' ', "T");
            if sig.tz == b"+0000" {
                stamp.push('Z');
            } else {
                let mut tz = lossy(&sig.tz).into_owned();
                if tz.len() == 5 && tz.is_ascii() {
                    tz.insert(3, ':');
                }
                stamp.push_str(&tz);
            }
            format!("{stamp:<25}")
        }
        _ => return Err(format!("unknown date format {format}").into()),
    })
}

fn porcelain(
    blocks: &[Block],
    data: &[&[u8]],
    opts: &Options,
    map: &puregit::mailmap::Mailmap,
    seen: &mut BTreeSet<ObjectId>,
) -> CmdResult {
    let mode = &opts.mode;
    let incremental = *mode == Mode::Incremental;
    let mut paths = BTreeMap::new();
    let mut multiple = BTreeSet::new();
    if *mode == Mode::Porcelain && opts.movement.copies > 0 {
        for block in blocks {
            let src = &block.origin.source;
            if paths
                .insert(src.id, &src.path)
                .is_some_and(|old| *old != src.path)
            {
                multiple.insert(src.id);
            }
        }
    }
    let mut out = Vec::new();
    for block in blocks {
        let Source {
            id, commit, path, ..
        } = &block.origin.source;
        for i in 0..block.count {
            let final_line = block.first.final_line + i;
            write!(
                out,
                "{} {} {}",
                id,
                block.first.source + i + 1,
                final_line + 1
            )?;
            if i == 0 {
                write!(out, " {}", block.count)?;
            }
            out.push(b'\n');
            let details = *mode == Mode::Line || seen.insert(*id);
            if details {
                for (field, who) in [("author", &commit.author), ("committer", &commit.committer)] {
                    let (name, email) = map.resolve(&who.name, &who.email);
                    write!(out, "{field} ")?;
                    out.extend(name);
                    write!(out, "\n{field}-mail <")?;
                    out.extend(email);
                    write!(out, ">\n{field}-time {}\n{field}-tz ", who.time)?;
                    out.extend(&who.tz);
                    out.push(b'\n');
                }
                out.extend(b"summary ");
                out.extend(subject_bytes(&commit.message));
                out.push(b'\n');
                if block.origin.boundary {
                    out.extend(b"boundary\n");
                }
            }
            if details || incremental || (i == 0 && multiple.contains(id)) {
                if let Some((previous, path)) = &block.origin.previous {
                    writeln!(out, "previous {previous} {}", quote_path(path))?;
                }
                writeln!(out, "filename {}", quote_path(path))?;
            }
            if incremental {
                break;
            }
            if block.first.ignored && opts.mark_ignored {
                out.extend(b"ignored\n");
            }
            if block.first.unblamable && opts.mark_unblamable {
                out.extend(b"unblamable\n");
            }
            out.push(b'\t');
            out.extend(data[final_line]);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            if out.len() >= 64 * 1024 {
                emit(&out);
                out.clear();
            }
        }
    }
    emit(&out);
    Ok(())
}

fn marks(b: &Block, opts: &Options) -> impl Iterator<Item = char> {
    [
        (b.origin.boundary && !opts.blank && opts.mode != Mode::Annotate).then_some('^'),
        (b.first.unblamable && opts.mark_unblamable).then_some('*'),
        (b.first.ignored && opts.mark_ignored).then_some('?'),
    ]
    .into_iter()
    .flatten()
}

fn display(
    repo: &Repository,
    path: &[u8],
    opts: &Options,
    blocks: &[Block],
    data: &[&[u8]],
    map: &puregit::mailmap::Mailmap,
) -> CmdResult {
    let mut labels = BTreeMap::new();
    let mut show_path = opts.filename;
    let (mut author_width, mut file_width, mut original_width, mut final_width) = (0, 0, 0, 0);
    let mut abbrev = opts.abbrev.unwrap_or(opts.default_abbrev);
    let mut max_marks = 0;
    for b in blocks {
        max_marks = max_marks.max(marks(b, opts).count());
        let s = &b.origin.source;
        show_path |= s.path != path;
        file_width = file_width.max(lossy(&s.path).chars().count());
        original_width = original_width.max((b.first.source + b.count).to_string().len());
        final_width = final_width.max((b.first.final_line + b.count).to_string().len());
        if let std::collections::btree_map::Entry::Vacant(slot) = labels.entry(s.id) {
            let author = &s.commit.author;
            let (name, email) = map.resolve(&author.name, &author.email);
            let person = if opts.email {
                format!("<{}>", lossy(email))
            } else {
                lossy(name).into_owned()
            };
            author_width = author_width.max(person.chars().count());
            let stamp = date(author, &opts.date)?;
            if opts.abbrev.is_none() && !opts.long {
                abbrev = abbrev_len(repo, &s.id, abbrev).len();
            }
            slot.insert((person, stamp));
        }
    }
    // Git 2.56 reserves only as many columns as the widest visible prefix.
    let full = repo.algo().hex_len();
    let width = if opts.long || abbrev == 0 {
        full
    } else {
        abbrev.clamp(4, full).saturating_add(max_marks).min(full)
    };
    let mut out = Vec::new();
    for b in blocks {
        let s = &b.origin.source;
        let (person, stamp) = &labels[&s.id];
        let mut mark: String = marks(b, opts).collect();
        let remaining = width - mark.len();
        if b.origin.boundary && opts.blank {
            mark.push_str(&" ".repeat(remaining));
        } else {
            mark.push_str(&s.id.to_hex_short(remaining));
        }
        for i in 0..b.count {
            let n = b.first.final_line + i + 1;
            if opts.mode == Mode::Annotate {
                write!(out, "{mark}\t({person:>10}\t{stamp}\t{n})")?;
            } else {
                write!(out, "{mark} ")?;
                if show_path {
                    write!(out, "{:<file_width$} ", lossy(&s.path))?;
                }
                if opts.number {
                    write!(out, "{:>original_width$} ", b.first.source + i + 1)?;
                }
                if !opts.suppress {
                    write!(out, "({person:<author_width$} {stamp} ")?;
                }
                write!(out, "{n:>final_width$}) ")?;
            }
            out.extend(data[n - 1]);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            if out.len() >= 64 * 1024 {
                emit(&out);
                out.clear();
            }
        }
    }
    emit(&out);
    Ok(())
}

pub(super) fn run(args: &[String], annotate: bool) -> CmdResult {
    let bad = || usage("blame", SYN);
    let repo = open_here()?;
    let config = repo.effective_config()?;
    let setting = |name| config.get_bool("blame", None, name).unwrap_or(false);
    let mut opts = Options {
        mode: if annotate {
            Mode::Annotate
        } else {
            Mode::Normal
        },
        root: setting("showroot"),
        blank: setting("blankboundary"),
        mark_ignored: setting("markignoredlines"),
        mark_unblamable: setting("markunblamablelines"),
        email: setting("showemail"),
        date: config.get("blame", None, "date").unwrap_or("iso").into(),
        ..Options::default()
    };
    let mut args = args.iter().map(String::as_str);
    let mut files = Vec::new();
    let mut rev = None;
    let mut ignore_files = config.get_all("blame", None, "ignorerevsfile");
    let mut ignore_revs = Vec::new();
    while let Some(arg) = args.next() {
        let (key, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let mut value = || attached.or_else(|| args.next()).ok_or_else(bad);
        match key {
            "--" => {
                if files.len() > 1 {
                    return Err(bad());
                }
                rev = files.pop();
                files.extend(args);
                break;
            }
            "--contents" => opts.contents = Some(value()?.into()),
            "--reverse" => opts.reverse = true,
            "--ignore-rev" => ignore_revs.push(value()?),
            "--no-ignore-rev" => ignore_revs.clear(),
            "--ignore-revs-file" => ignore_files.push(value()?),
            "--no-ignore-revs-file" => ignore_files.clear(),
            "--first-parent" => opts.first_parent = true,
            "--no-follow" => opts.no_follow = true,
            "--follow" => opts.no_follow = false,
            "--no-progress" => (),
            "-b" => opts.blank = true,
            "--root" => opts.root = true,
            "--no-root" => opts.root = false,
            "-c" => opts.mode = Mode::Annotate,
            "-p" | "--porcelain" => opts.mode = Mode::Porcelain,
            "--line-porcelain" => opts.mode = Mode::Line,
            "--incremental" => opts.mode = Mode::Incremental,
            _ if arg.starts_with("-C") || arg.starts_with("-M") => opts.movement.parse(arg),
            "-w" => opts.diff.whitespace = Whitespace::All,
            "--diff-algorithm" => {
                opts.diff.algorithm = puregit::diff::Algorithm::parse(value()?).ok_or_else(bad)?
            }
            "-e" | "--show-email" => opts.email = true,
            "--no-show-email" => opts.email = false,
            "-n" | "--show-number" => opts.number = true,
            "-f" | "--show-name" => opts.filename = true,
            "-l" => opts.long = true,
            "--no-abbrev" => opts.abbrev = Some(0),
            "-s" => opts.suppress = true,
            "-t" => opts.date = "raw".into(),
            "--date" => opts.date = value()?.into(),
            "--abbrev" => opts.abbrev = attached.map(str::parse).transpose().map_err(|_| bad())?,
            "-L" => opts.ranges.push(value()?.into()),
            _ if arg.starts_with("-L") => opts.ranges.push(arg[2..].into()),
            _ if arg.starts_with('-') => return Err(unknown_option("blame", arg, SYN)),
            _ => files.push(arg),
        }
    }
    opts.default_abbrev = config
        .get("core", None, "abbrev")
        .and_then(|value| {
            if status_bool(value) == Some(false) {
                Some(repo.algo().hex_len())
            } else {
                value.parse().ok()
            }
        })
        .unwrap_or(7);
    if files.len() == 2 && rev.is_none() {
        rev = Some(files.remove(0));
    }
    if files.len() != 1 {
        return Err(bad());
    }
    opts.ignored = ignored::load(&repo, &ignore_files, &ignore_revs)?;
    let path = Cwd::of(&repo)?.spec(files[0])?;
    let mut stop = None;
    if opts.reverse {
        if opts.contents.is_some() {
            return Err("--contents and --reverse do not blend well.".into());
        }
        let range = rev.ok_or("No commit to dig up from?")?;
        let (a, b) = range.split_once("..").unwrap_or((range, "HEAD"));
        let a = if a.is_empty() { "HEAD" } else { a };
        let b = if b.is_empty() { "HEAD" } else { b };
        stop = Some(resolve_commit(&repo, b)?);
        if range.contains("..") && stop == Some(resolve_commit(&repo, a)?) {
            return Err(format!("More than one commit to dig up from, {a} and {b}?").into());
        }
        rev = Some(a);
    } else if let Some((a, b)) = rev.and_then(|r| r.split_once("..")) {
        stop = Some(resolve_commit(
            &repo,
            if a.is_empty() { "HEAD" } else { a },
        )?);
        rev = Some(if b.is_empty() { "HEAD" } else { b });
    }
    let (source, bytes) = start(&repo, &opts, path.clone(), rev)?;
    let data = lines_from_bytes(&bytes);
    let lines = selected(&repo, &data, &opts.ranges, &path)?;
    let map = mailmap::load(&repo)?;
    let mut seen = BTreeSet::new();
    let mut output = |blocks: &[Block]| porcelain(blocks, &data, &opts, &map, &mut seen);
    let blocks = trace(
        &repo,
        &opts,
        Task {
            source,
            bytes: bytes.clone(),
            lines,
        },
        stop,
        &mut output,
    )?;
    if matches!(opts.mode, Mode::Normal | Mode::Annotate) {
        display(&repo, &path, &opts, &blocks, &data, &map)
    } else {
        output(&blocks)
    }
}
