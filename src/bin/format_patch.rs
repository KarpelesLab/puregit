//! Emit a series of RFC 2822 messages as an mbox or individual patch files.
use super::*;
const SYN: &str = "[--stdout | -o <dir>] [--root] [-<n>] [<range>] [-- <paths>...]";

struct Series<'a> {
    numbered: Option<bool>,
    start: usize,
    version: String,
    prefix: &'a str,
    keep: bool,
    zero: bool,
    signoff: Option<Signature>,
    signature: &'a str,
    sender: Option<String>,
    headers: Vec<&'a str>,
    to: Vec<&'a str>,
    cc: Vec<&'a str>,
    stat: bool,
    summary: bool,
}

fn safe_header(value: &str) -> Result<&str, Fail> {
    if value.contains(['\r', '\n', '\0']) {
        return Err("invalid mail header".into());
    }
    Ok(value)
}

// Fold between words, and never split a UTF-8 character across encoded words.
fn header(text: &str, mut column: usize, phrase: bool) -> String {
    if text.is_ascii() && !text.contains("=?") {
        if phrase && text.contains(['(', ')', '<', '>', '@', ',', ';', ':', '"', '\\', '[', ']']) {
            return format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
        }
        let mut out = String::new();
        for (n, word) in text.split(' ').enumerate() {
            if n > 0 {
                if column + word.len() + 1 > 78 {
                    out.push('\n');
                    column = 0;
                }
                out.push(' ');
                column += 1;
            }
            out.push_str(word);
            column += word.len();
        }
        return out;
    }
    let mut out = String::new();
    let mut part = String::new();
    for ch in text.chars() {
        let mut encoded = String::new();
        for b in ch.to_string().bytes() {
            if b.is_ascii_graphic()
                && !b"=?_".contains(&b)
                && (!phrase || b.is_ascii_alphanumeric() || b"!*+-/".contains(&b))
            {
                encoded.push(b as char);
            } else {
                encoded.push_str(&format!("={b:02X}"));
            }
        }
        if column + 12 + part.len() + encoded.len() > 78 || part.len() + encoded.len() > 63 {
            if !part.is_empty() {
                out.push_str(&format!("=?UTF-8?q?{part}?="));
                part.clear();
            }
            out.push_str("\n ");
            column = 1;
        }
        part.push_str(&encoded);
    }
    format!("{out}=?UTF-8?q?{part}?=")
}

fn filename(subject: &str, len: usize) -> String {
    let mut name = String::new();
    let mut dash = false;
    for c in subject.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.') {
            if dash && !name.is_empty() {
                name.push('-');
            }
            dash = false;
            if c != '.' || !name.ends_with('.') {
                name.push(c);
            }
        } else {
            dash = true;
        }
        if name.len() >= len {
            break;
        }
    }
    name.truncate(len);
    name.trim_end_matches(['.', '-']).to_owned()
}

impl Series<'_> {
    fn message(
        &self,
        id: ObjectId,
        c: &mut Commit,
        n: usize,
        count: usize,
    ) -> Result<Vec<u8>, Fail> {
        if let Some(who) = &self.signoff {
            commit::signoff(&mut c.message, who);
        }
        let a = &c.author;
        let (y, mo, d, h, mi, s, wd) = local_fields(a.time, &a.tz);
        let original = person(a);
        let author = lossy(&original);
        safe_header(&author)?;
        let from = self.sender.as_deref().filter(|s| *s != author);
        let sender = from.map(str::to_owned).unwrap_or_else(|| {
            format!("{} <{}>", header(&lossy(&a.name), 6, true), lossy(&a.email))
        });
        let mut prefix = Vec::new();
        if !self.keep {
            if !self.prefix.is_empty() {
                prefix.push(self.prefix.to_owned());
            }
            if !self.version.is_empty() {
                prefix.push(self.version.clone());
            }
            if self.numbered.unwrap_or(count > 1) {
                prefix.push(format!("{n}/{}", self.start + (count - 1)));
            }
        }
        let mark = if prefix.is_empty() {
            String::new()
        } else {
            format!("[{}] ", prefix.join(" "))
        };
        let subject = subject_of(&c.message);
        let title = header(safe_header(&subject)?, 9 + mark.len(), false);
        let hash = if self.zero {
            "0".repeat(id.to_hex().len())
        } else {
            id.to_hex()
        };
        let mut out = Vec::new();
        writeln!(out, "From {hash} Mon Sep 17 00:00:00 2001\nFrom: {sender}")?;
        writeln!(
            out,
            "Date: {}, {d} {} {y} {h:02}:{mi:02}:{s:02} {}",
            WEEKDAYS[wd as usize],
            MONTHS[mo as usize - 1],
            lossy(&a.tz)
        )?;
        writeln!(out, "Subject: {mark}{title}")?;
        if !c.message.is_ascii() || !author.is_ascii() {
            out.extend(b"MIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\nContent-Transfer-Encoding: 8bit\n");
        }
        for line in &self.headers {
            writeln!(out, "{line}")?;
        }
        for (name, values) in [("To", &self.to), ("Cc", &self.cc)] {
            if !values.is_empty() {
                writeln!(out, "{name}: {}", values.join(",\n    "))?;
            }
        }
        out.push(b'\n');
        if from.is_some() {
            writeln!(out, "From: {author}\n")?;
        }
        out.extend(body_of(&c.message));
        Ok(out)
    }
}

fn output_dir(dir: &Path) -> Result<WorkDir, Fail> {
    let mut root = std::env::current_dir()?.join(dir);
    let mut names = Vec::new();
    while let Some(name) = root.file_name() {
        names.push(path_bytes(Path::new(name)));
        root.pop();
    }
    let wd = WorkDir::open(&root)?;
    if names.is_empty() {
        return Ok(wd);
    }
    names.reverse();
    let path = names.join(&b'/');
    wd.create_dir_all(&path)?;
    Ok(wd.subdir(&path)?)
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let bad = || usage("format-patch", SYN);
    let config = StatusConfig(repo.effective_config()?);
    let mut series = Series {
        numbered: None,
        start: 1,
        version: String::new(),
        prefix: config
            .get("format", None, "subjectPrefix")
            .unwrap_or("PATCH"),
        keep: false,
        zero: false,
        signoff: None,
        signature: config
            .get("format", None, "signature")
            .unwrap_or(env!("CARGO_PKG_VERSION")),
        headers: Vec::new(),
        to: Vec::new(),
        cc: Vec::new(),
        sender: None,
        stat: true,
        summary: true,
    };
    let (mut stdout, mut quiet, mut root, mut numbered_files) = (false, false, false, false);
    let mut directory = None;
    let mut suffix = config.get("format", None, "suffix").unwrap_or(".patch");
    let mut limit = None;
    let mut rev = None;
    let mut spec = Pathspec::default();
    let mut opts = DiffOpts::porcelain(&repo)?;
    opts.presentation = Default::default();
    opts.binary_patch = true;
    opts.take("--default-prefix")?;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let (key, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let mut value = || attached.or_else(|| args.next()).ok_or_else(bad);
        match key {
            "--" => {
                spec = Cwd::of(&repo)?.pathspec(&args.collect::<Vec<_>>())?;
                break;
            }
            "--stdout" => stdout = true,
            "-q" | "--quiet" => quiet = true,
            "--root" => root = true,
            "-o" | "--output-directory" => directory = Some(value()?),
            "--suffix" => suffix = value()?,
            "--numbered-files" => numbered_files = true,
            "-n" | "--numbered" => series.numbered = Some(true),
            "-N" | "--no-numbered" => series.numbered = Some(false),
            "-k" | "--keep-subject" => series.keep = true,
            "--zero-commit" => series.zero = true,
            "--subject-prefix" => series.prefix = value()?,
            "--start-number" => series.start = value()?.parse::<usize>().map_err(|_| bad())?.max(1),
            "-v" | "--reroll-count" => series.version = format!("v{}", value()?),
            "--max-count" => limit = Some(value()?.parse().map_err(|_| bad())?),
            "--no-signature" => series.signature = "",
            "--signature" => series.signature = value()?,
            "-s" | "--signoff" => series.signoff = Some(ident(&repo, "COMMITTER")?),
            "--from" => {
                series.sender = Some(match attached {
                    Some(who) => {
                        safe_header(who)?;
                        Signature::parse(format!("{who} 0 +0000").as_bytes())
                            .map_err(|_| Fail::Fatal(format!("invalid ident line: {who}")))?;
                        who.to_owned()
                    }
                    None => lossy(&person(&ident(&repo, "COMMITTER")?)).into_owned(),
                })
            }
            "--to" => series.to.push(safe_header(value()?)?),
            "--cc" => series.cc.push(safe_header(value()?)?),
            "--add-header" => series.headers.push(safe_header(value()?)?),
            "--no-stat" | "-p" | "--patch" => series.stat = false,
            "--stat" => {
                series.stat = true;
                series.summary = false;
            }
            "--summary" => series.summary = true,
            _ if arg.starts_with("-o") => directory = Some(&arg[2..]),
            _ if arg.starts_with("-v") => series.version = arg[1..].to_owned(),
            _ if arg.starts_with('-') && arg[1..].bytes().all(|b| b.is_ascii_digit()) => {
                limit = Some(arg[1..].parse().map_err(|_| bad())?)
            }
            _ if arg.starts_with('-') => {
                if !opts.take(arg)? {
                    return Err(unknown_option("format-patch", arg, SYN));
                }
            }
            _ if rev.is_none() => rev = Some(arg),
            _ => return Err(bad()),
        }
    }
    if stdout && directory.is_some() || series.keep && series.numbered == Some(true) {
        return Err(bad());
    }
    safe_header(series.prefix)?;
    if let Some(sender) = &series.sender {
        safe_header(sender)?;
    }
    safe_header(&series.version)?;
    if suffix.contains(['/', '\\', ':']) || series.version.contains(['/', '\\', ':']) {
        return Err("invalid patch filename".into());
    }
    let rev = rev.unwrap_or("HEAD");
    let resolve = |s: &str| resolve_commit(&repo, if s.is_empty() { "HEAD" } else { s });
    let (tip, base) = match rev.split_once("..") {
        Some((base, tip)) => (resolve(tip)?, Some(resolve(base)?)),
        None if root || limit.is_some() => (resolve(rev)?, None),
        None => (resolve("HEAD")?, Some(resolve(rev)?)),
    };
    if Some(tip) == base {
        return Ok(());
    }
    let mut walk = LogWalk::new(&repo, &[tip], &spec)?;
    if let Some(base) = base {
        let excluded = log::ancestors(&repo, &[base])?;
        if excluded.contains(&tip) {
            return Ok(());
        }
        walk.seen.extend(excluded);
    }
    let mut commits = Vec::new();
    while commits.len() < limit.unwrap_or(usize::MAX) {
        let Some((id, c)) = walk.next()? else { break };
        if c.parents.len() <= 1 {
            commits.push((id, c));
        }
    }
    let count = commits.len();
    if count == 0 {
        return Ok(());
    }
    series.start.checked_add(count - 1).ok_or_else(bad)?;
    let dir = directory.map(Path::new).unwrap_or(Path::new(""));
    let files = (!stdout).then(|| output_dir(dir)).transpose()?;
    let mut output = std::io::BufWriter::new(std::io::stdout().lock());
    let differ = Differ::new(&repo, opts);
    let formats = Formats {
        stat: series.stat,
        summary: series.stat && series.summary,
        ..Formats::PATCH
    };
    for (i, (id, c)) in commits.into_iter().rev().enumerate() {
        let n = series.start + i;
        let mut c = commit_in_utf8(c);
        let old = c
            .parents
            .first()
            .map(|p| read_commit(&repo, p).map(|pc| pc.tree))
            .transpose()?;
        let changes = differ.trees(old, Some(c.tree), &spec)?;
        let mut out = series.message(id, &mut c, n, count)?;
        if !changes.is_empty() {
            if series.stat {
                out.extend(b"---\n");
            } else {
                out.push(b'\n');
            }
            differ.print(&changes, formats, &mut out)?;
        }
        if !series.signature.is_empty() {
            writeln!(out, "-- \n{}\n", series.signature.trim_end_matches('\n'))?;
        }
        if let Some(wd) = &files {
            let mut name = n.to_string();
            if !numbered_files {
                let v = if series.version.is_empty() {
                    String::new()
                } else {
                    format!("{}-", series.version)
                };
                name = format!("{v}{n:04}-");
                let len = 64usize.saturating_sub(name.len() + suffix.len());
                name.push_str(&filename(&subject_of(&c.message), len));
                name.push_str(suffix);
            }
            wd.create_new(name.as_bytes(), &out, false)?;
            if !quiet {
                output.write_all(&path_bytes(&dir.join(name)))?;
                output.write_all(b"\n")?;
            }
        } else {
            if i > 0 {
                output.write_all(b"\n")?;
            }
            output.write_all(&out)?;
        }
    }
    output.flush()?;
    Ok(())
}
