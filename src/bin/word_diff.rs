//! Render word changes over each consecutive block of removed/added lines.
//! Non-word bytes come from the new side. A deletion with no replacement
//! is anchored at the end of the preceding common word.
use super::*;
use regex::bytes::Regex;
use std::io::IsTerminal;
use std::ops::Range;
const RESET: &[u8] = b"\x1b[m";
const RED: &[u8] = b"\x1b[31m";
const GREEN: &[u8] = b"\x1b[32m";
const BOLD: &[u8] = b"\x1b[1m";
const CYAN: &[u8] = b"\x1b[36m";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Style {
    #[default]
    Lines,
    Plain,
    Porcelain,
    Color,
}

#[derive(Clone, Default)]
pub(super) struct Presentation {
    style: Style,
    pattern: Option<Regex>,
    fallback: Option<String>,
    color: bool,
}

fn enabled(value: &str) -> Result<bool, Fail> {
    Ok(match value {
        "auto" => {
            std::io::stdout().is_terminal() && std::env::var("TERM").is_ok_and(|v| v != "dumb")
        }
        "always" => true,
        "never" => false,
        _ => {
            status_bool(value)
                .ok_or_else(|| Fail::Usage(format!("error: invalid color value: {value}")))?
                && std::io::stdout().is_terminal()
        }
    })
}

impl Presentation {
    pub fn new(config: &StatusConfig) -> Result<Self, Fail> {
        let setting = config
            .get("color", None, "diff")
            .or_else(|| config.get("color", None, "ui"))
            .unwrap_or("auto");
        Ok(Self {
            color: enabled(setting)?,
            fallback: config.get("diff", None, "wordRegex").map(str::to_owned),
            ..Self::default()
        })
    }

    pub fn take(&mut self, arg: &str) -> Result<bool, Fail> {
        let (k, v) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        match k {
            "--color" => self.color = enabled(v.unwrap_or("always"))?,
            "--no-color" => self.color = false,
            "--word-diff" => {
                self.style = match v.unwrap_or("plain") {
                    "none" => Style::Lines,
                    "plain" => Style::Plain,
                    "porcelain" => Style::Porcelain,
                    "color" => {
                        self.color = true;
                        Style::Color
                    }
                    value => {
                        return Err(Fail::Usage(format!(
                            "error: bad --word-diff argument: {value}"
                        )));
                    }
                }
            }
            "--color-words" | "--word-diff-regex" => {
                if k == "--color-words" {
                    self.style = Style::Color;
                    self.color = true;
                } else if v.is_none() {
                    return Err(Fail::Usage(
                        "error: --word-diff-regex requires a pattern".into(),
                    ));
                } else if self.style == Style::Lines {
                    self.style = Style::Plain;
                }
                if let Some(pattern) = v {
                    self.pattern = Some(search::Syntax::Extended.compile(pattern, false)?);
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub fn words_enabled(&self) -> bool {
        self.style != Style::Lines
    }

    pub fn porcelain(&self) -> bool {
        self.style == Style::Porcelain
    }

    pub fn color_enabled(&self) -> bool {
        self.color
    }

    pub fn bar(&self, sign: u8, count: usize, out: &mut Vec<u8>) {
        if count == 0 {
            return;
        }
        if self.color {
            out.extend(if sign == b'+' { GREEN } else { RED });
        }
        out.extend(std::iter::repeat_n(sign, count));
        if self.color {
            out.extend(RESET);
        }
    }

    pub fn render(&self, header: &mut Vec<u8>, hunks: &[u8], driver: Option<&str>) -> CmdResult {
        if !self.color && self.style == Style::Lines {
            header.extend(hunks);
            return Ok(());
        }
        if self.color {
            let original = std::mem::take(header);
            for line in original.split_inclusive(|&c| c == b'\n') {
                painted(header, BOLD, line);
            }
        }
        let compiled = if self.style != Style::Lines && self.pattern.is_none() {
            driver
                .or(self.fallback.as_deref())
                .map(|pattern| search::Syntax::Extended.compile(pattern, false))
                .transpose()?
        } else {
            None
        };
        let re = self.pattern.as_ref().or(compiled.as_ref());
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for line in hunks.split_inclusive(|&b| b == b'\n') {
            if self.style != Style::Lines {
                match line[0] {
                    b'-' => {
                        old.extend_from_slice(&line[1..]);
                        continue;
                    }
                    b'+' => {
                        new.extend_from_slice(&line[1..]);
                        continue;
                    }
                    b'\\' => continue,
                    _ => {}
                }
                self.block(header, &old, &new, re);
                old.clear();
                new.clear();
            }
            if !self.color {
                if line[0] == b' ' {
                    self.piece(header, b' ', &line[1..]);
                } else {
                    header.extend(line);
                }
            } else if line.starts_with(b"@@ ") {
                if let Some(at) = line[3..].windows(3).position(|p| p == b"@@ ") {
                    let at = at + 5;
                    painted(header, CYAN, &line[..at]);
                    painted(header, b"", b" ");
                    painted(header, b"", &line[at + 1..]);
                } else {
                    painted(header, CYAN, line);
                }
            } else if self.style != Style::Lines {
                let start = usize::from(self.style != Style::Porcelain);
                painted(header, b"", &line[start..]);
                if self.style == Style::Porcelain {
                    header.extend(b"~\n");
                }
            } else {
                match line[0] {
                    b'-' => painted(header, RED, line),
                    b'+' => added(header, line),
                    _ => painted(header, b"", line),
                }
            }
        }
        self.block(header, &old, &new, re);
        Ok(())
    }

    fn block(&self, out: &mut Vec<u8>, old: &[u8], new: &[u8], re: Option<&Regex>) {
        if new.is_empty() {
            self.piece(out, b'-', old);
            return;
        }
        let a = words(old, re);
        let b = words(new, re);
        let left: Vec<_> = a.iter().map(|r| &old[r.clone()]).collect();
        let right: Vec<_> = b.iter().map(|r| &new[r.clone()]).collect();
        let opts = puregit::diff::HunkOptions::new().with_indent_heuristic(false);
        let mut pos = 0;
        for edit in puregit::diff::edits(&left, &right, &opts) {
            let span = |list: &[Range<usize>], range: Range<usize>| {
                if range.is_empty() {
                    let anchor = range.start.checked_sub(1).map_or(0, |i| list[i].end);
                    anchor..anchor
                } else {
                    list[range.start].start..list[range.end - 1].end
                }
            };
            let remove = span(&a, edit.old);
            let add = span(&b, edit.new);
            self.piece(out, b' ', &new[pos..add.start]);
            self.piece(out, b'-', &old[remove]);
            pos = add.end;
            self.piece(out, b'+', &new[add]);
        }
        self.piece(out, b' ', &new[pos..]);
    }

    fn piece(&self, out: &mut Vec<u8>, kind: u8, data: &[u8]) {
        for line in data.split_inclusive(|&c| c == b'\n') {
            let body = line.strip_suffix(b"\n").unwrap_or(line);
            if !body.is_empty() {
                let color = self.color && kind != b' ';
                if color {
                    out.extend(if kind == b'-' { RED } else { GREEN });
                }
                let (start, end): (&[u8], &[u8]) = match (self.style, kind) {
                    (Style::Plain, b'-') => (b"[-", b"-]"),
                    (Style::Plain, b'+') => (b"{+", b"+}"),
                    (Style::Porcelain, _) => (std::slice::from_ref(&kind), b"\n"),
                    _ => (b"", b""),
                };
                out.extend(start);
                out.extend(body);
                out.extend(end);
                if color {
                    out.extend(RESET);
                }
            }
            if line.ends_with(b"\n") {
                if self.style == Style::Porcelain {
                    out.push(b'~');
                }
                out.push(b'\n');
            }
        }
    }
}

fn words(data: &[u8], re: Option<&Regex>) -> Vec<Range<usize>> {
    if let Some(re) = re {
        let mut pos = 0;
        let mut words = Vec::new();
        for line in data.split_inclusive(|&c| c == b'\n') {
            let body = line.strip_suffix(b"\n").unwrap_or(line);
            words.extend(
                re.find_iter(body)
                    .filter(|m| !m.is_empty())
                    .map(|m| pos + m.start()..pos + m.end()),
            );
            pos += line.len();
        }
        return words;
    }
    let mut pos = 0;
    std::iter::from_fn(|| {
        while data.get(pos).is_some_and(u8::is_ascii_whitespace) {
            pos += 1;
        }
        let start = pos;
        while data.get(pos).is_some_and(|c| !c.is_ascii_whitespace()) {
            pos += 1;
        }
        (pos > start).then_some(start..pos)
    })
    .collect()
}

fn painted(out: &mut Vec<u8>, color: &[u8], line: &[u8]) {
    let body = line.strip_suffix(b"\n").unwrap_or(line);
    out.extend(color);
    out.extend(body);
    out.extend(RESET);
    if body.len() != line.len() {
        out.push(b'\n');
    }
}

fn added(out: &mut Vec<u8>, line: &[u8]) {
    let body = line.strip_suffix(b"\n").unwrap_or(line);
    let good = body.trim_ascii_end();
    if good.len() > 1 {
        painted(out, GREEN, b"+");
        painted(out, GREEN, &good[1..]);
    } else if good.len() == body.len() {
        painted(out, GREEN, b"+");
    }
    if good.len() < body.len() {
        let start = if good.len() == 1 { 0 } else { good.len() };
        painted(out, b"\x1b[41m", &body[start..]);
    }
    if line.ends_with(b"\n") {
        out.push(b'\n');
    }
}
