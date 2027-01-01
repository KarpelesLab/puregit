//! Summarize a revision walk or the author records of a piped log.
use super::*;
use puregit::mailmap::Mailmap;
use std::io::{BufRead, IsTerminal};

#[derive(PartialEq)]
enum Group {
    Author,
    Committer,
    Trailer(Vec<u8>),
    Format(String),
}

#[derive(Default)]
struct Record {
    count: usize,
    subjects: Vec<Vec<u8>>,
}

#[derive(Default)]
pub(super) struct Shortlog {
    email: bool,
    summary: bool,
    numbered: bool,
    groups: Vec<Group>,
    records: BTreeMap<Vec<u8>, Record>,
    wrap: Option<[usize; 3]>,
}

pub(super) fn command(args: &[String]) -> CmdResult {
    let mut log = Shortlog::default();
    let mut walk = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                walk.push(arg.clone());
                walk.extend(args.cloned());
                break;
            }
            "--numbered" => log.numbered = true,
            "--no-numbered" => log.numbered = false,
            "--email" => log.email = true,
            "--no-email" => log.email = false,
            "--summary" => log.summary = true,
            "--no-summary" => log.summary = false,
            "--committer" => log.groups.push(Group::Committer),
            "--no-committer" => log.groups.retain(|g| *g != Group::Committer),
            "--no-group" => log.groups.clear(),
            s if s == "--group" || s.starts_with("--group=") => {
                let name = s
                    .strip_prefix("--group=")
                    .or_else(|| args.next().map(String::as_str))
                    .ok_or("missing group type")?;
                log.groups.push(match name {
                    "author" => Group::Author,
                    "committer" => Group::Committer,
                    s if s.starts_with("trailer:") => Group::Trailer(s.as_bytes()[8..].to_vec()),
                    s if s.starts_with("format:") => Group::Format(s[7..].to_owned()),
                    _ => {
                        return Err(Fail::Code(
                            129,
                            format!("error: unknown group type: {name}"),
                        ));
                    }
                });
            }
            s if s.starts_with("-w") => {
                let mut wrap = [76, 6, 9];
                for (i, value) in s[2..].split(',').enumerate() {
                    if value.is_empty() {
                        continue;
                    }
                    *wrap.get_mut(i).ok_or("invalid wrap format")? = value
                        .parse()
                        .ok()
                        .filter(|n| *n < 65536)
                        .ok_or("invalid wrap format")?;
                }
                if wrap[0] != 0 && (wrap[1] >= wrap[0] || wrap[2] >= wrap[0]) {
                    return Err("invalid wrap format".into());
                }
                log.wrap = Some(wrap);
            }
            s if s.starts_with('-')
                && s.len() > 1
                && s[1..].bytes().all(|b| b"snec".contains(&b)) =>
            {
                for b in s.bytes().skip(1) {
                    match b {
                        b's' => log.summary = true,
                        b'n' => log.numbered = true,
                        b'e' => log.email = true,
                        _ => log.groups.push(Group::Committer),
                    }
                }
            }
            _ => walk.push(arg.clone()),
        }
    }
    if log.groups.is_empty() {
        log.groups.push(Group::Author);
    }
    if walk.is_empty() && !std::io::stdin().is_terminal() {
        return log.stdin(mailmap::here()?);
    }
    log::run(&walk, false, Some(log))
}

impl Shortlog {
    fn key(&self, map: &Mailmap, name: &[u8], email: &[u8]) -> Vec<u8> {
        let (name, email) = map.resolve(name, email);
        if self.email {
            mailmap::render(name, email)
        } else {
            name.to_vec()
        }
    }

    fn record(&mut self, key: Vec<u8>, subject: &[u8]) {
        let record = self.records.entry(key).or_default();
        record.count += 1;
        if self.summary {
            return;
        }
        let mut subject = subject.trim_ascii();
        if subject.starts_with(b"[PATCH")
            && let Some(end) = subject.iter().position(|&b| b == b']')
        {
            subject = subject[end + 1..].trim_ascii_start();
        }
        record.subjects.push(if subject.is_empty() {
            b"<none>".to_vec()
        } else {
            subject.to_vec()
        });
    }

    pub(super) fn add(&mut self, printer: &CommitPrinter<'_>, id: &ObjectId, c: Commit) {
        let c = commit_in_utf8(c);
        let map = &printer.identities.map;
        let format = |template: &str| {
            expand_format(
                printer.differ.repo,
                id,
                &c,
                template,
                &printer.decor,
                map,
                (printer.side, None, printer.colors.active()),
            )
        };
        let mut keys = BTreeSet::new();
        for group in &self.groups {
            match group {
                Group::Author | Group::Committer => {
                    let who = if *group == Group::Author {
                        &c.author
                    } else {
                        &c.committer
                    };
                    keys.insert(self.key(map, &who.name, &who.email));
                }
                Group::Format(template) => {
                    keys.insert(format(template));
                }
                Group::Trailer(key) => {
                    for line in puregit::trailers::parse(&c.message) {
                        if !line.key.eq_ignore_ascii_case(key) {
                            continue;
                        }
                        let (name, email) = mailmap::contact(line.value);
                        keys.insert(if name.is_empty() {
                            line.value.to_vec()
                        } else {
                            self.key(map, name, email)
                        });
                    }
                }
            }
        }
        let subject = if self.summary {
            Vec::new()
        } else if let Pretty::Format { template, .. } = &printer.pretty {
            format(template)
        } else {
            subject_bytes(&c.message)
        };
        for key in keys {
            self.record(key, &subject);
        }
    }

    fn stdin(mut self, map: Mailmap) -> CmdResult {
        let prefix: &[u8] = if self.groups.contains(&Group::Committer) {
            b"Commit:"
        } else {
            b"Author:"
        };
        let mut current = None;
        let mut body = false;
        for line in std::io::stdin().lock().split(b'\n') {
            let line = line?;
            if let Some(who) = line.strip_prefix(prefix) {
                let (name, email) = mailmap::contact(who.trim_ascii());
                current = Some(self.key(&map, name, email));
                body = false;
            } else if line.trim_ascii().is_empty() {
                body = true;
            } else if body && let Some(key) = current.take() {
                self.record(key, &line);
            }
        }
        self.finish(&mut std::io::stdout().lock())
    }

    pub(super) fn finish(self, out: &mut impl Write) -> CmdResult {
        let mut records: Vec<_> = self.records.into_iter().collect();
        if self.numbered {
            records.sort_by_key(|(_, r)| std::cmp::Reverse(r.count));
        }
        for (key, record) in records {
            if self.summary {
                write!(out, "{:6}\t", record.count)?;
                out.write_all(&key)?;
                writeln!(out)?;
            } else {
                out.write_all(&key)?;
                writeln!(out, " ({}):", record.count)?;
                for subject in record.subjects.iter().rev() {
                    let [width, first, rest] = self.wrap.unwrap_or([0, 6, 9]);
                    write!(out, "{:first$}", "")?;
                    if width == 0 {
                        out.write_all(subject)?;
                    } else {
                        let mut used = first;
                        let mut start = true;
                        for word in subject
                            .split(u8::is_ascii_whitespace)
                            .filter(|w| !w.is_empty())
                        {
                            let n = String::from_utf8_lossy(word).chars().count();
                            if !start && used + 1 + n > width {
                                write!(out, "\n{:rest$}", "")?;
                                used = rest;
                            } else if !start {
                                write!(out, " ")?;
                                used += 1;
                            }
                            out.write_all(word)?;
                            used += n;
                            start = false;
                        }
                    }
                    writeln!(out)?;
                }
                writeln!(out)?;
            }
        }
        Ok(())
    }
}
