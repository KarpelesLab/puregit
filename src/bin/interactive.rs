//! Interactive hunk selection. Never invoke a patch program or stage a
//! later version of a file than the one displayed to the user.
pub(super) mod menu;
use super::*;
use puregit::index::{EXT_INTENT_TO_ADD, EXT_SKIP_WORKTREE, Index};
use puregit::patch::{Hunk, Line, apply};
use puregit::vfs::{StdFs, Vfs};

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Stage,
    Unstage,
    Discard,
    Both,
    ApplyIndex,
    ApplyWork,
    ApplyBoth,
    Stash,
}
impl Action {
    fn question(self, what: &str) -> String {
        match self {
            Self::Stage => format!("Stage {what}"),
            Self::Unstage => format!("Unstage {what}"),
            Self::Discard => format!("Discard {what} from worktree"),
            Self::Both => format!("Discard {what} from index and worktree"),
            Self::ApplyIndex => format!("Apply {what} to index"),
            Self::ApplyWork => format!("Apply {what} to worktree"),
            Self::ApplyBoth => format!("Apply {what} to index and worktree"),
            Self::Stash => format!("Stash {what}"),
        }
    }
}

enum Piece {
    Mode(Vec<u8>),
    Text(Hunk),
    Empty,
}
impl Piece {
    fn bytes(&self) -> Vec<u8> {
        match self {
            Self::Mode(s) => s.clone(),
            Self::Text(h) => h.serialize(),
            Self::Empty => Vec::new(),
        }
    }
    fn splittable(&self) -> bool {
        let Self::Text(h) = self else { return false };
        let mut changed = false;
        let mut gap = false;
        for line in &h.lines {
            if matches!(line, Line::Context(_)) {
                gap |= changed;
            } else if gap {
                return true;
            } else {
                changed = true;
            }
        }
        false
    }
}

struct Part {
    piece: Piece,
    answer: Option<bool>,
}

fn edit(repo: &Repository, h: &Hunk) -> Result<Option<Hunk>, Fail> {
    let name = format!("addp-hunk-edit.{}", std::process::id());
    let mut text = h.serialize();
    text.extend(b"# Remove added lines or turn deleted lines into context by replacing - with a space.\n# An empty edit skips this hunk.\n");
    StdFs::new(repo.git_dir()).create_new(&name, &text)?;
    editor::run(Some(repo), &repo.git_dir().join(&name))?;
    let wd = WorkDir::open(repo.git_dir())?;
    let bytes = wd
        .read_file(name.as_bytes())?
        .ok_or("edited patch is missing")?;
    let data: Vec<_> = bytes
        .split_inclusive(|&c| c == b'\n')
        .filter(|line| !line.starts_with(b"#"))
        .flatten()
        .copied()
        .collect();
    let result = if data.trim_ascii().is_empty() {
        None
    } else {
        let (edited, rest) = Hunk::parse(&data, true)?;
        if !rest.trim_ascii().is_empty() || edited.old != h.old || edited.new != h.new {
            return Err(format!("invalid edited hunk, saved in {name}").into());
        }
        Some(edited)
    };
    wd.remove_file(name.as_bytes())?;
    Ok(result)
}

fn answer() -> Result<String, Fail> {
    std::io::stdout().flush()?;
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line)? == 0 {
        return Ok("q".into());
    }
    Ok(line.trim().into())
}

fn select(
    repo: &Repository,
    action: Action,
    kind: &str,
    parts: &mut Vec<Part>,
    context: usize,
) -> Result<bool, Fail> {
    let mut i = 0;
    let mut show = true;
    let mut quit = false;
    while parts.iter().any(|p| p.answer.is_none()) {
        let n = parts.len();
        let part = &parts[i];
        let what = if matches!(part.piece, Piece::Mode(_)) {
            "mode change"
        } else {
            kind
        };
        let split = part.piece.splittable();
        let editable = matches!(part.piece, Piece::Text(_)) && kind != "deletion";
        let more = parts
            .iter()
            .enumerate()
            .any(|(j, p)| i != j && p.answer.is_none());
        let movement = if n == 1 {
            ""
        } else if more {
            ",k,K,j,J,g,/"
        } else {
            ",K,J,g,/"
        };
        if show {
            emit(&part.piece.bytes());
        }
        print!(
            "({}/{n}) {} [y,n,q,a,d{movement}{}{},p,P,?]? ",
            i + 1,
            action.question(what),
            if split { ",s" } else { "" },
            if editable { ",e" } else { "" }
        );
        let response = answer()?;
        let c = response.chars().next().unwrap_or('?');
        show = true;
        match c {
            'y' | 'Y' | 'n' | 'N' => parts[i].answer = Some(c.eq_ignore_ascii_case(&'y')),
            'q' | 'Q' => {
                quit = true;
                break;
            }
            'a' | 'A' | 'd' | 'D' => {
                for p in &mut parts[i..] {
                    p.answer = Some(c.eq_ignore_ascii_case(&'a'));
                }
            }
            'j' | 'k' | 'J' | 'K' => {
                for _ in 0..n {
                    i = if c.eq_ignore_ascii_case(&'j') {
                        (i + 1) % n
                    } else {
                        (i + n - 1) % n
                    };
                    if c.is_uppercase() || parts[i].answer.is_none() {
                        break;
                    }
                }
                continue;
            }
            'g' | '/' => {
                let mut term = response[1..].trim().to_owned();
                if term.is_empty() {
                    print!(
                        "{}",
                        if c == 'g' {
                            "go to which hunk? "
                        } else {
                            "search for regex? "
                        }
                    );
                    term = answer()?;
                }
                if c == 'g' {
                    if let Ok(target) = term.parse::<usize>()
                        && (1..=n).contains(&target)
                    {
                        i = target - 1;
                    }
                } else {
                    let matcher = search::Syntax::Extended.compile(&term, false)?;
                    if let Some(target) = (1..=n)
                        .map(|j| (i + j) % n)
                        .find(|&j| matcher.is_match(&parts[j].piece.bytes()))
                    {
                        i = target;
                    }
                }
                continue;
            }
            's' if split => {
                let Piece::Text(h) = &part.piece else {
                    unreachable!()
                };
                let pieces = h.split(context);
                println!("Split into {} hunks.", pieces.len());
                parts.splice(
                    i..=i,
                    pieces.into_iter().map(|h| Part {
                        piece: Piece::Text(h),
                        answer: None,
                    }),
                );
                continue;
            }
            'e' if editable => {
                let Piece::Text(h) = &part.piece else {
                    unreachable!()
                };
                let Some(edited) = edit(repo, h)? else {
                    continue;
                };
                parts[i] = Part {
                    piece: Piece::Text(edited),
                    answer: Some(true),
                };
            }
            'p' | 'P' => continue,
            _ => {
                println!(
                    "y - accept this change\nn - decline this change\nq - quit and keep earlier decisions\na - accept the remaining changes in this file\nd - decline the remaining changes in this file\nj/k - next or previous undecided hunk\nJ/K - next or previous hunk\ng - go to a hunk\n/ - search hunks\ns - split this hunk\ne - edit the hunk\np/P - print the hunk\n? - print help"
                );
                show = false;
                continue;
            }
        }
        i = (i + 1..i + n + 1)
            .map(|j| j % n)
            .find(|&j| parts[j].answer.is_none())
            .unwrap_or(0);
    }
    Ok(quit)
}

fn pieces(patch: &[u8]) -> Result<Vec<Part>, Fail> {
    let mut parts = Vec::new();
    let mut modes = Vec::new();
    let mut rest = patch;
    while !rest.is_empty() && !rest.starts_with(b"@@ ") {
        let line = rest.split_inclusive(|&c| c == b'\n').next().unwrap();
        if line.starts_with(b"old mode ") || line.starts_with(b"new mode ") {
            modes.extend(line);
        } else {
            emit(line);
        }
        rest = &rest[line.len()..];
    }
    if !modes.is_empty() {
        parts.push(Part {
            piece: Piece::Mode(modes),
            answer: None,
        });
    }
    while !rest.is_empty() {
        let (h, tail) = Hunk::parse(rest, false)?;
        parts.push(Part {
            piece: Piece::Text(h),
            answer: None,
        });
        rest = tail;
    }
    if parts.is_empty() {
        parts.push(Part {
            piece: Piece::Empty,
            answer: None,
        });
    }
    Ok(parts)
}

fn staged(
    repo: &Repository,
    index: &Index,
    spec: &Pathspec,
    base: Option<&str>,
) -> Result<Vec<Change>, Fail> {
    let root = match base {
        Some(name) => Some(resolve_tree(repo, name)?),
        None => repo
            .head_id()
            .ok()
            .map(|id| read_commit(repo, &id).map(|c| c.tree))
            .transpose()?,
    };
    let mut tree = BTreeMap::new();
    if let Some(root) = root {
        tree = puregit::walk::flatten_tree(repo.history(), &root)?;
    }
    let mut out = Vec::new();
    for entry in &index.entries {
        let path = &entry.path;
        let old = tree.remove(path).map(side_of);
        if !spec.matches(path)
            || entry.stage != 0
            || entry.extended_flags & (EXT_INTENT_TO_ADD | EXT_SKIP_WORKTREE) != 0
        {
            continue;
        }
        let new = Some((entry.mode, entry.id));
        if old != new {
            out.push(Change::new(path, old, new));
        }
    }
    for (path, entry) in tree {
        if spec.matches(&path) {
            out.push(Change::new(&path, Some(side_of(entry)), None));
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn unstaged(repo: &Repository, spec: &Pathspec) -> Result<(Index, Vec<Change>), Fail> {
    let (index, mut work) = repo.work_tree_diff(|path| spec.matches(path))?;
    let mut out = Vec::new();
    for e in &index.entries {
        let Some(file) = work.remove(&e.path) else {
            continue;
        };
        if e.stage != 0 {
            eprintln!("{}: needs merge", lossy(&e.path));
            continue;
        }
        if e.mode == 0o160000 || e.extended_flags & EXT_SKIP_WORKTREE != 0 {
            continue;
        }
        let old = (e.extended_flags & EXT_INTENT_TO_ADD == 0).then_some((e.mode, e.id));
        let new = file.as_ref().map(|f| (mode_num(f.mode), f.id));
        if old != new {
            let mut c = Change::new(&e.path, old, new);
            c.content = file.map(|f| f.content);
            out.push(c);
        }
    }
    Ok((index, out))
}

// Combine tree-to-index and index-to-worktree without writing temporary blobs.
fn checkout_changes(
    repo: &Repository,
    spec: &Pathspec,
    source: Option<&str>,
) -> Result<(Index, Vec<Change>), Fail> {
    let (index, work) = unstaged(repo, spec)?;
    let mut all: BTreeMap<_, _> = staged(repo, &index, spec, source)?
        .into_iter()
        .map(|c| (c.path.clone(), c))
        .collect();
    for mut c in work {
        if let Some(staged) = all.remove(&c.path) {
            c.old = staged.old;
        }
        if c.old != c.new {
            all.insert(c.path.clone(), c);
        }
    }
    Ok((index, all.into_values().collect()))
}

type Version = Option<(FileMode, Vec<u8>)>;

struct Update {
    path: Vec<u8>,
    result: Version,
}

fn snapshot(wd: &WorkDir, path: &[u8]) -> Result<Version, Fail> {
    Ok(wd.read(path)?.map(|e| (e.mode, e.content)))
}

#[derive(Default)]
struct Selection {
    index: Vec<Update>,
    original: apply::Images,
    ready: apply::Images,
    changes: bool,
}

impl Selection {
    fn work(
        &mut self,
        path: &[u8],
        expected: Version,
        result: Version,
        repo: &Repository,
    ) -> CmdResult {
        let ready = if let Some((mode, data)) = result {
            Some(apply::Image {
                mode,
                data: repo.convert_to_work_tree(path, data)?,
            })
        } else {
            None
        };
        self.original.insert(
            path.to_vec(),
            expected.map(|(mode, data)| apply::Image { mode, data }),
        );
        self.ready.insert(path.to_vec(), ready);
        Ok(())
    }
    fn check(&self, wd: &WorkDir) -> CmdResult {
        for (path, expected) in &self.original {
            if snapshot(wd, path)?.map(|(mode, data)| apply::Image { mode, data }) != *expected {
                return Err(format!("{} changed while selecting hunks", lossy(path)).into());
            }
        }
        Ok(())
    }
}

fn update_index(repo: &Repository, mut index: Index, updates: Vec<Update>) -> Result<Index, Fail> {
    let replaced: BTreeSet<_> = updates.iter().map(|u| &u.path).collect();
    index.entries.retain(|e| !replaced.contains(&e.path));
    for update in updates {
        if let Some((mode, bytes)) = update.result {
            let id = repo.write_object(ObjectType::Blob, &bytes)?;
            index
                .entries
                .push(puregit::checkout::fresh_entry(&update.path, mode, id));
        }
    }
    sorted_index(index)
}

fn sorted_index(mut index: Index) -> Result<Index, Fail> {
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
            return Err("selection would create a file/directory conflict".into());
        }
    }
    Ok(index)
}

pub(super) fn run(command: &str, args: &[Vec<u8>]) -> CmdResult {
    let repo = open_here()?;
    let mut lock = repo.lock_index()?;
    let (index, mut edits) = plan(&repo, command, args)?;
    let wd = open_work_dir(&work_tree(&repo, command)?)?;
    edits.check(&wd)?;
    let index_lock = if edits.index.is_empty() {
        None
    } else {
        lock.prepare(&update_index(
            &repo,
            index,
            std::mem::take(&mut edits.index),
        )?)?;
        Some(lock)
    };
    apply::publish(Some(&wd), &edits.original, &edits.ready, index_lock)
}

/// Select changes while commit -p owns the lock. Keep the new index private
/// until the commit itself has succeeded.
pub(super) fn prepare(
    repo: &Repository,
    command: &str,
    args: &[Vec<u8>],
) -> Result<Option<Index>, Fail> {
    let (index, edits) = plan(repo, command, args)?;
    if edits.index.is_empty() {
        return Ok(None);
    }
    update_index(repo, index, edits.index).map(Some)
}

fn plan(repo: &Repository, command: &str, args: &[Vec<u8>]) -> Result<(Index, Selection), Fail> {
    let cwd = Cwd::in_work_tree(repo)?;
    let mut opts = DiffOpts::porcelain(repo)?;
    // Keep hunk syntax independent of terminal and pager settings.
    opts.presentation = Default::default();
    let mut action = match command {
        "add" => Action::Stage,
        "reset" => Action::Unstage,
        _ => Action::Discard,
    };
    let mut paths = Vec::new();
    let mut source = None;
    let mut worktree = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_slice() {
            b"--" => {
                paths.extend(args);
                break;
            }
            b"-p" | b"--patch" => (),
            b"-S" | b"--staged" if command == "restore" => action = Action::Unstage,
            b"-s" | b"--source" if command == "restore" => {
                source = Some(lossy(args.next().ok_or("missing source")?).into_owned())
            }
            b"-W" | b"--worktree" if command == "restore" => worktree = true,
            b"-SW" | b"-WS" if command == "restore" => {
                worktree = true;
                action = Action::Unstage;
            }
            b"-U" => {
                opts.hunks.context = lossy(args.next().ok_or("missing context")?)
                    .parse()
                    .map_err(|_| "invalid context")?
            }
            v if v.starts_with(b"--source=") && command == "restore" => {
                source = Some(lossy(&v[9..]).into_owned())
            }
            v if v.starts_with(b"-U")
                || v.starts_with(b"--unified=")
                || v.starts_with(b"--inter-hunk-context=") =>
            {
                opts.take(&lossy(v))?;
            }
            v if v.starts_with(b"-") => {
                return Err(unknown_option(command, &lossy(v), "-p [--] [<path>...]"));
            }
            _ if matches!(command, "reset" | "checkout")
                && source.is_none()
                && paths.is_empty()
                && resolve_tree(repo, &lossy(arg)).is_ok() =>
            {
                source = Some(lossy(arg).into_owned())
            }
            _ => paths.push(arg),
        }
    }
    if worktree && action == Action::Unstage || command == "checkout" && source.is_some() {
        action = Action::Both;
    }
    if source.as_deref().is_some_and(|s| s != "HEAD") {
        action = match action {
            Action::Unstage => Action::ApplyIndex,
            Action::Discard => Action::ApplyWork,
            Action::Both => Action::ApplyBoth,
            _ => action,
        };
    }
    let spec = cwd.pathspec(&paths)?;
    choose(repo, action, opts, &spec, source.as_deref())
}

fn choose(
    repo: &Repository,
    action: Action,
    mut opts: DiffOpts,
    spec: &Pathspec,
    source: Option<&str>,
) -> Result<(Index, Selection), Fail> {
    let index_only = matches!(action, Action::Unstage | Action::ApplyIndex);
    let forward = matches!(
        action,
        Action::ApplyIndex | Action::ApplyBoth | Action::ApplyWork
    );
    if forward {
        opts.prefixes.swap(0, 1);
    }
    let (index, changes) = if index_only {
        let index = repo.index()?;
        let changes = staged(repo, &index, spec, source)?;
        (index, changes)
    } else if source.is_some() || matches!(action, Action::Both | Action::Stash) {
        checkout_changes(repo, spec, source)?
    } else {
        unstaged(repo, spec)?
    };
    let wd = open_work_dir(&work_tree(repo, "patch")?)?;
    let differ = Differ::new(repo, opts);
    differ.load_attributes(changes.iter().map(|c| c.path.as_slice()))?;
    let mut edits = Selection::default();
    let mut shown = false;
    let mut binary = false;
    for mut c in changes {
        let (mut old_mode, mut new_mode) = c.modes();
        if [old_mode, new_mode]
            .into_iter()
            .flatten()
            .any(|m| !matches!(m, 0o100644 | 0o100755))
        {
            eprintln!("{}: skipping non-regular file", lossy(&c.path));
            continue;
        }
        let (mut old, mut new) = differ.contents(&c)?;
        let expected = if index_only {
            None
        } else {
            let entry = snapshot(&wd, &c.path)?;
            let now = entry
                .as_ref()
                .map(|(_, data)| repo.convert_to_repository(&c.path, data, false))
                .transpose()?;
            if now.as_deref() != c.new.map(|_| new.as_slice())
                || entry.as_ref().is_some_and(|(mode, _)| {
                    !matches!(mode, FileMode::Regular | FileMode::Executable)
                })
            {
                return Err(format!("{} changed before hunk selection", lossy(&c.path)).into());
            }
            entry
        };
        if forward {
            std::mem::swap(&mut old, &mut new);
            std::mem::swap(&mut old_mode, &mut new_mode);
            std::mem::swap(&mut c.old, &mut c.new);
        }
        if differ.is_binary(&c.path, &old) || differ.is_binary(&c.path, &new) {
            binary = true;
            continue;
        }
        let patch = differ.patch_from(&c, Some((&old, &new)))?;
        let mut parts = pieces(&patch)?;
        let what = if c.old.is_none() {
            "addition"
        } else if c.new.is_none() {
            "deletion"
        } else {
            "this hunk"
        };
        shown = true;
        edits.changes = true;
        let quit = select(repo, action, what, &mut parts, differ.opts.hunks.context)?;
        if parts.iter().any(|part| part.answer == Some(true)) {
            let reverse = action != Action::Stage && !forward;
            let mut change_mode = c.old.is_none() || c.new.is_none();
            let (base, mut mode, other) = if reverse {
                (&new, new_mode, old_mode)
            } else {
                (&old, old_mode, new_mode)
            };
            let mut hunks = Vec::new();
            for part in parts.into_iter().filter(|part| part.answer == Some(true)) {
                match part.piece {
                    Piece::Text(mut h) => {
                        if reverse {
                            h.reverse();
                        }
                        hunks.push(h);
                    }
                    Piece::Mode(_) => {
                        change_mode = true;
                        mode = other;
                    }
                    Piece::Empty => (),
                }
            }
            if c.old.is_none() || c.new.is_none() {
                mode = other;
            }
            let bytes = apply(base, &hunks, false)?;
            if mode.is_none() && !bytes.is_empty() {
                return Err("patch did not remove the entire file".into());
            }
            if action == Action::Stage
                && let Some((_, raw)) = &expected
            {
                // Save any LFS payload and run the configured safe-CRLF check.
                repo.convert_to_repository(&c.path, raw, true)?;
            }
            let result = mode
                .map(FileMode::from_mode_bits)
                .transpose()?
                .map(|m| (m, bytes));
            if action == Action::Stage || index_only {
                edits.index.push(Update {
                    path: c.path,
                    result,
                });
            } else {
                if action == Action::Stash {
                    for h in &mut hunks {
                        h.reverse();
                    }
                    let saved = apply(&old, &hunks, false)?;
                    let bits = if change_mode { new_mode } else { old_mode };
                    let image = bits
                        .map(FileMode::from_mode_bits)
                        .transpose()?
                        .map(|m| (m, saved));
                    edits.index.push(Update {
                        path: c.path.clone(),
                        result: image,
                    });
                }
                if matches!(action, Action::ApplyBoth | Action::Both) {
                    let current = index
                        .entries
                        .binary_search_by(|e| e.path.cmp(&c.path))
                        .ok()
                        .map(|i| &index.entries[i]);
                    if current
                        .is_some_and(|e| e.stage != 0 || e.extended_flags & EXT_SKIP_WORKTREE != 0)
                    {
                        return Err("cannot patch an unresolved or sparse path".into());
                    }
                    let side = current.map(|e| (e.mode, e.id));
                    let data = side_content(repo, side)?;
                    let base_mode = if reverse { new_mode } else { old_mode };
                    let indexed = if base_mode.is_some() == side.is_some()
                        && (!change_mode || side.map(|s| s.0) == base_mode)
                    {
                        apply(&data, &hunks, true)
                            .ok()
                            .filter(|bytes| mode.is_some() || bytes.is_empty())
                    } else {
                        None
                    };
                    if let Some(bytes) = indexed {
                        let bits = if change_mode { mode } else { side.map(|s| s.0) };
                        let value = bits
                            .map(FileMode::from_mode_bits)
                            .transpose()?
                            .map(|m| (m, bytes));
                        edits.index.push(Update {
                            path: c.path.clone(),
                            result: value,
                        });
                    } else {
                        let line = hunks.first().map_or(1, |h| h.old.saturating_add(1));
                        let name = lossy(&c.path);
                        eprintln!(
                            "error: patch failed: {name}:{line}\nerror: {name}: patch does not apply"
                        );
                        print!(
                            "The selected hunks do not apply to the index!\nApply them to the worktree anyway? "
                        );
                        if !answer()?.eq_ignore_ascii_case("y") {
                            println!("Nothing was applied.\n\n");
                            if quit {
                                break;
                            }
                            continue;
                        }
                    }
                }
                edits.work(&c.path, expected, result, repo)?;
            }
        }
        println!();
        if quit {
            break;
        }
    }
    if !shown && action != Action::Stash {
        println!(
            "{}",
            if binary {
                "Only binary files changed."
            } else {
                "No changes."
            }
        );
    }
    Ok((index, edits))
}

/// Save selected hunks relative to HEAD, but always capture the entire
/// current index in the second parent. Publish the ref before cleaning up.
pub(super) fn stash(
    repo: &Repository,
    head: ObjectId,
    opts: &puregit::checkout::StashOptions<'_>,
    spec: &Pathspec,
) -> Result<Option<ObjectId>, Fail> {
    use puregit::tree_builder::write_tree_from_index;
    let mut lock = repo.lock_index()?;
    let mut diff = DiffOpts::porcelain(repo)?;
    diff.presentation = Default::default();
    let (index, mut edits) = choose(repo, Action::Stash, diff, spec, None)?;
    if index
        .entries
        .iter()
        .any(|e| e.stage != 0 || e.extended_flags & EXT_INTENT_TO_ADD != 0)
    {
        return Err("cannot stash unresolved or intent-to-add entries".into());
    }
    if edits.index.is_empty() {
        return if edits.changes {
            Err(Fail::Code(1, "No changes selected".into()))
        } else {
            Ok(None)
        };
    }
    let wd = open_work_dir(&work_tree(repo, "stash")?)?;
    edits.check(&wd)?;
    let base = read_commit(repo, &head)?.tree;
    let clean = repo.index_from_tree(&base)?;
    if !opts.keep_index {
        if index
            .entries
            .iter()
            .any(|e| e.extended_flags & EXT_SKIP_WORKTREE != 0)
        {
            return Err("cannot reset a sparse index with stash --patch".into());
        }
        lock.prepare(&clean)?;
    }
    let selected = update_index(repo, clean, std::mem::take(&mut edits.index))?;
    let staged = write_tree_from_index(repo.objects(), &index)?;
    let tree = write_tree_from_index(repo.objects(), &selected)?;
    if tree == base {
        return Err(Fail::Code(1, "No changes selected".into()));
    }
    let who = ident(repo, "COMMITTER")?;
    let id = repo.write_stash_snapshot(&head, &who, opts, staged, tree, None)?;
    if repo.head_id()? != head {
        return Err("HEAD changed while stashing".into());
    }
    edits.check(&wd)?;
    repo.store_stash(&id, opts.message)?;
    if opts.keep_index {
        apply::publish(Some(&wd), &edits.original, &edits.ready, None)?;
    } else {
        apply::publish(Some(&wd), &edits.original, &edits.ready, Some(lock))?;
    }
    Ok(Some(id))
}
