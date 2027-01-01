//! Keep display order independent of the lock order and of advertisement order.
use super::*;
use puregit::refs::{RefChange, RefEdit};

pub(super) struct Update {
    src: String,
    dst: String,
    pub new: ObjectId,
    pub force: bool,
    rank: usize,
}

impl Update {
    pub fn new(source: &AdvertisedRef, dst: String, rank: usize) -> Self {
        Self {
            src: source.name.clone(),
            new: source.id,
            dst,
            force: false,
            rank,
        }
    }
}

struct Row<'a> {
    flag: char,
    summary: String,
    src: String,
    dst: &'a str,
    old: ObjectId,
    new: ObjectId,
    reason: &'static str,
}

fn short(name: &str) -> &str {
    ["refs/heads/", "refs/remotes/", "refs/tags/"]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .unwrap_or(name)
}

fn compact(name: &str, part: &str) -> String {
    for (offset, _) in name.match_indices(part) {
        let (before, suffix) = name.split_at(offset);
        let after = &suffix[part.len()..];
        if (before.is_empty() || before.ends_with('/'))
            && (after.is_empty() || after.starts_with('/'))
        {
            return format!("{before}*{after}");
        }
    }
    name.into()
}

fn display(rows: &[Row<'_>], url: &str, opts: &Options, abbrev: usize, terse: bool) {
    if opts.quiet || rows.is_empty() {
        return;
    }
    if opts.porcelain {
        for r in rows {
            println!("{} {} {} {}", r.flag, r.old, r.new, r.dst);
        }
        return;
    }
    eprintln!("From {}", description("HEAD", url));
    let width = if rows.iter().any(|r| r.flag == '!') {
        0
    } else {
        2 * abbrev + 3
    };
    let cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(80usize);
    let left = rows
        .iter()
        .filter(|r| width + 8 + r.src.len() + short(r.dst).len() <= cols)
        .map(|r| r.src.chars().count())
        .max()
        .unwrap_or(0)
        .max(10);
    for r in rows {
        let mut dst = short(r.dst).to_owned();
        let mut src = r.src.clone();
        if terse && src != dst {
            if src.len() < dst.len() {
                dst = compact(&dst, &src);
            } else {
                src = compact(&src, &dst);
            }
        }
        let width = if r.flag == '-' { 2 * abbrev + 3 } else { width };
        let suffix = if r.reason.is_empty() {
            String::new()
        } else {
            format!("  ({})", r.reason)
        };
        eprintln!(
            " {} {:<width$} {src:<left$} -> {dst}{suffix}",
            r.flag, r.summary
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish(
    repo: &Repository,
    source: &Repository,
    cfg: &Config,
    opts: &Options,
    url: &str,
    name: &str,
    existing: &BTreeMap<String, ObjectId>,
    updates: &BTreeMap<String, Update>,
    heads: &[Update],
    stale: &[(String, ObjectId)],
) -> CmdResult {
    let zero = ObjectId::zero(repo.algo());
    let abbrev = network::abbreviation(cfg, repo.algo());
    let show_forced = opts
        .show_forced
        .or_else(|| cfg.get_bool("fetch", None, "showForcedUpdates"))
        .unwrap_or(true);
    let mut rows = Vec::new();
    let mut edits = Vec::new();
    let mut logs = Vec::new();
    for (dst, id) in stale {
        edits.push(RefEdit {
            name: dst.clone(),
            expected: Expected::from(*id),
            change: RefChange::Delete,
        });
        rows.push(Row {
            flag: '-',
            summary: "[deleted]".into(),
            src: "(none)".into(),
            dst,
            old: *id,
            new: zero,
            reason: "",
        });
    }
    let mut ordered: Vec<_> = updates.values().chain(heads).collect();
    ordered.sort_by_key(|u| (u.rank, &u.src));
    let mut ancestry = BTreeMap::new();
    let mut rejected = false;
    for u in ordered {
        let dst = &u.dst;
        let old = existing.get(dst).copied().unwrap_or(zero);
        let new = u.new;
        if old == new && !opts.verbose {
            continue;
        }
        let tag = u.src.starts_with("refs/tags/");
        let kind = if tag {
            "tag"
        } else if u.src.starts_with("refs/heads/") || u.src == "HEAD" {
            "branch"
        } else {
            "ref"
        };
        let branch = dst.starts_with("refs/heads/");
        let mut reason = "";
        let (flag, summary, action) = if dst == "FETCH_HEAD" {
            ('*', kind.into(), "")
        } else if old == new {
            ('=', "[up to date]".into(), "")
        } else if !source.objects().contains(&new) {
            return Err(format!("remote did not send {new}").into());
        } else if branch && !matches!(source.read_object(&new)?, Object::Commit(_)) {
            reason = "not a commit";
            ('!', "[rejected]".into(), "")
        } else if old.is_zero() {
            (
                '*',
                format!("[new {kind}]"),
                if tag { "storing tag" } else { "storing head" },
            )
        } else if dst.starts_with("refs/tags/") {
            if u.force {
                ('t', "[tag update]".into(), "updating tag")
            } else {
                reason = "would clobber existing tag";
                ('!', "[rejected]".into(), "")
            }
        } else {
            let ff = if !branch && (!show_forced || opts.quiet && opts.dry) {
                true
            } else if let Some(ff) = ancestry.get(&(old, new)) {
                *ff
            } else {
                let ff = puregit::walk::is_ancestor(source.objects(), &old, &new)?;
                ancestry.insert((old, new), ff);
                ff
            };
            let range = |dots: &str| {
                if opts.quiet || opts.porcelain {
                    String::new()
                } else {
                    format!(
                        "{}{dots}{}",
                        abbrev_len(repo, &old, abbrev),
                        abbrev_len(source, &new, abbrev)
                    )
                }
            };
            if ff {
                (' ', range(".."), "fast-forward")
            } else if u.force || !branch {
                reason = "forced update";
                ('+', range("..."), "forced-update")
            } else {
                reason = "non-fast-forward";
                ('!', "[rejected]".into(), "")
            }
        };
        rejected |= flag == '!';
        if !action.is_empty() {
            edits.push(RefEdit {
                name: dst.clone(),
                expected: if old.is_zero() {
                    Expected::Missing
                } else {
                    Expected::from(old)
                },
                change: RefChange::Set(Reference::Direct(new)),
            });
            logs.push((dst, old, new, action));
        }
        rows.push(Row {
            flag,
            summary,
            src: short(&u.src).into(),
            dst,
            old,
            new,
            reason,
        });
    }
    if !(opts.dry || opts.atomic && rejected || edits.is_empty()) {
        // Prepare the accepted subset together. A single namespace scan and
        // rewrite of packed-refs covers all new and pruned branches.
        repo.refs().prepare(&edits)?.commit()?;
        let remote = network::display_url(name);
        for (dst, old, new, action) in logs {
            repo.write_reflog(dst, &old, &new, &format!("fetch {remote}: {action}"));
        }
    }
    display(
        &rows,
        url,
        opts,
        abbrev,
        cfg.get("fetch", None, "output") == Some("compact"),
    );
    if rejected {
        return Err(Fail::Code(1, String::new()));
    }
    Ok(())
}
