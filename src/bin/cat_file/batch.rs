//! A long-running cat-file process must reply before reading the next
//! query. With --batch-command --buffer, only queue requests until flush.
use super::*;
use puregit::object_filter::ObjectFilter;
use std::io::{BufRead, BufWriter};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Contents,
    Info,
    Command,
}

enum Atom<'a> {
    Text(&'a str),
    Name,
    Type,
    Size,
    Rest,
    Mode,
}

fn parse_format(mut text: &str) -> Result<Vec<Atom<'_>>, Fail> {
    let mut atoms = Vec::new();
    while let Some((prefix, suffix)) = text.split_once('%') {
        if !prefix.is_empty() {
            atoms.push(Atom::Text(prefix));
        }
        if let Some(field) = suffix.strip_prefix('(') {
            let Some((atom, rest)) = field.split_once(')') else {
                return Err(
                    format!("bad cat-file format: element '{suffix}' does not end in ')'").into(),
                );
            };
            atoms.push(match atom {
                "objectname" => Atom::Name,
                "objecttype" => Atom::Type,
                "objectsize" => Atom::Size,
                "objectmode" => Atom::Mode,
                "rest" => Atom::Rest,
                _ => return Err(format!("bad cat-file format: %({atom})").into()),
            });
            text = rest;
        } else {
            atoms.push(Atom::Text("%"));
            text = suffix.strip_prefix('%').unwrap_or(suffix);
        }
    }
    if !text.is_empty() {
        atoms.push(Atom::Text(text));
    }
    Ok(atoms)
}

#[derive(Default)]
pub(super) struct Options<'a> {
    mode: Option<Mode>,
    format: Option<&'a str>,
    all: bool,
    buffer: Option<bool>,
    zero_input: bool,
    zero_output: bool,
    filter: Option<ObjectFilter>,
    kind: Option<ObjectType>,
    option: Option<&'a str>,
}

impl<'a> Options<'a> {
    pub(super) fn active(&self) -> bool {
        self.option.is_some()
    }

    pub(super) fn parse(&mut self, arg: &'a str) -> Result<bool, Fail> {
        let (name, value) = arg
            .split_once('=')
            .map_or((arg, None), |(n, v)| (n, Some(v)));
        match name {
            "--batch" | "--batch-check" | "--batch-command" => {
                if self.mode.is_some() {
                    return Err(Fail::Usage(
                        "error: only one batch option may be specified".into(),
                    ));
                }
                self.mode = Some(match name {
                    "--batch" => Mode::Contents,
                    "--batch-check" => Mode::Info,
                    _ => Mode::Command,
                });
                self.format = value;
            }
            "--filter" if value.is_some() => {
                let spec = value.unwrap();
                if let Some(ty) = spec.strip_prefix("object:type=") {
                    self.kind = Some(
                        ObjectType::from_str(ty)
                            .map_err(|_| format!("invalid filter-spec '{spec}'"))?,
                    );
                } else {
                    self.filter = Some(match ObjectFilter::parse(spec) {
                        ObjectFilter::None => {
                            return Err(format!("invalid filter-spec '{spec}'").into());
                        }
                        ObjectFilter::TreeNone => {
                            return Err(Fail::Usage(
                                "usage: objects filter not supported: 'tree'".into(),
                            ));
                        }
                        filter => filter,
                    });
                }
            }
            _ if value.is_some() => return Ok(false),
            "--batch-all-objects" => self.all = true,
            "--buffer" | "--no-buffer" => self.buffer = Some(arg == "--buffer"),
            "-z" | "-Z" => {
                self.zero_input = true;
                self.zero_output |= arg == "-Z";
            }
            // Sorted enumeration is a valid order when unspecified.
            "--unordered" => (),
            _ => return Ok(false),
        }
        self.option.get_or_insert(name);
        Ok(true)
    }

    pub(super) fn run(self) -> CmdResult {
        let mode = self
            .mode
            .ok_or_else(|| format!("'{}' requires a batch mode", self.option.unwrap()))?;
        let atoms = parse_format(
            self.format
                .unwrap_or("%(objectname) %(objecttype) %(objectsize)"),
        )?;
        let split_rest = mode != Mode::Command && atoms.iter().any(|a| matches!(a, Atom::Rest));
        let end = [if self.zero_output { 0 } else { b'\n' }];
        let repo = open_here()?;
        let mut out = BufWriter::new(std::io::stdout().lock());
        let buffer = self.buffer.unwrap_or(self.all);

        let respond = |out: &mut BufWriter<_>,
                       contents: bool,
                       request: &[u8],
                       physical: Option<ObjectId>|
         -> CmdResult {
            let (name, rest) = if split_rest
                && let Some(i) = request.iter().position(|c| matches!(c, b' ' | b'\t'))
            {
                (&request[..i], request[i..].trim_ascii_start())
            } else {
                (request, &[][..])
            };
            let object = if let Some(id) = physical {
                Some((id, None, repo.objects().open_stream(&id)?))
            } else {
                let resolved = std::str::from_utf8(name)
                    .map_err(|_| RevErr::Unknown)
                    .and_then(|spec| resolve_with_mode(&repo, spec));
                match resolved {
                    Err(RevErr::BadRelativePath(message)) => return Err(Fail::Fatal(message)),
                    Ok((id, mode)) => repo
                        .history()
                        .open_stream(&id)
                        .ok()
                        .map(|stream| (id, mode, stream)),
                    _ => None,
                }
            };
            if let Some((id, mode, stream)) = object {
                let ty = stream.object_type();
                if self.kind.is_some_and(|k| k != ty)
                    || self.filter.is_some_and(|f| !f.keeps(ty, stream.size()))
                {
                    if physical.is_some() {
                        return Ok(());
                    }
                    out.write_all(name)?;
                    out.write_all(b" excluded")?;
                } else {
                    for atom in &atoms {
                        match atom {
                            Atom::Text(s) => out.write_all(s.as_bytes())?,
                            Atom::Rest => out.write_all(rest)?,
                            Atom::Name => write!(out, "{id}")?,
                            Atom::Size => write!(out, "{}", stream.size())?,
                            Atom::Type => write!(out, "{ty}")?,
                            Atom::Mode => {
                                if let Some(mode) = mode {
                                    write!(out, "{mode:06o}")?;
                                }
                            }
                        }
                    }
                    if contents {
                        out.write_all(&end)?;
                        stream.copy_to(&mut *out)?;
                    }
                }
            } else {
                out.write_all(name)?;
                out.write_all(b" missing")?;
            }
            out.write_all(&end)?;
            if !buffer {
                out.flush()?;
            }
            Ok(())
        };
        if self.all {
            // Listing names alone needs only pack indexes and loose file
            // names. Never inflate a blob or follow a replacement here.
            let names_only = mode != Mode::Contents
                && self.filter.is_none()
                && self.kind.is_none()
                && !atoms.iter().any(|a| matches!(a, Atom::Type | Atom::Size));
            for id in repo.objects().object_ids()? {
                if names_only {
                    for atom in &atoms {
                        match atom {
                            Atom::Text(s) => out.write_all(s.as_bytes())?,
                            Atom::Name => write!(out, "{id}")?,
                            _ => (),
                        }
                    }
                    out.write_all(&end)?;
                    if !buffer {
                        out.flush()?;
                    }
                } else {
                    respond(&mut out, mode == Mode::Contents, &[], Some(id))?;
                }
            }
            out.flush()?;
            return Ok(());
        }

        let mut queue = Vec::<(bool, Vec<u8>)>::new();
        let mut input = std::io::stdin().lock();
        let delimiter = if self.zero_input { 0 } else { b'\n' };
        let mut record = Vec::new();
        loop {
            record.clear();
            let eof = input.read_until(delimiter, &mut record)? == 0;
            if record.last() == Some(&delimiter) {
                record.pop();
                if !self.zero_input && record.last() == Some(&b'\r') {
                    record.pop();
                }
            }
            if !self.zero_input
                && let Some(i) = record.iter().position(|&b| b == 0)
            {
                record.truncate(i);
            }
            let query = if eof {
                None
            } else if mode == Mode::Command {
                command(&record, buffer)?
            } else {
                Some((mode == Mode::Contents, record.as_slice()))
            };
            if let Some((contents, name)) = query {
                if mode == Mode::Command && buffer {
                    queue.push((contents, name.to_vec()));
                } else {
                    respond(&mut out, contents, name, None)?;
                }
            } else {
                for (contents, name) in queue.drain(..) {
                    respond(&mut out, contents, &name, None)?;
                }
                out.flush()?;
                if eof {
                    return Ok(());
                }
            }
        }
    }
}

fn command(line: &[u8], buffer: bool) -> Result<Option<(bool, &[u8])>, Fail> {
    if line.is_empty() {
        return Err("empty command in input".into());
    }
    if line[0].is_ascii_whitespace() {
        return Err(format!("whitespace before command: '{}'", lossy(line)).into());
    }
    for (name, contents) in [("info", false), ("contents", true)] {
        if let Some(rest) = line.strip_prefix(name.as_bytes()) {
            let arg = rest
                .strip_prefix(b" ")
                .ok_or_else(|| format!("{name} requires arguments"))?;
            return Ok(Some((contents, arg)));
        }
    }
    if line.starts_with(b"flush") {
        if line != b"flush" {
            return Err("flush takes no arguments".into());
        }
        if !buffer {
            return Err("flush is only for --buffer mode".into());
        }
        return Ok(None);
    }
    Err(format!("unknown command: '{}'", lossy(line)).into())
}
