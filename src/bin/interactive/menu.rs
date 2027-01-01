//! Interactive staging menu. Recompute the view between operations and
//! hold the index lock from selection through publication for each edit.
use super::*;
use puregit::repository::Stage;
use puregit::status::{StatusOptions, UntrackedFiles, status_with};

const MENU: &str = "*** Commands ***
  1: [s]tatus\t  2: [u]pdate\t  3: [r]evert\t  4: [a]dd untracked
  5: [p]atch\t  6: [d]iff\t  7: [q]uit\t  8: [h]elp
What now> ";
const HELP: &str = "status        - show paths with changes
update        - add working tree state to the staged set of changes
revert        - revert staged set of changes back to the HEAD version
patch         - pick hunks and update selectively
diff          - view diff between HEAD and index
add untracked - add contents of untracked files to the staged set of changes";
const SELECT_HELP: &str = "Prompt help:
1          - select a single item
3-5        - select a range of items
2-3,6-9    - select multiple ranges
foo        - select item based on unique prefix
-...       - unselect specified items
*          - choose all items
           - (empty) finish selecting";

#[derive(Default)]
struct Row {
    staged: Option<String>,
    unstaged: Option<String>,
}
type Rows = BTreeMap<Vec<u8>, Row>;

fn summary(repo: &Repository, spec: &Pathspec, cmd: usize) -> Result<Rows, Fail> {
    let mut rows = Rows::new();
    if cmd == 4 {
        let opts = StatusOptions::new()
            .with_renames(None)
            .with_untracked(UntrackedFiles::All);
        for path in status_with(repo, &opts)?.untracked {
            if !path.ends_with(b"/") && spec.matches(&path) {
                rows.insert(path, Row::default());
            }
        }
        return Ok(rows);
    }
    let (index, work) = unstaged(repo, spec)?;
    let cached = staged(repo, &index, spec, None)?;
    let differ = Differ::new(repo, DiffOpts::porcelain(repo)?);
    for (changes, staging) in [(&cached, true), (&work, false)] {
        let stats = differ.stats(changes)?;
        for (change, stat) in changes.iter().zip(stats) {
            let count = match stat.counts {
                Counts::Lines(a, b) => format!("+{a}/-{b}"),
                Counts::Binary(..) => "binary".to_owned(),
                Counts::Unmerged => continue,
            };
            let row = rows.entry(change.path.clone()).or_default();
            if staging {
                row.staged = Some(count);
            } else {
                row.unstaged = Some(count);
            }
        }
    }
    rows.retain(|_, r| match cmd {
        2 | 5 => r.unstaged.is_some(),
        3 | 6 => r.staged.is_some(),
        _ => true,
    });
    Ok(rows)
}

fn render(rows: &Rows, cmd: usize, selected: &BTreeSet<usize>) {
    if rows.is_empty() {
        return;
    }
    println!("           staged     unstaged path");
    let names: Vec<_> = rows.keys().map(|s| quote_path(s)).collect();
    for (i, (name, row)) in names.iter().zip(rows.values()).enumerate() {
        let n = i + 1;
        let mark = if selected.contains(&n) { '*' } else { ' ' };
        print!("{mark}{n:2}: ");
        if cmd != 4 {
            print!(
                "{:>12} {:>12} ",
                row.staged.as_deref().unwrap_or("unchanged"),
                row.unstaged.as_deref().unwrap_or("nothing")
            );
        }
        if cmd != 1 {
            // Sorted neighbours suffice to find a unique prefix.
            let prefix = (1..=4).find_map(|len| {
                let p = name.get(..len)?;
                let prev = i.checked_sub(1).and_then(|j| names.get(j));
                (!prev
                    .into_iter()
                    .chain(names.get(i + 1))
                    .any(|s| s.starts_with(p)))
                .then_some(p)
            });
            if let Some(p) = prefix {
                println!("[{p}]{}", &name[p.len()..]);
                continue;
            }
        }
        println!("{name}");
    }
}

fn input(prompt: &str) -> Result<Option<String>, Fail> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line)? == 0 {
        println!();
        return Ok(None);
    }
    Ok(Some(line.trim().to_owned()))
}

fn range(token: &str, rows: &Rows) -> Option<(usize, usize)> {
    if token == "*" {
        return Some((1, rows.len()));
    }
    if let Some((a, b)) = token.split_once('-')
        && let Ok(start) = a.parse()
    {
        let end = if b.is_empty() {
            rows.len()
        } else {
            b.parse().ok()?
        };
        return Some((start, end));
    }
    if let Ok(n) = token.parse() {
        return Some((n, n));
    }
    let mut found = rows
        .keys()
        .enumerate()
        .filter(|(_, p)| p.starts_with(token.as_bytes()));
    let n = found.next()?.0 + 1;
    found.next().is_none().then_some((n, n))
}

fn pick(rows: Rows, cmd: usize) -> Result<Vec<Vec<u8>>, Fail> {
    let label = match cmd {
        2 => "Update",
        3 => "Revert",
        4 => "Add untracked",
        5 => "Patch update",
        6 => "Review diff",
        _ => unreachable!(),
    };
    if rows.is_empty() {
        match cmd {
            4 => println!("No untracked files."),
            5 => eprintln!("No changes."),
            _ => (),
        }
        return Ok(Vec::new());
    }
    let mut selected = BTreeSet::new();
    loop {
        render(&rows, cmd, &selected);
        let Some(line) = input(&format!("{label}>> "))? else {
            return Ok(Vec::new());
        };
        if line.is_empty() {
            break;
        }
        if line == "?" {
            println!("{SELECT_HELP}");
            continue;
        }
        for token in line.split([',', ' ', '\t']).filter(|s| !s.is_empty()) {
            let name = token.strip_prefix('-').unwrap_or(token);
            let Some((start, end)) =
                range(name, &rows).filter(|&(a, b)| a > 0 && a <= b && b <= rows.len())
            else {
                eprintln!("Huh ({token})?");
                continue;
            };
            for i in start..=end {
                if name != token {
                    selected.remove(&i);
                } else {
                    selected.insert(i);
                }
            }
        }
        if line == "*" || (cmd == 6 && !selected.is_empty()) {
            break;
        }
    }
    Ok(rows
        .into_keys()
        .enumerate()
        .filter_map(|(i, p)| selected.contains(&(i + 1)).then_some(p))
        .collect())
}

fn operation(repo: &Repository, spec: &Pathspec, cmd: usize) -> CmdResult {
    let lock = (!matches!(cmd, 1 | 6))
        .then(|| repo.lock_index())
        .transpose()?;
    let rows = summary(repo, spec, cmd)?;
    if cmd == 1 {
        render(&rows, 1, &BTreeSet::new());
        return Ok(());
    }
    let paths = pick(rows, cmd)?;
    if paths.is_empty() {
        return Ok(());
    }
    let exact = Pathspec::from_items(
        paths
            .iter()
            .map(|p| {
                let mut magic = pathspec::Magic::default();
                magic.literal = true;
                PathspecItem::new(p, magic, p.clone(), 0)
            })
            .collect(),
    );
    let mut opts = DiffOpts::porcelain(repo)?;
    opts.presentation = Default::default();
    if cmd == 6 {
        let changes = staged(repo, &repo.index()?, &exact, None)?;
        let mut out = Vec::new();
        Differ::new(repo, opts).print(&changes, Formats::PATCH, &mut out)?;
        emit(&out);
        return Ok(());
    }
    let mut lock = lock.ok_or("missing index lock")?;
    if cmd == 5 {
        let (index, edits) = choose(repo, Action::Stage, opts, &exact, None)?;
        if !edits.index.is_empty() {
            lock.prepare(&update_index(repo, index, edits.index)?)?;
            lock.publish()?;
        }
        return Ok(());
    }
    let mut index = repo.index()?;
    let count = paths.len();
    let verb = if cmd == 3 {
        let changes = staged(repo, &index, &exact, None)?;
        // Reuse the HEAD entry directly, even for large binary files.
        let selected: BTreeSet<_> = paths.iter().collect();
        index.entries.retain(|e| !selected.contains(&e.path));
        for change in changes.into_iter().filter(|c| selected.contains(&c.path)) {
            if let Some((mode, id)) = change.old {
                index.entries.push(puregit::checkout::fresh_entry(
                    &change.path,
                    FileMode::from_mode_bits(mode)?,
                    id,
                ));
            } else {
                println!("note: {} is untracked now.", quote_path(&change.path));
            }
        }
        index = sorted_index(index)?;
        "reverted"
    } else {
        let edits = paths.into_iter().map(|path| (path, Stage::File)).collect();
        repo.stage_paths(&mut index, &edits)?;
        if cmd == 2 { "updated" } else { "added" }
    };
    lock.prepare(&index)?;
    lock.publish()?;
    println!("{verb} {count} path{}", if count == 1 { "" } else { "s" });
    Ok(())
}

pub(crate) fn run(args: &[Vec<u8>]) -> CmdResult {
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let mut paths = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_slice() {
            b"-i" | b"--interactive" => (),
            b"--" => {
                paths.extend(args);
                break;
            }
            _ if arg.starts_with(b"-") => {
                return Err(unknown_option("add", &lossy(arg), "-i [--] [<path>...]"));
            }
            _ => paths.push(arg),
        }
    }
    let spec = cwd.pathspec(&paths)?;
    operation(&repo, &spec, 1)?;
    println!();
    let commands = [
        "status",
        "update",
        "revert",
        "add untracked",
        "patch",
        "diff",
        "quit",
        "help",
    ];
    while let Some(line) = input(MENU)? {
        if line == "?" {
            println!(
                "Prompt help:\n1          - select a numbered item\nfoo        - select item based on unique prefix\n           - (empty) select nothing"
            );
            continue;
        }
        if line.is_empty() {
            continue;
        }
        let cmd = line.parse::<usize>().ok().or_else(|| {
            commands
                .iter()
                .position(|s| s.starts_with(&line))
                .map(|n| n + 1)
        });
        match cmd {
            Some(7) => break,
            Some(8) => println!("{HELP}"),
            Some(n @ 1..=6) => {
                operation(&repo, &spec, n)?;
                if n != 5 {
                    println!();
                }
            }
            _ => eprintln!("Huh ({line})?"),
        }
    }
    println!("Bye.");
    Ok(())
}
