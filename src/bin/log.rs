//! Shared revision selection for log and rev-list.
use super::*;
#[path = "log_graph.rs"]
mod graph;
use graph::Order;
use regex::bytes::Regex;
use search::Syntax;

pub(super) fn cmd_log(args: &[String]) -> CmdResult {
    run(args, false, None)
}

pub(super) fn rev_list(args: &[String]) -> CmdResult {
    run(args, true, None)
}

#[derive(Default)]
struct Revisions {
    tips: Vec<ObjectId>,
    exclude: Vec<ObjectId>,
    left: Vec<ObjectId>,
    extra: Vec<(ObjectId, Vec<u8>)>,
    specified: bool,
}

impl Revisions {
    fn add(&mut self, id: ObjectId, negative: bool) {
        if negative {
            self.exclude.push(id);
        } else {
            self.tips.push(id);
        }
        self.specified = true;
    }

    fn object(&mut self, repo: &Repository, mut id: ObjectId, negative: bool) -> CmdResult {
        self.specified = true;
        let mut seen = BTreeSet::new();
        while seen.insert(id) {
            match repo.read_object(&id)? {
                Object::Commit(_) => {
                    self.add(id, negative);
                    return Ok(());
                }
                Object::Tag(tag) => {
                    if !negative {
                        self.extra.push((id, tag.name));
                    }
                    id = tag.object;
                }
                _ => {
                    if !negative {
                        self.extra.push((id, Vec::new()));
                    }
                    return Ok(());
                }
            }
        }
        Err("tag cycle".into())
    }

    fn range(&mut self, repo: &Repository, text: &str, negative: bool) -> CmdResult {
        let (a, b) = text.split_once("..").unwrap();
        let symmetric = b.starts_with('.');
        let b = b.strip_prefix('.').unwrap_or(b);
        let commit = |s: &str| resolve_commit(repo, if s.is_empty() { "HEAD" } else { s });
        let (a, b) = (commit(a)?, commit(b)?);
        if symmetric {
            self.left.push(a);
            self.add(a, negative);
            for base in puregit::walk::merge_bases(repo.history(), &a, &b)? {
                self.add(base, !negative);
            }
        } else {
            self.add(a, !negative);
        }
        self.add(b, negative);
        Ok(())
    }

    fn refs(
        &mut self,
        repo: &Repository,
        kind: &str,
        pattern: Option<&str>,
        negative: bool,
    ) -> CmdResult {
        self.specified = true;
        let prefix = match kind {
            "--branches" => "refs/heads/",
            "--tags" => "refs/tags/",
            "--remotes" => "refs/remotes/",
            _ => "refs/",
        };
        let pattern = pattern.map(|p| {
            let p = if kind == "--glob" {
                p.strip_prefix("refs/").unwrap_or(p)
            } else {
                p
            };
            if p.contains(['*', '?', '[']) {
                p.to_string()
            } else {
                format!("{}/*", p.trim_end_matches('/'))
            }
        });
        for (name, id) in repo.refs().list()? {
            let Some(short) = name.strip_prefix(prefix) else {
                continue;
            };
            if pattern
                .as_ref()
                .is_none_or(|p| puregit::ignore::glob_seg(p.as_bytes(), short.as_bytes(), false))
            {
                self.object(repo, id, negative)?;
            }
        }
        if kind == "--all"
            && let Ok(id) = repo.head_id()
        {
            self.add(id, negative);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Filter {
    authors: Vec<Regex>,
    committers: Vec<Regex>,
    messages: Vec<Regex>,
    all_match: bool,
    invert: bool,
    min_parents: usize,
    max_parents: Option<usize>,
    since: Option<i64>,
    since_filter: bool,
    until: Option<i64>,
}

impl Filter {
    fn matches(&self, c: &Commit, identities: &mailmap::Identities) -> bool {
        if c.parents.len() < self.min_parents
            || self.max_parents.is_some_and(|n| c.parents.len() > n)
            || self.since.is_some_and(|n| c.committer.time < n)
            || self.until.is_some_and(|n| c.committer.time > n)
        {
            return false;
        }
        let matches = |patterns: &[Regex], id: &Signature| {
            if patterns.is_empty() {
                return true;
            }
            let text = identities.person(id);
            patterns.iter().any(|r| r.is_match(&text))
        };
        if !matches(&self.authors, &c.author) || !matches(&self.committers, &c.committer) {
            return false;
        }
        if self.messages.is_empty() {
            return true;
        }
        let hit = |r: &Regex| r.is_match(&c.message);
        self.invert
            != if self.all_match {
                self.messages.iter().all(hit)
            } else {
                self.messages.iter().any(hit)
            }
    }
}

fn date(text: &str) -> Result<i64, Fail> {
    use puregit::repository::identity::parse_git_date;
    if let Some((time, _)) = parse_git_date(text) {
        return Ok(time);
    }
    if text.len() == 10
        && let Some((time, _)) = parse_git_date(&format!("{text} 00:00:00"))
    {
        return Ok(time);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    match text {
        "now" | "today" => return Ok(now),
        "yesterday" => return Ok(now - 86400),
        _ => (),
    }
    let parts: Vec<_> = text.split([' ', '.']).filter(|s| !s.is_empty()).collect();
    if let [n, unit, "ago"] | [n, unit] = parts.as_slice()
        && let Ok(n) = n.parse::<i64>()
    {
        let scale = match unit.trim_end_matches('s') {
            "second" => 1,
            "minute" => 60,
            "hour" => 3600,
            "day" => 86400,
            "week" => 604800,
            "month" => 2592000,
            "year" => 31536000,
            _ => return Err(format!("invalid date: {text}").into()),
        };
        return Ok(now.saturating_sub(n.saturating_mul(scale)));
    }
    Err(format!("invalid date: {text}").into())
}

#[derive(Default)]
struct Listing {
    timestamp: bool,
    parents: bool,
    count: bool,
    cherry_mark: bool,
    cherry_pick: bool,
    left_right: bool,
    left_only: bool,
    right_only: bool,
    objects: bool,
    no_names: bool,
    no_commits: bool,
    abbrev: Option<usize>,
    quiet: bool,
}

pub(super) fn run(
    args: &[String],
    plumbing: bool,
    mut short: Option<shortlog::Shortlog>,
) -> CmdResult {
    let repo = open_here()?;
    let mut opts = DiffOpts::porcelain(&repo)?;
    opts.textconv = !plumbing;
    let mut identities = mailmap::Identities::new(&repo, plumbing)?;
    let mut pretty = Pretty::Medium;
    let mut notes = notes::Selection::default();
    let mut merges = MergeDiff::Omit;
    let mut revisions = Revisions::default();
    let mut bisect_mode = None;
    let mut filter = Filter::default();
    let mut listing = Listing::default();
    let (mut skip, mut max) = (0, usize::MAX);
    let (mut reverse, mut negative, mut first_parent) = (false, false, false);
    let mut decoration = None;
    let mut raw = plumbing;
    let (mut graph, mut children, mut order) = (false, false, None);
    let mut abbrev = 7;
    let mut show_short = None;
    let mut patterns = Vec::new();
    let (mut follow, mut regex, mut all) = (false, false, false);
    let (mut needle, mut lines) = (None, None);
    let (mut syntax, mut insensitive) = (Syntax::Basic, false);
    let mut before = Vec::new();
    let dashes = args.iter().position(|a| a == "--");
    let mut given = args[..dashes.unwrap_or(args.len())].iter();
    while let Some(a) = given.next() {
        let a = a.as_str();
        let (key, attached) = a.split_once('=').map_or((a, None), |(k, v)| (k, Some(v)));
        let mut value = || {
            attached
                .or_else(|| given.next().map(String::as_str))
                .ok_or_else(|| Fail::Code(128, format!("error: {key} requires an argument")))
        };
        let number = |s: &str| {
            s.parse::<i64>()
                .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
                .map_err(|_| Fail::Fatal(format!("'{s}': not an integer")))
        };
        match key {
            "--max-count" | "-n" => max = number(value()?)?,
            "--skip" => skip = number(value()?)?,
            "--reverse" => reverse = true,
            "--bisect" | "--bisect-vars" | "--bisect-all" if plumbing => bisect_mode = Some(key),
            "--graph" => graph = true,
            "--children" if plumbing => children = true,
            "--topo-order" => order = Some(Order::Topo),
            "--date-order" => order = Some(Order::Date),
            "--author-date-order" => order = Some(Order::Author),
            "--follow" => follow = true,
            "--no-follow" => follow = false,
            "--pickaxe-all" => all = true,
            "--pickaxe-regex" => regex = true,
            "-S" => needle = Some(value()?),
            "-G" => lines = Some(value()?),
            s if s.starts_with("-S") => needle = Some(&a[2..]),
            s if s.starts_with("-G") => lines = Some(&a[2..]),
            "--first-parent" => first_parent = true,
            "--merges" => filter.min_parents = 2,
            "--no-merges" => filter.max_parents = Some(1),
            "--min-parents" => filter.min_parents = number(value()?)?,
            "--max-parents" => filter.max_parents = Some(number(value()?)?),
            "--no-min-parents" => filter.min_parents = 0,
            "--no-max-parents" => filter.max_parents = None,
            "--author" | "--committer" | "--grep" => patterns.push((key, value()?)),
            "--all-match" => filter.all_match = true,
            "--invert-grep" => filter.invert = true,
            "-i" | "--regexp-ignore-case" => insensitive = true,
            "-F" | "--fixed-strings" => syntax = Syntax::Fixed,
            "-E" | "--extended-regexp" => syntax = Syntax::Extended,
            "--basic-regexp" => syntax = Syntax::Basic,
            "--since" | "--since-as-filter" | "--after" => {
                filter.since = Some(date(value()?)?);
                filter.since_filter = key == "--since-as-filter";
            }
            "--until" | "--before" => filter.until = Some(date(value()?)?),
            "--decorate" => {
                decoration = match attached {
                    Some("no" | "auto") => None,
                    Some("full") => Some(true),
                    None | Some("short") => Some(false),
                    _ => return Err("invalid decoration style".into()),
                }
            }
            "--no-decorate" => decoration = None,
            "--all" | "--branches" | "--remotes" | "--tags" | "--glob" => {
                revisions.refs(&repo, key, attached, negative)?
            }
            "--not" => negative = !negative,
            "--count" if plumbing => listing.count = true,
            "--objects" if plumbing => listing.objects = true,
            "--no-object-names" if plumbing => listing.no_names = true,
            "--no-commit-header" if plumbing => listing.no_commits = true,
            "--timestamp" if plumbing => listing.timestamp = true,
            "--parents" => listing.parents = true,
            "--cherry-mark" => listing.cherry_mark = true,
            "--cherry-pick" => listing.cherry_pick = true,
            "--cherry" => {
                listing.cherry_mark = true;
                listing.right_only = true;
                filter.max_parents = Some(1);
            }
            "--left-right" => listing.left_right = true,
            "--left-only" => listing.left_only = true,
            "--right-only" => listing.right_only = true,
            "--quiet" if plumbing => listing.quiet = true,
            "--abbrev-commit" => show_short = Some(true),
            "--no-abbrev-commit" => show_short = Some(false),
            "--abbrev" => abbrev = number(attached.unwrap_or("7"))?,
            s if s.starts_with('-')
                && s.len() > 1
                && s[1..].bytes().all(|b| b.is_ascii_digit()) =>
            {
                max = number(&s[1..])?
            }
            s if s.starts_with("-n") && s.len() > 2 => max = number(&s[2..])?,
            _ if identities.take(a) || notes.take(a) => (),
            _ if a.starts_with('-') => {
                if !CommitPrinter::take(a, &mut opts, &mut pretty, &mut merges)? {
                    return Err(Fail::Fatal(format!("unrecognized argument: {a}")));
                }
                raw = false;
            }
            _ if a.contains("..") && !a.contains(':') => revisions.range(&repo, a, negative)?,
            _ if a.starts_with('^') => revisions.add(resolve_commit(&repo, &a[1..])?, !negative),
            _ if negative => revisions.add(resolve_commit(&repo, a)?, true),
            _ => before.push(a.to_owned()),
        }
    }
    for (key, pattern) in patterns {
        let matcher = syntax.compile(pattern, insensitive)?;
        match key {
            "--author" => filter.authors.push(matcher),
            "--committer" => filter.committers.push(matcher),
            _ => filter.messages.push(matcher),
        }
    }
    let cwd = Cwd::of(&repo)?;
    let (revs, spec) = split_revs_and_paths(&repo, &cwd, &before, dashes.map(|n| &args[n + 1..]))?;
    for name in revs {
        let id = resolve_rev(&repo, &name)?;
        if listing.objects {
            revisions.object(&repo, id, false)?;
        } else {
            revisions.add(resolve_commit(&repo, &name)?, false);
        }
    }
    if let Some(mode) = bisect_mode {
        return bisect::rev_list(
            &repo,
            &revisions.tips,
            &revisions.exclude,
            &spec,
            first_parent,
            mode,
        );
    }
    if !revisions.specified {
        if plumbing {
            return Err(usage("rev-list", "[<options>] <commit>... [-- <paths>...]"));
        }
        let id = repo.head_id().map_err(|_| {
            let branch = head_branch(&repo).unwrap_or_else(|| "HEAD".into());
            Fail::Fatal(format!(
                "your current branch '{}' does not have any commits yet",
                shorten_ref(&branch)
            ))
        })?;
        revisions.add(id, false);
    }
    if listing.cherry_pick && listing.cherry_mark {
        return Err("options '--cherry-mark' and '--cherry-pick' cannot be used together".into());
    }
    if listing.left_only && listing.right_only {
        return Err("--left-only and --right-only are incompatible".into());
    }
    let default = Formats {
        patch: merges != MergeDiff::Omit,
        ..Formats::NONE
    };
    if follow && spec.items().len() != 1 {
        return Err("--follow requires exactly one pathspec".into());
    }
    let search = match (needle, lines) {
        (Some(_), Some(_)) => return Err("-S and -G are mutually exclusive".into()),
        (Some(s), None) => Some(Pickaxe::Count(
            if regex {
                Syntax::Extended
            } else {
                Syntax::Fixed
            }
            .compile(s, insensitive)?,
        )),
        (None, Some(s)) => Some(Pickaxe::ChangedLines(
            Syntax::Extended.compile(s, insensitive)?,
        )),
        _ => None,
    };
    if follow {
        opts.renames = true;
    }
    let files = (follow || search.is_some()).then(|| FileFilter {
        differ: Differ::new(&repo, opts.clone()),
        follow,
        search,
        all,
    });
    let mut printer = CommitPrinter::new(
        &repo,
        opts,
        pretty,
        merges,
        default,
        spec.clone(),
        &identities,
    )?;
    printer.notes = notes.load(&repo, &printer.pretty)?;
    listing.abbrev = show_short
        .unwrap_or(matches!(printer.pretty, Pretty::Oneline))
        .then_some(abbrev);
    printer.abbreviation = listing.abbrev;
    printer.parent_ids = listing.parents && !plumbing;
    printer.first_parent = first_parent && merges == MergeDiff::Omit;
    if let Some(full) = decoration {
        printer.decor =
            if printer.colors.active() && !matches!(printer.pretty, Pretty::Format { .. }) {
                let colors = color::Palette::new(
                    &repo.effective_config()?,
                    "decorate",
                    true,
                    &[
                        ("HEAD", "bold cyan"),
                        ("branch", "bold green"),
                        ("remoteBranch", "bold red"),
                        ("tag", "bold yellow"),
                        ("stash", "bold magenta"),
                    ],
                )?;
                Decorations::render(&repo, full, &printer.colors, &colors)
            } else {
                Decorations::load(&repo, full)
            };
    }
    let count_from_graph = listing.count
        && (filter.since.is_none() || filter.since_filter)
        && !listing.objects
        && !listing.cherry_mark
        && !listing.cherry_pick
        && spec.is_empty()
        && files.is_none()
        && !graph
        && filter.authors.is_empty()
        && filter.committers.is_empty()
        && filter.messages.is_empty()
        && skip == 0
        && max == usize::MAX;
    // A cache may be missing, corrupt, or behind the newest tip.
    let filter_paths = matches!(spec.items(),[item] if item.is_plain() && !item.magic().exclude)
        && repo
            .effective_config()?
            .get_bool("commitgraph", None, "readchangedpaths")
            != Some(false);
    let cache = if filter_paths
        || count_from_graph
        || !revisions.exclude.is_empty()
        || !revisions.left.is_empty()
    {
        repo.commit_graph().ok().flatten()
    } else {
        None
    };
    if count_from_graph
        && let Some(cache) = &cache
        && let Some((l, r)) = cached_counts(cache, &revisions, &listing, &filter, first_parent)
    {
        if listing.left_right {
            println!("{l}\t{r}");
        } else {
            println!("{}", l + r);
        }
        return Ok(());
    }
    let history = |tips: &[ObjectId]| -> Result<BTreeSet<ObjectId>, Fail> {
        if !tips.is_empty()
            && let Some(cache) = &cache
            && let Some(rows) = cache.reachable(tips, false)
        {
            return Ok(rows
                .into_iter()
                .enumerate()
                .filter(|(_, seen)| *seen)
                .filter_map(|(i, _)| cache.id_at(i))
                .collect());
        }
        ancestors(&repo, tips)
    };
    let mut walk = LogWalk::new(&repo, &revisions.tips, &spec)?;
    walk.first_parent = first_parent;
    if !filter.since_filter {
        walk.cutoff = filter.since;
    }
    let excluded = history(&revisions.exclude)?;
    walk.seen.extend(&excluded);
    walk.pending.retain(|id, _| !excluded.contains(id));
    let left = history(&revisions.left)?;
    if filter_paths {
        walk.graph = cache.filter(|graph| graph.has_changed_paths());
    }
    let compare = (listing.cherry_pick || listing.cherry_mark) && !left.is_empty();
    if graph && reverse {
        return Err("options '--reverse' and '--graph' cannot be used together".into());
    }
    if graph && order.is_none() {
        order = Some(Order::Topo);
    }
    let mut child_map = graph::Children::new();
    let mut ordered = if children || order.is_some() || compare {
        Some(graph::ordered(&mut walk, order, &mut child_map)?.into_iter())
    } else {
        None
    };
    let same = if compare {
        cherry::equivalent(
            &repo,
            ordered
                .as_ref()
                .unwrap()
                .as_slice()
                .iter()
                .map(|(id, c)| (left.contains(id), *id, c)),
        )?
    } else {
        BTreeSet::new()
    };
    let keep = |id: &ObjectId| {
        !(listing.cherry_pick && same.contains(id)
            || listing.left_only && !left.contains(id)
            || listing.right_only && left.contains(id))
    };
    let visible: BTreeSet<_> = ordered
        .as_ref()
        .filter(|_| graph)
        .into_iter()
        .flat_map(|commits| commits.as_slice())
        .filter(|(id, c)| keep(id) && filter.matches(c, &identities))
        .map(|(id, _)| *id)
        .collect();
    let mut drawing = graph::Graph::default();
    let mut deferred = Vec::new();
    let mut trees = Vec::new();
    let (mut count, mut left_count, mut same_count) = (0, 0, 0);
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut output = |id: ObjectId, c: Commit, selected: Option<Vec<Change>>| -> CmdResult {
        if let Some(log) = &mut short {
            log.add(&printer, &id, c);
            return Ok(());
        }
        let is_left = left.contains(&id);
        let equal = listing.cherry_mark && same.contains(&id);
        same_count += usize::from(equal);
        count += usize::from(!equal);
        left_count += usize::from(is_left && !equal);
        if listing.objects {
            trees.push(c.tree);
        }
        if listing.count || listing.quiet {
            return Ok(());
        }
        let mut buf = Vec::new();
        if listing.timestamp {
            write!(buf, "{} ", c.committer.time)?;
        }
        printer.side = if equal {
            b'='
        } else if is_left {
            b'<'
        } else {
            b'>'
        };
        let mark = if equal || listing.left_right {
            printer.side
        } else if listing.cherry_mark {
            b'+'
        } else {
            b'*'
        };
        let prefix = (mark != b'*' && !graph).then_some(mark);
        printer.mark = prefix.filter(|_| !plumbing);
        if plumbing
            && !raw
            && !listing.no_commits
            && matches!(printer.pretty, Pretty::Format { .. })
        {
            write!(buf, "commit ")?;
        }
        if plumbing && let Some(mark) = prefix {
            buf.push(mark);
        }
        let hash = |id: &ObjectId| {
            listing
                .abbrev
                .map_or_else(|| id.to_hex(), |n| abbrev_len(&repo, id, n))
        };
        let parents: Vec<_> = if graph {
            c.parents
                .iter()
                .take(if first_parent { 1 } else { usize::MAX })
                .filter(|p| visible.contains(*p))
                .copied()
                .collect()
        } else {
            Vec::new()
        };
        if raw {
            write!(buf, "{}", hash(&id))?;
            if listing.parents {
                for p in &c.parents {
                    write!(buf, " {}", hash(p))?;
                }
            }
            if children && let Some(ids) = child_map.get(&id) {
                for p in ids.iter().rev() {
                    write!(buf, " {}", hash(p))?;
                }
            }
            writeln!(buf)?;
        } else {
            if plumbing && !listing.no_commits && matches!(printer.pretty, Pretty::Format { .. }) {
                writeln!(buf, "{}", hash(&id))?;
            }
            printer.selected_commit(&id, c, selected.as_deref(), &mut buf)?;
        }
        if graph {
            drawing.print(&mut out, id, &parents, &buf, mark)?;
        } else {
            out.write_all(&buf)?;
        }
        Ok(())
    };
    while max > 0 {
        let item = match &mut ordered {
            Some(commits) => commits.next(),
            None => walk.next()?,
        };
        let Some((id, c)) = item else { break };
        let selected = if let Some(files) = &files
            && !(reverse && follow)
        {
            if c.parents.len() > 1 && !first_parent {
                if files.search.is_some() {
                    continue;
                }
                None
            } else {
                let changes = files.select(&c, &mut walk.spec)?;
                if changes.is_empty() {
                    continue;
                }
                Some(changes)
            }
        } else {
            None
        };
        if !filter.matches(&c, &identities) || !keep(&id) {
            continue;
        }
        if skip > 0 {
            skip -= 1;
            continue;
        }
        max -= 1;
        if reverse {
            deferred.push((id, c, selected));
        } else {
            output(id, c, selected)?;
        }
    }
    for (id, c, mut selected) in deferred.into_iter().rev() {
        // Git applies rename following in display order for --reverse.
        if follow && let Some(files) = &files {
            let changes = files.select(&c, &mut walk.spec)?;
            if changes.is_empty() {
                continue;
            }
            selected = Some(changes);
        }
        output(id, c, selected)?;
    }
    if let Some(log) = short {
        log.finish(&mut out)?;
    }
    if listing.objects && !listing.quiet {
        count += list_objects(&repo, &revisions, &trees, &spec, &listing, &mut out)?;
    }
    if listing.count {
        if listing.left_right {
            write!(out, "{left_count}\t{}", count - left_count)?;
        } else {
            write!(out, "{count}")?;
        }
        if listing.cherry_mark {
            write!(out, "\t{same_count}")?;
        }
        writeln!(out)?;
    }
    out.flush()?;
    Ok(())
}

fn cached_counts(
    graph: &puregit::commit_graph::CommitGraph,
    revs: &Revisions,
    listing: &Listing,
    filter: &Filter,
    first_parent: bool,
) -> Option<(usize, usize)> {
    let included = graph.reachable(&revs.tips, first_parent)?;
    let excluded = graph.reachable(&revs.exclude, false)?;
    let left = graph.reachable(&revs.left, false)?;
    let mut counts = [0usize; 2];
    for i in 0..graph.len() {
        if !included[i]
            || excluded[i]
            || (listing.left_only && !left[i])
            || (listing.right_only && left[i])
        {
            continue;
        }
        let time = graph.commit_time_at(i) as i64;
        let n = graph.parent_positions(i).count();
        if n < filter.min_parents
            || filter.max_parents.is_some_and(|m| n > m)
            || filter.since.is_some_and(|t| time < t)
            || filter.until.is_some_and(|t| time > t)
        {
            continue;
        }
        counts[usize::from(!left[i])] += 1;
    }
    Some((counts[0], counts[1]))
}

pub(super) fn ancestors(repo: &Repository, tips: &[ObjectId]) -> Result<BTreeSet<ObjectId>, Fail> {
    let mut seen = BTreeSet::new();
    if !tips.is_empty() {
        let mut walk = LogWalk::new(repo, tips, &Pathspec::default())?;
        while let Some((id, _)) = walk.next()? {
            seen.insert(id);
        }
    }
    Ok(seen)
}

fn list_objects(
    repo: &Repository,
    revs: &Revisions,
    trees: &[ObjectId],
    spec: &Pathspec,
    listing: &Listing,
    out: &mut impl Write,
) -> Result<usize, Fail> {
    let mut count = 0;
    let mut seen = puregit::walk::reachable_objects(repo.history(), &revs.exclude)?;
    let mut pending: Vec<_> = trees
        .iter()
        .rev()
        .map(|id| (*id, Vec::new(), true))
        .collect();
    for (id, name) in revs.extra.iter().rev() {
        pending.push((
            *id,
            name.clone(),
            matches!(repo.read_object(id)?, Object::Tree(_)),
        ));
    }
    while let Some((id, path, tree)) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        count += 1;
        if !listing.count {
            write!(out, "{id}")?;
            if !listing.no_names {
                out.write_all(b" ")?;
                out.write_all(path.split(|&b| b == b'\n').next().unwrap_or_default())?;
            }
            writeln!(out)?;
        }
        if tree && let Object::Tree(t) = repo.read_object(&id)? {
            for entry in t.entries.into_iter().rev() {
                if entry.mode == FileMode::Gitlink {
                    continue;
                }
                let mut child = path.clone();
                if !child.is_empty() {
                    child.push(b'/');
                }
                child.extend(entry.name);
                let dir = entry.mode == FileMode::Tree;
                if spec.matches(&child) || dir && spec.may_match_beneath(&child) {
                    pending.push((entry.id, child, dir));
                }
            }
        }
    }
    Ok(count)
}

enum Pickaxe {
    Count(Regex),
    ChangedLines(Regex),
}

impl Pickaxe {
    fn matches(&self, differ: &Differ<'_>, change: &Change) -> Result<bool, Fail> {
        if change.old.map(|s| s.1) == change.new.map(|s| s.1) {
            return Ok(false);
        }
        let (old, new) = differ.display_contents(change)?;
        Ok(match self {
            Self::Count(pattern) => {
                pattern.find_iter(&old).count() != pattern.find_iter(&new).count()
            }
            Self::ChangedLines(pattern) => {
                if differ.display_binary(change.old_path(), &old)
                    || differ.display_binary(&change.path, &new)
                {
                    return Ok(false);
                }
                puregit::diff::any_changed_line(&old, &new, &differ.opts.hunks, |line| {
                    pattern.is_match(line.strip_suffix(b"\n").unwrap_or(line))
                })
            }
        })
    }
}

struct FileFilter<'a> {
    differ: Differ<'a>,
    follow: bool,
    search: Option<Pickaxe>,
    all: bool,
}

impl FileFilter<'_> {
    // Follow a single path back across a rename. Only widen the diff to
    // consider other paths if this looks like a new file at its current name.
    fn select(&self, commit: &Commit, spec: &mut Pathspec) -> Result<Vec<Change>, Fail> {
        let before = commit
            .parents
            .first()
            .map(|p| read_commit(self.differ.repo, p).map(|c| c.tree))
            .transpose()?;
        let mut changes = self.differ.trees(before, Some(commit.tree), spec)?;
        if self.follow && before.is_some() && changes.len() == 1 && changes[0].old.is_none() {
            let mut all = self
                .differ
                .trees(before, Some(commit.tree), &Pathspec::default())?;
            if let Some(at) = all
                .iter()
                .position(|ch| ch.path == changes[0].path && ch.from.is_some())
            {
                let renamed = all.swap_remove(at);
                let path = &renamed.from.as_ref().unwrap().path;
                let mut magic = pathspec::Magic::default();
                magic.literal = true;
                *spec = Pathspec::from_items(vec![PathspecItem::new(path, magic, path.clone(), 0)]);
                changes[0] = renamed;
            }
        }
        let Some(search) = &self.search else {
            return Ok(changes);
        };
        if self.differ.opts.textconv || matches!(search, Pickaxe::ChangedLines(_)) {
            self.differ.load_attributes(
                changes
                    .iter()
                    .flat_map(|c| [c.old_path(), c.path.as_slice()]),
            )?;
        }
        if !self.all {
            self.differ.prefetch_changes(&changes)?;
        }
        let mut hits = Vec::new();
        for (index, change) in changes.iter().enumerate() {
            if search.matches(&self.differ, change)? {
                if self.all {
                    return Ok(changes);
                }
                hits.push(index);
            }
        }
        Ok(hits.into_iter().map(|at| changes[at].clone()).collect())
    }
}

/// Explicit picks keep argument order. A range selects a single walk,
/// oldest first for a pick and newest first for a revert.
pub(super) fn replay_order(
    repo: &Repository,
    names: &[String],
    reverse: bool,
) -> Result<Vec<ObjectId>, Fail> {
    let mut revs = Revisions::default();
    let mut walk = false;
    for spec in names {
        let negative = spec.starts_with('^');
        let name = spec.strip_prefix('^').unwrap_or(spec);
        if name.contains("..") {
            revs.range(repo, name, negative)?;
            walk = true;
        } else {
            let id = resolve_commit(repo, name)
                .map_err(|_| Fail::Fatal(format!("bad revision '{name}'")))?;
            revs.add(id, negative);
            walk |= negative;
        }
    }
    if !walk {
        let mut seen = BTreeSet::new();
        revs.tips.retain(|id| seen.insert(*id));
        return Ok(revs.tips);
    }
    let excluded = ancestors(repo, &revs.exclude)?;
    let mut walk = LogWalk::new(repo, &revs.tips, &Pathspec::default())?;
    walk.seen.extend(&excluded);
    walk.pending.retain(|id, _| !excluded.contains(id));
    let mut result = Vec::new();
    while let Some((id, _)) = walk.next()? {
        result.push(id);
    }
    if reverse {
        result.reverse();
    }
    Ok(result)
}

/// Oldest first, including parents before children even with clock skew.
pub(super) fn range_commits(
    repo: &Repository,
    head: ObjectId,
    exclude: &[ObjectId],
) -> Result<Vec<(ObjectId, Commit)>, Fail> {
    topo_commits(repo, &[head], exclude, false, |_, _| {})
}

pub(super) fn topo_commits(
    repo: &Repository,
    tips: &[ObjectId],
    exclude: &[ObjectId],
    first_parent: bool,
    visit: impl FnMut(ObjectId, &Commit),
) -> Result<Vec<(ObjectId, Commit)>, Fail> {
    let mut walk = LogWalk::new(repo, tips, &Pathspec::default())?;
    walk.first_parent = first_parent;
    let excluded = ancestors(repo, exclude)?;
    walk.pending.retain(|id, _| !excluded.contains(id));
    walk.seen.extend(excluded);
    let mut commits = graph::ordered_with(
        &mut walk,
        Some(Order::Topo),
        &mut graph::Children::new(),
        visit,
    )?;
    commits.reverse();
    Ok(commits)
}
