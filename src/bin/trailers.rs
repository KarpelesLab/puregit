//! Edit commit trailers without interpreting any repository-supplied commands.
use super::*;
use puregit::config::Config;
use puregit::trailers::{Line, block};
use std::io::Read;

const SYN: &str =
    "[--in-place] [--trim-empty] [--parse] [--trailer <key>[(=|:)<value>]]... [<file>...]";

#[derive(Default, Clone)]
struct Rules {
    position: Option<String>,
    exists: Option<String>,
    missing: Option<String>,
}

#[derive(Default)]
struct Edit {
    only: bool,
    unfold: bool,
    trim: bool,
    no_divider: bool,
    changes: Vec<(String, Rules)>,
}

struct Record {
    key: Vec<u8>,
    value: Vec<u8>,
}

struct Format<'a> {
    cfg: &'a Config,
    separators: &'a [u8],
    names: Vec<&'a str>,
}

impl<'a> Format<'a> {
    fn new(cfg: &'a Config) -> Self {
        Self {
            cfg,
            separators: cfg
                .get("trailer", None, "separators")
                .filter(|v| !v.is_empty())
                .unwrap_or(":")
                .as_bytes(),
            names: cfg.subsections("trailer"),
        }
    }

    fn token<'b>(&self, mut key: &'b [u8]) -> &'b [u8] {
        key = key.trim_ascii_end();
        if key.last().is_some_and(|b| self.separators.contains(b)) {
            key = key[..key.len() - 1].trim_ascii_end();
        }
        key
    }

    fn name(&self, key: &[u8]) -> Option<&'a str> {
        self.names.iter().copied().find(|name| {
            key.eq_ignore_ascii_case(name.as_bytes())
                || self
                    .cfg
                    .get("trailer", Some(name), "key")
                    .is_some_and(|v| key.eq_ignore_ascii_case(self.token(v.as_bytes())))
        })
    }

    fn canonical(&self, key: &[u8]) -> Vec<u8> {
        self.name(key)
            .and_then(|n| self.cfg.get("trailer", Some(n), "key"))
            .map(str::as_bytes)
            .unwrap_or(key)
            .to_vec()
    }

    fn apply(&self, records: &mut Vec<Record>, arg: &str, rules: &Rules) -> CmdResult {
        let bytes = arg.as_bytes();
        let sep = bytes
            .iter()
            .position(|b| *b == b'=' || self.separators.contains(b));
        let key = bytes[..sep.unwrap_or(bytes.len())].trim_ascii();
        if key.is_empty() {
            return Err("empty trailer token".into());
        }
        let value = sep
            .map(|at| bytes[at + 1..].trim_ascii())
            .unwrap_or_default()
            .to_vec();
        let name = self.name(key);
        let setting = |k| {
            self.cfg
                .get("trailer", name, k)
                .or_else(|| self.cfg.get("trailer", None, k))
        };
        let position = rules
            .position
            .as_deref()
            .or_else(|| setting("where"))
            .unwrap_or("end")
            .to_ascii_lowercase();
        let exists = rules
            .exists
            .as_deref()
            .or_else(|| setting("ifexists"))
            .unwrap_or("addIfDifferentNeighbor")
            .to_ascii_lowercase();
        let missing = rules
            .missing
            .as_deref()
            .or_else(|| setting("ifmissing"))
            .unwrap_or("add");
        let key = self.canonical(key);
        // Git compares up to the shorter token, so "Test" also matches
        // "Tested-by". Free text is never a token.
        let matches = |r: &Record| {
            let (a, b) = (self.token(&r.key), self.token(&key));
            let n = a.len().min(b.len());
            n > 0 && a[..n].eq_ignore_ascii_case(&b[..n])
        };
        let same = |r: &Record| matches(r) && r.value.eq_ignore_ascii_case(&value);
        let first = matches!(position.as_str(), "start" | "before");
        let found = if first {
            records.iter().position(matches)
        } else {
            records.iter().rposition(matches)
        };
        let mut at = match position.as_str() {
            "start" => 0,
            "end" => records.len(),
            "before" => found.unwrap_or(0),
            "after" => found.map_or(records.len(), |i| i + 1),
            _ => return Err("invalid trailer position".into()),
        };
        if let Some(index) = found {
            match exists.as_str() {
                "donothing" => return Ok(()),
                "replace" => {
                    records.remove(index);
                    if index < at {
                        at -= 1;
                    }
                }
                "addifdifferent" => {
                    if records.iter().any(same) {
                        return Ok(());
                    }
                }
                "addifdifferentneighbor" => {
                    let neighbor = if first {
                        records.get(at)
                    } else {
                        at.checked_sub(1).and_then(|i| records.get(i))
                    };
                    if neighbor.is_some_and(same) {
                        return Ok(());
                    }
                }
                "add" => (),
                _ => return Err("invalid trailer.ifExists".into()),
            }
        } else if missing.eq_ignore_ascii_case("doNothing") {
            return Ok(());
        }
        records.insert(at, Record { key, value });
        Ok(())
    }
}

impl Edit {
    fn render(&self, cfg: &Config, message: &[u8]) -> Result<Vec<u8>, Fail> {
        let fmt = Format::new(cfg);
        let block = block(message, fmt.separators, !self.no_divider, |key| {
            fmt.name(key).is_some()
        });
        let mut out = Vec::new();
        if !self.only {
            out.extend(block.body);
            if !out.is_empty() && !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            if block.lines.is_empty() {
                out.push(b'\n');
            }
        }
        let mut records: Vec<Record> = block
            .lines
            .into_iter()
            .filter_map(|line| match line {
                Line::Trailer(t) => Some(Record {
                    key: fmt.canonical(t.key),
                    value: t.value.to_vec(),
                }),
                Line::Text(value) if !self.only => Some(Record {
                    key: Vec::new(),
                    value: value.to_vec(),
                }),
                _ => None,
            })
            .collect();
        for (field, rules) in &self.changes {
            fmt.apply(&mut records, field, rules)?;
        }
        for r in records {
            if self.trim && r.value.is_empty() {
                continue;
            }
            if !r.key.is_empty() {
                out.extend(&r.key);
                if !r
                    .key
                    .trim_ascii_end()
                    .last()
                    .is_some_and(|b| fmt.separators.contains(b))
                {
                    out.extend([fmt.separators[0], b' ']);
                }
            }
            if self.unfold {
                for (i, line) in r.value.split(|&b| b == b'\n').enumerate() {
                    if i != 0 {
                        out.push(b' ');
                    }
                    out.extend(line.trim_ascii_start());
                }
            } else {
                out.extend(&r.value);
            }
            out.push(b'\n');
        }
        if !self.only {
            out.extend(block.suffix);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
        Ok(out)
    }
}

pub(super) fn append(repo: &Repository, message: &[u8], args: &[String]) -> Result<Vec<u8>, Fail> {
    let edit = Edit {
        changes: args.iter().map(|s| (s.clone(), Rules::default())).collect(),
        no_divider: true,
        ..Default::default()
    };
    edit.render(&repo.effective_config()?, message)
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let mut edit = Edit::default();
    let mut rules = Rules::default();
    let mut files = Vec::new();
    let mut inplace = false;
    let mut input = false;
    let mut rest = args.iter();
    let bad = || usage("interpret-trailers", SYN);
    while let Some(arg) = rest.next() {
        let (key, attached) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        let mut next = || {
            attached
                .or_else(|| rest.next().map(String::as_str))
                .map(str::to_string)
                .ok_or_else(bad)
        };
        match key {
            "--" => {
                files.extend(rest);
                break;
            }
            "--in-place" => inplace = true,
            "--trim-empty" => edit.trim = true,
            "--only-trailers" => edit.only = true,
            "--only-input" => input = true,
            "--unfold" => edit.unfold = true,
            "--parse" => {
                edit.only = true;
                edit.unfold = true;
                input = true;
            }
            "--no-divider" => edit.no_divider = true,
            "--where" => rules.position = Some(next()?),
            "--no-where" => rules.position = None,
            "--if-exists" => rules.exists = Some(next()?),
            "--no-if-exists" => rules.exists = None,
            "--if-missing" => rules.missing = Some(next()?),
            "--no-if-missing" => rules.missing = None,
            "--trailer" => edit.changes.push((next()?, rules.clone())),
            _ if arg.starts_with('-') => {
                return Err(unknown_option("interpret-trailers", arg, SYN));
            }
            _ => files.push(arg),
        }
    }
    if input && !edit.changes.is_empty() {
        return Err(bad());
    }
    let config = match open_optional()? {
        Some(repo) => repo.effective_config()?,
        None => Config::of_user()?,
    };
    if files.is_empty() {
        if inplace {
            return Err("no input file given for in-place editing".into());
        }
        let mut message = Vec::new();
        std::io::stdin().read_to_end(&mut message)?;
        emit(&edit.render(&config, &message)?);
    }
    for file in files {
        let file = std::env::current_dir()?.join(file);
        let wd = WorkDir::open(file.parent().ok_or("invalid file")?)?;
        let name = path_bytes(Path::new(file.file_name().ok_or("invalid file")?));
        let entry = wd
            .read(&name)?
            .filter(|e| e.mode != FileMode::Symlink)
            .ok_or_else(|| format!("could not read '{}'", file.display()))?;
        let result = edit.render(&config, &entry.content)?;
        if inplace {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                entry.metadata.permissions().mode()
            };
            #[cfg(not(unix))]
            let mode = 0o666;
            if wd.read_file(&name)?.as_ref() != Some(&entry.content) {
                return Err("input changed while editing".into());
            }
            wd.write_atomic(&name, &result, mode)?;
        } else {
            emit(&result);
        }
    }
    Ok(())
}
