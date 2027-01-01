//! Render patch pairs in the order of the new series, retaining the
//! original position of each dropped patch.
use super::*;

const RESET: &[u8] = b"\x1b[m";

fn line(out: &mut Vec<u8>, text: &[u8], opts: &Options) {
    out.extend(b"    ");
    if !opts.color {
        out.extend(text);
    } else if let Some(label) = text.strip_prefix(b"@@") {
        if opts.dual {
            out.extend(b"\x1b[7m");
        }
        out.extend(b"\x1b[36m@@");
        if !label.is_empty() {
            out.extend(b"\x1b[m \x1b[m");
            out.extend(label.trim_ascii_start());
        }
        out.extend(RESET);
    } else {
        let outer = text[0];
        let inner = &text[1..];
        let changed = outer != b' ';
        let color = if outer == b'+' {
            b"\x1b[32m"
        } else {
            b"\x1b[31m"
        };
        if changed && opts.dual {
            out.extend(b"\x1b[7m");
            out.extend(color);
            out.push(outer);
            out.extend(RESET);
            if inner.is_empty() {
                out.push(b'\n');
                return;
            }
            let weight = if outer == b'+' { b'1' } else { b'2' };
            out.extend(b"\x1b[");
            out.push(weight);
            if inner.starts_with(b"+") {
                out.extend(b";32");
            }
            if inner.starts_with(b"-") {
                out.extend(b";31");
            }
            out.push(b'm');
            out.extend(inner);
        } else if outer == b'+' {
            out.extend(color);
            out.push(outer);
            if !inner.is_empty() {
                out.extend(RESET);
                out.extend(color);
                out.extend(inner);
            }
        } else {
            if changed {
                out.extend(color);
            } else if opts.dual {
                match inner.first() {
                    Some(b'+') => out.extend(b"\x1b[32m"),
                    Some(b'-') => out.extend(b"\x1b[31m"),
                    Some(b'@') => out.extend(b"\x1b[36m"),
                    _ => (),
                }
            }
            out.extend(text);
        }
        out.extend(RESET);
    }
    out.push(b'\n');
}

fn compare(
    repo: &Repository,
    out: &mut Vec<u8>,
    opts: &Options,
    a: &Patch,
    b: &Patch,
) -> CmdResult {
    let f = opts.diff.formats(Formats::PATCH)?;
    let (tab, end) = if opts.diff.nul {
        ('\0', '\0')
    } else {
        ('\t', '\n')
    };
    if f.names {
        write!(out, "    b{end}")?;
    }
    if f.name_status {
        write!(out, "    M{tab}a{end}")?;
    }
    if f.raw {
        let zero = "0".repeat(opts.diff.abbrev.min(repo.algo().hex_len()));
        write!(out, "    :100644 100644 {zero} {zero} M{tab}a{end}")?;
    }
    if a.text != b.text && (f.numstat || f.stat || f.shortstat) {
        let (ins, del) = puregit::diff::count_changes_with(&a.text, &b.text, &opts.diff.hunks);
        if f.numstat {
            let name = if opts.diff.nul { "\0a\0b" } else { "a => b" };
            write!(out, "    {ins}\t{del}\t{name}{end}")?;
        }
        if f.stat {
            out.extend(b"    ");
            Differ::new(repo, opts.diff.clone()).stat_graph(
                &[FileStat {
                    name: b"a => b".to_vec(),
                    counts: Counts::Lines(ins, del),
                }],
                out,
            );
        }
        if f.stat || f.shortstat {
            write!(out, "    {}", change_totals(1, ins, del))?;
        }
    }
    if !f.patch {
        return Ok(());
    }
    if f.stat || f.numstat || f.shortstat || f.raw {
        out.extend(b"    \n");
    }
    if a.text == b.text {
        return Ok(());
    }
    let hunks = puregit::diff::hunks_with_heading(&a.text, &b.text, &opts.diff.hunks, |line| {
        let line = line.trim_ascii_end();
        line.strip_prefix(b"@@ ")
            .or_else(|| line.strip_prefix(b" ## ")?.strip_suffix(b" ##"))
    });
    let mut rest = &hunks[..];
    while !rest.is_empty() {
        let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
        let h = &rest[..end];
        rest = &rest[(end + 1).min(rest.len())..];
        if h.starts_with(b"@@ ") {
            let at = h[3..]
                .windows(2)
                .position(|s| s == b"@@")
                .ok_or("missing hunk header")?;
            line(out, &h[3 + at..], opts);
            if opts.diff.presentation.words_enabled() {
                let end = rest
                    .windows(4)
                    .position(|w| w == b"\n@@ ")
                    .map_or(rest.len(), |p| p + 1);
                let mut rendered = Vec::new();
                opts.diff
                    .presentation
                    .render(&mut rendered, &rest[..end], None)?;
                let porcelain = opts.diff.presentation.porcelain();
                let mut first = true;
                for row in rendered.split_inclusive(|&c| c == b'\n') {
                    if first {
                        out.extend(b"    ");
                        if porcelain && row == b"~\n" {
                            out.extend(b" \n");
                        }
                    }
                    out.extend(row);
                    first = !porcelain || row == b"~\n";
                }
                rest = &rest[end..];
            }
        } else if !h.is_empty() {
            line(out, h, opts);
        }
    }
    Ok(())
}

pub(super) fn entry(
    repo: &Repository,
    opts: &Options,
    width: usize,
    old: Option<(usize, &Patch)>,
    new: Option<(usize, &Patch)>,
) -> CmdResult {
    let n = opts.diff.abbrev.min(repo.algo().hex_len());
    let label = |pair: Option<(usize, &Patch)>| match pair {
        Some((i, p)) => format!("{:>width$}:  {}", i + 1, abbrev_len(repo, &p.id, n)),
        None => format!("{:>width$}:  {}", "-", "-".repeat(n)),
    };
    let (mark, subject) = match (old, new) {
        (Some((_, a)), Some((_, b))) => (if a.text == b.text { '=' } else { '!' }, &a.subject),
        (Some((_, a)), None) => ('<', &a.subject),
        (None, Some((_, b))) => ('>', &b.subject),
        _ => return Ok(()),
    };
    let (a, b) = (label(old), label(new));
    let mut out = Vec::new();
    if opts.color && mark == '!' {
        writeln!(
            out,
            "\x1b[31m{a} \x1b[m\x1b[33m!\x1b[m\x1b[32m {b}\x1b[m\x1b[33m {subject}\x1b[m"
        )?;
    } else if opts.color {
        let color = match mark {
            '<' => 31,
            '>' => 32,
            _ => 33,
        };
        writeln!(out, "\x1b[{color}m{a} {mark} {b} {subject}\x1b[m")?;
    } else {
        writeln!(out, "{a} {mark} {b} {subject}")?;
    }
    if let (Some((_, a)), Some((_, b))) = (old, new) {
        compare(repo, &mut out, opts, a, b)?;
    }
    emit(&out);
    Ok(())
}
