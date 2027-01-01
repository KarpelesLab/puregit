//! Byte-oriented search of regular files in a worktree, index or tree.
use super::*;
use regex::bytes::Regex;
use search::Syntax;

#[derive(Default)]
struct Options {
    numbers: bool,
    column: bool,
    names: Option<bool>,
    count: bool,
    quiet: bool,
    nul: bool,
    full: bool,
    hide: bool,
    heading: bool,
    separate: bool,
    only: bool,
    invert: bool,
    all: bool,
    word: bool,
    text: bool,
    ignore_binary: bool,
    before: usize,
    after: usize,
    limit: Option<usize>,
    quote: bool,
}

struct Search {
    opts: Options,
    patterns: Vec<Regex>,
    colors: color::Palette,
    found: bool,
    printed: bool,
}

impl Search {
    fn matches(&self, line: &[u8]) -> Option<(usize, usize)> {
        self.patterns
            .iter()
            .filter_map(|r| r.find(line))
            .min_by_key(|m| (m.start(), std::cmp::Reverse(m.end())))
            .map(|m| (m.start(), m.end()))
    }

    fn ranges(&self, line: &[u8]) -> Vec<(usize, usize)> {
        let mut ranges: Vec<_> = self
            .patterns
            .iter()
            .flat_map(|p| p.find_iter(line))
            .filter(|m| !m.is_empty())
            .map(|m| (m.start(), m.end()))
            .collect();
        ranges.sort_by_key(|&(a, b)| (a, std::cmp::Reverse(b)));
        ranges
    }

    fn file(&mut self, name: &[u8], data: &[u8], out: &mut impl Write) -> CmdResult {
        let opts = &self.opts;
        let colors = &self.colors;
        let delim = |out: &mut dyn Write, byte: u8| -> std::io::Result<()> {
            if byte == 0 {
                out.write_all(&[0])
            } else {
                colors.write(out, "separator", &[byte])
            }
        };
        let binary = !opts.text && puregit::diff::is_binary(data);
        if (binary && opts.ignore_binary) || opts.limit == Some(0) {
            return Ok(());
        }
        // Most files have no match. Scan the bytes in one pass before
        // splitting lines, avoiding per-line matching in that case.
        if !opts.invert
            && opts.names != Some(false)
            && !data.is_empty()
            && self.patterns.iter().all(|p| !p.is_match(data))
        {
            return Ok(());
        }
        if opts.all && !self.patterns.iter().all(|p| p.is_match(data)) {
            return Ok(());
        }
        let name = if opts.nul {
            name.to_vec()
        } else {
            quote_path_bytes(name, opts.quote)
        };
        let end = if opts.nul { b'\0' } else { b'\n' };
        let colon = if opts.nul { b'\0' } else { b':' };
        let mut hits = 0usize;
        let mut recent = std::collections::VecDeque::new();
        let mut last: Option<usize> = None;
        let mut trailing = 0;
        let mut started = false;
        for (i, raw) in data.split_inclusive(|b| *b == b'\n').enumerate() {
            let line = raw.strip_suffix(b"\n").unwrap_or(raw);
            let limit = opts.limit.is_some_and(|limit| hits >= limit);
            if limit && trailing == 0 {
                break;
            }
            let span = self.matches(line);
            let hit = !limit && opts.invert != span.is_some();
            if hit {
                hits += 1;
                if opts.names.is_some() || opts.quiet || (binary && !opts.count) {
                    break;
                }
            }
            if opts.count || opts.names.is_some() || opts.quiet {
                continue;
            }
            if !hit && trailing == 0 {
                if opts.before != 0 {
                    if recent.len() == opts.before {
                        recent.pop_front();
                    }
                    recent.push_back((i, line));
                }
                continue;
            }
            if !started {
                if self.printed {
                    if opts.separate {
                        writeln!(out)?;
                    } else if opts.before != 0 || opts.after != 0 {
                        colors.write(out, "separator", b"--")?;
                        writeln!(out)?;
                    }
                }
                if opts.heading && !opts.hide {
                    colors.write(out, "filename", &name)?;
                    out.write_all(&[end])?;
                }
                started = true;
                self.printed = true;
            }
            if hit
                && (opts.before != 0 || opts.after != 0)
                && last.is_some_and(|prev| prev + 1 < i - recent.len())
            {
                colors.write(out, "separator", b"--")?;
                writeln!(out)?;
            }
            let mut print = |at: usize, column: Option<usize>, text: &[u8]| -> CmdResult {
                let separator = if column.is_some() || opts.nul {
                    colon
                } else {
                    b'-'
                };
                if !opts.hide && !opts.heading {
                    colors.write(out, "filename", &name)?;
                    delim(out, separator)?;
                }
                if opts.numbers {
                    if colors.active() {
                        colors.write(out, "linenumber", (at + 1).to_string().as_bytes())?;
                    } else {
                        write!(out, "{}", at + 1)?;
                    }
                    delim(out, separator)?;
                }
                if opts.column
                    && let Some(column) = column
                {
                    if colors.active() {
                        colors.write(out, "column", (column + 1).to_string().as_bytes())?;
                    } else {
                        write!(out, "{}", column + 1)?;
                    }
                    delim(out, separator)?;
                }
                if !colors.active() {
                    out.write_all(text)?;
                } else if opts.only && column.is_some() {
                    colors.write(out, "matchSelected", text)?;
                } else {
                    let (normal, hit) = if column.is_some() {
                        ("selected", "matchSelected")
                    } else {
                        ("context", "matchContext")
                    };
                    let mut offset = 0;
                    for (a, b) in self.ranges(text) {
                        if a >= offset {
                            colors.write(out, normal, &text[offset..a])?;
                            colors.write(out, hit, &text[a..b])?;
                            offset = b;
                        }
                    }
                    colors.write(out, normal, &text[offset..])?;
                }
                writeln!(out)?;
                Ok(())
            };
            for (at, context) in recent.drain(..) {
                print(at, None, context)?;
            }
            if hit {
                trailing = opts.after;
                if opts.only {
                    let mut offset = 0;
                    for (a, b) in self.ranges(line) {
                        if a >= offset {
                            print(i, Some(a), &line[a..b])?;
                            offset = b;
                        }
                    }
                } else {
                    print(i, Some(span.map_or(0, |s| s.0)), line)?;
                }
            } else {
                trailing -= 1;
                print(i, None, line)?;
            }
            last = Some(i);
        }
        if let Some(positive) = opts.names {
            if positive != (hits != 0) {
                return Ok(());
            }
            self.found = true;
            if !opts.quiet {
                colors.write(out, "filename", &name)?;
                out.write_all(&[end])?;
            }
        } else if hits != 0 {
            self.found = true;
            if opts.quiet {
                return Ok(());
            }
            if opts.count {
                if !opts.hide {
                    colors.write(out, "filename", &name)?;
                    delim(out, colon)?;
                }
                writeln!(out, "{hits}")?;
            } else if binary {
                out.write_all(b"Binary file ")?;
                colors.write(out, "filename", &name)?;
                writeln!(out, " matches")?;
            }
        }
        Ok(())
    }
}

pub(super) fn run(args: &[Vec<u8>]) -> CmdResult {
    let repo = open_here()?;
    let cwd = Cwd::of(&repo)?;
    let mut patterns = Vec::new();
    let mut trees = Vec::new();
    let mut paths = Vec::new();
    let mut only_paths = false;
    let (mut cached, mut untracked, mut ignored) = (false, false, false);
    let (mut syntax, mut insensitive) = (Syntax::Basic, false);
    let cfg = repo.effective_config()?;
    let mut textconv = false;
    let mut use_color = color::use_color(&cfg, "grep")?;
    let mut opts = Options {
        numbers: cfg.get_bool("grep", None, "lineNumber") == Some(true),
        column: cfg.get_bool("grep", None, "column") == Some(true),
        quote: cfg.get_bool("core", None, "quotePath") != Some(false),
        ..Default::default()
    };
    match cfg.get("grep", None, "patternType") {
        Some("fixed") => syntax = Syntax::Fixed,
        Some("extended") => syntax = Syntax::Extended,
        _ if cfg.get_bool("grep", None, "extendedRegexp") == Some(true) => {
            syntax = Syntax::Extended
        }
        _ => (),
    }
    let bad = || {
        usage(
            "grep",
            "[<options>] [-e] <pattern> [<tree>...] [--] [<path>...]",
        )
    };
    let args = split_flags(args, "invcwEFGlLqhHazIo");
    let mut iter = args.iter();
    let mut positional = false;
    while let Some(arg) = iter.next() {
        if only_paths {
            paths.push(arg.as_slice());
            continue;
        }
        let text = lossy(arg);
        let a = text.as_ref();
        if a == "--" {
            if patterns.is_empty() {
                patterns.push(lossy(iter.next().ok_or_else(bad)?).into_owned());
                positional = true;
            } else {
                only_paths = true;
            }
            continue;
        }
        if positional || !a.starts_with('-') || a == "-" {
            positional = true;
            if patterns.is_empty() {
                patterns.push(a.to_owned());
            } else if let Ok(id) = resolve(&repo, a) {
                trees.push((a.to_owned(), id));
            } else {
                only_paths = true;
                paths.push(arg.as_slice());
            }
            continue;
        }
        let (key, attached) = a.split_once('=').map_or((a, None), |(k, v)| (k, Some(v)));
        let mut value = || -> Result<String, Fail> {
            Ok(if let Some(v) = attached {
                v.to_owned()
            } else {
                lossy(iter.next().ok_or_else(bad)?).into_owned()
            })
        };
        let number = |s: &str| s.parse::<usize>().map_err(|_| bad());
        match key {
            "--cached" => cached = true,
            "--untracked" => untracked = true,
            "--no-exclude-standard" => ignored = true,
            "--exclude-standard" => ignored = false,
            "--full-name" => opts.full = true,
            "-n" | "--line-number" => opts.numbers = true,
            "--no-line-number" => opts.numbers = false,
            "--column" => opts.column = true,
            "--no-column" => opts.column = false,
            "-h" => opts.hide = true,
            "-H" | "--with-filename" => opts.hide = false,
            "-l" | "--files-with-matches" | "--name-only" => opts.names = Some(true),
            "-L" | "--files-without-match" => opts.names = Some(false),
            "-i" | "--ignore-case" => insensitive = true,
            "-w" | "--word-regexp" => opts.word = true,
            "-v" | "--invert-match" => opts.invert = true,
            "-a" | "--text" => opts.text = true,
            "--textconv" => textconv = true,
            "--no-textconv" => textconv = false,
            "-I" => opts.ignore_binary = true,
            "-o" | "--only-matching" => opts.only = true,
            "-q" | "--quiet" => opts.quiet = true,
            "-c" | "--count" => opts.count = true,
            "-z" | "--null" => opts.nul = true,
            "--heading" => opts.heading = true,
            "--break" => opts.separate = true,
            "--all-match" => opts.all = true,
            "--no-color" => use_color = false,
            "--color" => {
                use_color = color::enabled(attached.unwrap_or("always"), color::terminal())?
            }
            "-F" | "--fixed-strings" => syntax = Syntax::Fixed,
            "-E" | "--extended-regexp" => syntax = Syntax::Extended,
            "-G" | "--basic-regexp" => syntax = Syntax::Basic,
            "-e" => patterns.push(value()?),
            s if s.starts_with("-e") => patterns.push(a[2..].to_owned()),
            "-m" | "--max-count" => opts.limit = Some(number(&value()?)?),
            "-A" | "--after-context" => opts.after = number(&value()?)?,
            "-B" | "--before-context" => opts.before = number(&value()?)?,
            "-C" | "--context" => {
                opts.before = number(&value()?)?;
                opts.after = opts.before;
            }
            s if s.starts_with("-m") => opts.limit = Some(number(&s[2..])?),
            s if s.starts_with("-A") => opts.after = number(&s[2..])?,
            s if s.starts_with("-B") => opts.before = number(&s[2..])?,
            s if s.starts_with("-C") => {
                opts.before = number(&s[2..])?;
                opts.after = opts.before;
            }
            _ => return Err(bad()),
        }
    }
    if patterns.is_empty() {
        return Err("no pattern given".into());
    }
    if (cached && untracked)
        || (!trees.is_empty() && (untracked || cached))
        || (ignored && !untracked)
    {
        return Err("incompatible grep sources".into());
    }
    let patterns = patterns
        .iter()
        .flat_map(|s| s.split('\n'))
        .map(|p| syntax.compile_word(p, insensitive, opts.word))
        .collect::<Result<Vec<_>, _>>()?;
    let mut search = Search {
        colors: color::Palette::new(
            &cfg,
            "grep",
            use_color,
            &[
                ("filename", "magenta"),
                ("linenumber", "green"),
                ("column", "green"),
                ("separator", "cyan"),
                ("matchSelected", "bold red"),
                ("matchContext", "bold red"),
                ("selected", "normal"),
                ("context", "normal"),
            ],
        )?,
        opts,
        patterns,
        found: false,
        printed: false,
    };
    let spec = cwd.pathspec(&paths)?.or_beneath(&cwd.prefix);
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let full = search.opts.full;
    let display = |path: &[u8]| {
        if full {
            path.to_vec()
        } else {
            cwd.relative(path)
        }
    };
    let converter = if textconv {
        Some(Differ::new(&repo, DiffOpts::plumbing(&repo)?))
    } else {
        None
    };
    if trees.is_empty() {
        let index = repo.index()?;
        let wd = if cached {
            None
        } else {
            Some(open_work_dir(&Cwd::in_work_tree(&repo)?.root)?)
        };
        let mut files = BTreeMap::new();
        for entry in &index.entries {
            if entry.mode & 0o170000 != 0o100000
                || !spec.matches(&entry.path)
                || (cached && entry.stage != 0)
            {
                continue;
            }
            if cached && entry.extended_flags & puregit::index::EXT_INTENT_TO_ADD != 0 {
                continue;
            }
            let stored = cached
                || entry.assume_valid
                || entry.extended_flags & puregit::index::EXT_SKIP_WORKTREE != 0;
            files.insert(entry.path.clone(), stored.then_some(entry.id));
        }
        if untracked {
            let tracked = index
                .entries
                .iter()
                .map(|e| (e.path.as_slice(), e.mode))
                .collect();
            let mut extra = BTreeSet::new();
            add::list_untracked(wd.as_ref().unwrap(), b"", &spec, &tracked, &mut extra)?;
            let ignore = if ignored { None } else { Some(repo.ignore()?) };
            for path in extra {
                if !path.ends_with(b"/")
                    && spec.matches(&path)
                    && !ignore
                        .as_ref()
                        .is_some_and(|ig| ig.is_path_ignored(&path, false))
                {
                    files.insert(path, None);
                }
            }
        }
        if let Some(conv) = &converter {
            conv.load_attributes(files.keys().map(Vec::as_slice))?;
        }
        // A quiet search stops at its first match, and should not need a
        // remote for later files when a local result is sufficient.
        if !search.opts.quiet {
            repo.prefetch_objects(files.values().copied().flatten())?;
        }
        for (path, id) in files {
            let mut data = match id {
                Some(id) => repo.history().read_typed(&id, ObjectType::Blob)?,
                None => {
                    let Some(data) = wd.as_ref().unwrap().read_file(&path)? else {
                        continue;
                    };
                    data
                }
            };
            if let Some(conv) = &converter {
                data = conv.convert_blob(&path, data, id.is_some())?;
            }
            search.file(&display(&path), &data, &mut out)?;
            if search.found && search.opts.quiet {
                break;
            }
        }
    } else {
        for (name, id) in trees {
            let id = peel_tags(&repo, id).map_err(|_| format!("cannot peel {id}"))?;
            let tree = match repo.read_object(&id)? {
                Object::Commit(c) => c.tree,
                Object::Tree(_) => id,
                Object::Blob(data) => {
                    search.file(name.as_bytes(), &data, &mut out)?;
                    continue;
                }
                _ => return Err("expected a tree or blob".into()),
            };
            let mut files = Vec::new();
            puregit::walk::visit_tree(repo.history(), &tree, |path, e| {
                if e.mode == FileMode::Tree {
                    return Ok(spec.may_match_beneath(path));
                }
                if matches!(e.mode, FileMode::Regular | FileMode::Executable) && spec.matches(path)
                {
                    files.push((path.to_vec(), e.id));
                }
                Ok(false)
            })?;
            if let Some(conv) = &converter {
                conv.load_attributes(files.iter().map(|(path, _)| path.as_slice()))?;
            }
            if !search.opts.quiet {
                repo.prefetch_objects(files.iter().map(|(_, id)| *id))?;
            }
            for (path, id) in files {
                let file = [name.as_bytes(), b":", &display(&path)].concat();
                let mut data = repo.history().read_typed(&id, ObjectType::Blob)?;
                if let Some(conv) = &converter {
                    data = conv.convert_blob(&path, data, true)?;
                }
                search.file(&file, &data, &mut out)?;
                if search.found && search.opts.quiet {
                    return Ok(());
                }
            }
        }
    }
    out.flush()?;
    if search.found {
        Ok(())
    } else {
        Err(Fail::Code(1, String::new()))
    }
}
