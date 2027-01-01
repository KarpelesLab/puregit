//! Compare revisions of a patch series, including dropped, added,
//! reordered and reworded commits.
use super::*;
use puregit::diff::HunkOptions;
mod assignment;
mod render;
mod series;

const SYN: &str = "[<options>] <old-base>..<old-tip> <new-base>..<new-tip>\n   or: git range-diff [<options>] <old-tip>...<new-tip>\n   or: git range-diff [<options>] <base> <old-tip> <new-tip>";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Merges {
    Skip,
    First,
    Separate,
    Remerge,
    Off,
}

struct Options {
    diff: DiffOpts,
    factor: u32,
    limit: u64,
    left: bool,
    right: bool,
    merges: Merges,
    color: bool,
    dual: bool,
}

struct Patch {
    id: ObjectId,
    text: Vec<u8>,
    offset: usize,
    size: usize,
    subject: String,
}

impl Patch {
    fn key(&self) -> &[u8] {
        if self.size == 0 {
            &self.text
        } else {
            self.diff()
        }
    }

    fn diff(&self) -> &[u8] {
        &self.text[self.offset..]
    }
}

fn memory(value: &str) -> Option<u64> {
    let (num, factor) = match value.as_bytes().last()?.to_ascii_lowercase() {
        b'k' => (&value[..value.len() - 1], 1 << 10),
        b'm' => (&value[..value.len() - 1], 1 << 20),
        b'g' => (&value[..value.len() - 1], 1 << 30),
        _ => (value, 1),
    };
    num.parse::<u64>().ok()?.checked_mul(factor)
}

fn ranges(repo: &Repository, args: &[&str]) -> Result<[(ObjectId, ObjectId); 2], Fail> {
    let invalid = || {
        Fail::Usage(format!(
            "fatal: need two commit ranges\n\nusage: git range-diff {SYN}"
        ))
    };
    let resolve = |v: &str| resolve_commit(repo, if v.is_empty() { "HEAD" } else { v });
    let pair = |v: &str| -> Result<_, Fail> {
        let (a, b) = v.split_once("..").ok_or_else(invalid)?;
        if a == b {
            return Err(invalid());
        }
        Ok((resolve(a)?, resolve(b)?))
    };
    Ok(match args {
        [range] => {
            let (a, b) = range.split_once("...").ok_or_else(invalid)?;
            let (a, b) = (resolve(a)?, resolve(b)?);
            [(b, a), (a, b)]
        }
        [a, b] => [pair(a)?, pair(b)?],
        [base, a, b] => {
            let base = resolve(base)?;
            [(base, resolve(a)?), (base, resolve(b)?)]
        }
        _ => return Err(invalid()),
    })
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut opts = Options {
        diff: DiffOpts::porcelain(&repo)?,
        factor: 60,
        limit: 4 << 30,
        left: false,
        right: false,
        color: false,
        dual: true,
        merges: Merges::Skip,
    };
    let mut selection = notes::Selection::default();
    let mut spec = Pathspec::default();
    let mut positions = Vec::new();
    let mut rest = args.iter().map(String::as_str);
    let bad = || usage("range-diff", SYN);
    while let Some(arg) = rest.next() {
        let (key, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let mut value = || attached.or_else(|| rest.next()).ok_or_else(bad);
        match key {
            "--" => {
                spec = Cwd::of(&repo)?.pathspec(&rest.collect::<Vec<_>>())?;
                break;
            }
            "--creation-factor" => opts.factor = value()?.parse().map_err(|_| bad())?,
            "--no-creation-factor" => opts.factor = 0,
            "--max-memory" => opts.limit = memory(value()?).ok_or_else(bad)?,
            "--no-max-memory" => opts.limit = u64::MAX,
            "--exit-code" | "--no-exit-code" => (),
            "--quiet" => {
                opts.diff.take("-s")?;
            }
            "--left-only" => opts.left = true,
            "--right-only" => opts.right = true,
            "--no-left-only" => opts.left = false,
            "--no-right-only" => opts.right = false,
            "--dual-color" => opts.dual = true,
            "--no-dual-color" => opts.dual = false,
            "--diff-merges" => {
                opts.merges = match value()? {
                    "first-parent" | "1" => Merges::First,
                    "separate" | "m" | "on" => Merges::Separate,
                    "remerge" | "r" => Merges::Remerge,
                    "off" | "none" => Merges::Off,
                    _ => return Err(bad()),
                }
            }
            "--no-diff-merges" | "--no-remerge-diff" => opts.merges = Merges::Off,
            "--remerge-diff" => opts.merges = Merges::Remerge,
            "--compact-summary" => {
                opts.diff.take("--stat")?;
            }
            "-U" if attached.is_none() => {
                opts.diff.hunks.context = value()?.parse().map_err(|_| bad())?
            }
            _ if selection.take(arg) || opts.diff.take(arg)? => (),
            _ if arg.starts_with('-') => return Err(unknown_option("range-diff", arg, SYN)),
            _ => positions.push(arg),
        }
    }
    opts.color = opts.diff.presentation.color_enabled();
    if opts.left && opts.right {
        return Err(Fail::Code(
            255,
            "error: options '--left-only' and '--right-only' cannot be used together".into(),
        ));
    }
    let [old, new] = ranges(&repo, &positions)?;
    let notes = selection.load(&repo, &Pretty::Medium)?.unwrap_or_default();
    let a = series::collect(&repo, old, &opts, &spec, &notes)?;
    let b = series::collect(&repo, new, &opts, &spec, &notes)?;
    let pairs = assignment::pair(&a, &b, &opts)?;
    let mut matched = vec![false; a.len()];
    for &i in pairs.iter().flatten() {
        matched[i] = true;
    }
    let mut seen = vec![false; a.len()];
    let mut cursor = 0;
    let width = a.len().max(b.len()).to_string().len();
    for j in 0..=b.len() {
        while cursor < a.len() && (seen[cursor] || !matched[cursor]) {
            if !seen[cursor] && !opts.right {
                render::entry(&repo, &opts, width, Some((cursor, &a[cursor])), None)?;
            }
            cursor += 1;
        }
        if j == b.len() {
            break;
        }
        if let Some(i) = pairs[j] {
            seen[i] = true;
            render::entry(&repo, &opts, width, Some((i, &a[i])), Some((j, &b[j])))?;
        } else if !opts.left {
            render::entry(&repo, &opts, width, None, Some((j, &b[j])))?;
        }
    }
    Ok(())
}
