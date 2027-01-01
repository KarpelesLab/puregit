use super::*;

/// `log [<options>] [<rev>...] [--] [<path>...]`. `-p` and the other diff
/// options add each commit's changes; a merge has none unless `--cc` or `-c`
/// asks for its combined diff, as in git. Paths limit both the changes and the
/// commits (see [`LogWalk`]).
pub(super) fn cmd_log(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut opts = DiffOpts::porcelain(&repo)?;
    let mut pretty = Pretty::Medium;
    let mut merges = MergeDiff::Omit;
    let mut max: Option<usize> = None;
    let mut before = Vec::new();
    // A negative number is no limit.
    let count = |v: &str| -> Result<Option<usize>, Fail> {
        match v.parse::<i64>() {
            Ok(n) => Ok(usize::try_from(n).ok()),
            Err(_) => Err(Fail::Fatal(format!("'{v}': not an integer"))),
        }
    };
    let dashes = args.iter().position(|a| a == "--");
    let mut given = args[..dashes.unwrap_or(args.len())].iter();
    while let Some(a) = given.next() {
        let a = a.as_str();
        let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
        if a == "-n" || a == "--max-count" {
            let v = given
                .next()
                .ok_or_else(|| Fail::Code(128, format!("error: {a} requires an argument")))?;
            max = count(v)?;
        } else if let Some(v) = a.strip_prefix("--max-count=") {
            max = count(v)?;
        } else if let Some(v) = a.strip_prefix('-').filter(|v| digits(v)) {
            max = count(v)?;
        } else if let Some(v) = a.strip_prefix("-n") {
            max = count(v)?;
        } else if !a.starts_with('-') {
            before.push(a.to_string());
        } else if !CommitPrinter::take(a, &mut opts, &mut pretty, &mut merges)? {
            return Err(Fail::Fatal(format!("unrecognized argument: {a}")));
        }
    }
    let cwd = Cwd::of(&repo)?;
    let (revs, spec) =
        split_revs_and_paths(&repo, &cwd, &before, dashes.map(|at| &args[at + 1..]))?;
    let mut tips = Vec::new();
    if revs.is_empty() {
        match repo.head_id() {
            Ok(h) => tips.push(h),
            Err(_) => {
                let b = head_branch(&repo).unwrap_or_else(|| "HEAD".into());
                return Err(format!(
                    "your current branch '{}' does not have any commits yet",
                    shorten_ref(&b)
                )
                .into());
            }
        }
    }
    for r in &revs {
        tips.push(resolve_commit(&repo, r)?);
    }
    // `--cc` and `-c` ask for patches unless something else is asked for.
    let default = Formats {
        patch: merges != MergeDiff::Omit,
        ..Formats::NONE
    };
    let mut walk = LogWalk::new(&repo, &tips, &spec)?;
    let mut printer = CommitPrinter::new(&repo, opts, pretty, merges, default, spec.clone())?;
    let mut left = max.unwrap_or(usize::MAX);
    while left > 0
        && let Some((id, c)) = walk.next()?
    {
        left -= 1;
        let mut out = Vec::new();
        printer.commit(&id, c, &mut out)?;
        emit(&out);
    }
    Ok(())
}
