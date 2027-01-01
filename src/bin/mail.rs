//! Split mbox messages and extract commit and patch data for mailinfo and am.
use super::*;
use std::io::{BufRead, BufReader, Read};

fn envelope(line: &[u8]) -> bool {
    // mbox dates end in hh:mm:ss [zone] yyyy, unlike a normal "From " in a body.
    line.starts_with(b"From ")
        && line.len() >= 24
        && line.windows(8).rev().take(24).any(|s| {
            s[2] == b':'
                && s[5] == b':'
                && [0, 1, 3, 4, 6, 7].iter().all(|&i| s[i].is_ascii_digit())
        })
}

pub(super) fn messages(
    names: &[&str],
    bare: bool,
    keep_cr: bool,
    mboxrd: bool,
    mut accept: impl FnMut(&[u8]) -> CmdResult,
) -> CmdResult {
    for &name in if names.is_empty() { &["-"] } else { names } {
        let input: Box<dyn Read> = if name == "-" {
            Box::new(std::io::stdin().lock())
        } else {
            Box::new(bundle::input(Path::new(name))?)
        };
        let mut reader = BufReader::new(input);
        let mut line = Vec::new();
        let mut msg = Vec::new();
        let mut plain = false;
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if !keep_cr && line.ends_with(b"\r\n") {
                line.remove(line.len() - 2);
            }
            if msg.is_empty() {
                if line.trim_ascii().is_empty() {
                    continue;
                }
                plain = !envelope(&line);
                if plain && !bare {
                    return Err(Fail::Code(1, "corrupt mailbox".into()));
                }
            } else if !plain && envelope(&line) {
                accept(&msg)?;
                msg.clear();
            }
            let mut start = 0;
            if mboxrd && line.starts_with(b">") {
                let n = line.iter().take_while(|&&c| c == b'>').count();
                if line[n..].starts_with(b"From ") {
                    start = 1;
                }
            }
            msg.extend(&line[start..]);
        }
        if !msg.is_empty() {
            accept(&msg)?;
        }
    }
    Ok(())
}

pub(super) fn split(args: &[String]) -> CmdResult {
    let bad = || {
        usage(
            "mailsplit",
            "[-b] [-d<digits>] [-f<n>] -o<directory> [<mbox>...]",
        )
    };
    let (mut bare, mut keep_cr, mut rd) = (false, false, false);
    let mut dir = None;
    let (mut width, mut count) = (4usize, 0usize);
    let mut names = Vec::new();
    for arg in args.iter().map(String::as_str) {
        match arg {
            "-b" => bare = true,
            "--keep-cr" => keep_cr = true,
            "--mboxrd" => rd = true,
            _ if arg.starts_with("-o") => dir = Some(&arg[2..]),
            _ if arg.starts_with("-d") => width = arg[2..].parse().map_err(|_| bad())?,
            _ if arg.starts_with("-f") => count = arg[2..].parse().map_err(|_| bad())?,
            _ if arg.starts_with('-') && arg != "-" => return Err(bad()),
            _ => names.push(arg),
        }
    }
    let dir = dir.or_else(|| names.pop()).ok_or_else(bad)?;
    if !(1..=9).contains(&width) {
        return Err(bad());
    }
    let wd = WorkDir::open(Path::new(dir))?;
    let start = count;
    messages(&names, bare, keep_cr, rd, |message| {
        count = count.checked_add(1).ok_or_else(bad)?;
        wd.create_new(format!("{count:0width$}").as_bytes(), message, false)?;
        Ok(())
    })?;
    println!("{}", count - start);
    Ok(())
}

fn base64(data: &[u8]) -> Result<Vec<u8>, Fail> {
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
    let mut pad = 0;
    for &c in data {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                continue;
            }
            _ if c.is_ascii_whitespace() => continue,
            _ => return Err("invalid base64 mail".into()),
        };
        if pad != 0 {
            return Err("invalid base64 padding".into());
        }
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if bits == 6 || pad > 2 || (pad != 0 && bits != pad * 2) {
        return Err("invalid base64 mail".into());
    }
    Ok(out)
}

fn quoted(mut data: &[u8], word: bool) -> Result<Vec<u8>, Fail> {
    let mut out = Vec::new();
    while let Some((&b, tail)) = data.split_first() {
        data = tail;
        if b == b'=' {
            if let Some(rest) = tail
                .strip_prefix(b"\n")
                .or_else(|| tail.strip_prefix(b"\r\n"))
            {
                data = rest;
            } else if let [x, y, rest @ ..] = tail {
                let hex = |b: u8| {
                    (b as char)
                        .to_digit(16)
                        .ok_or("invalid quoted-printable mail")
                };
                out.push((hex(*x)? * 16 + hex(*y)?) as u8);
                data = rest;
            } else {
                return Err("invalid quoted-printable mail".into());
            }
        } else {
            out.push(if word && b == b'_' { b' ' } else { b });
        }
    }
    Ok(out)
}

fn text(bytes: &[u8], charset: &str) -> Result<String, Fail> {
    if charset.eq_ignore_ascii_case("iso-8859-1") || charset.eq_ignore_ascii_case("latin1") {
        return Ok(bytes.iter().map(|&b| char::from(b)).collect());
    }
    Ok(std::str::from_utf8(bytes)
        .map_err(|_| "invalid UTF-8 in mail header")?
        .to_owned())
}

fn decode(mut input: &str) -> Result<String, Fail> {
    let mut out = String::new();
    let mut encoded = false;
    while let Some((before, rest)) = input.split_once("=?") {
        let Some((charset, rest)) = rest.split_once('?') else {
            break;
        };
        let Some((code, rest)) = rest.split_once('?') else {
            break;
        };
        let Some((payload, rest)) = rest.split_once("?=") else {
            break;
        };
        if !encoded || !before.trim().is_empty() {
            out.push_str(before);
        }
        let data = match code {
            "q" | "Q" => quoted(payload.as_bytes(), true)?,
            "b" | "B" => base64(payload.as_bytes())?,
            _ => return Err("invalid encoded mail header".into()),
        };
        out.push_str(&text(&data, charset)?);
        encoded = true;
        input = rest;
    }
    out.push_str(input);
    if out.contains(['\n', '\r', '\0']) {
        return Err("invalid mail header".into());
    }
    Ok(out)
}

type Headers = BTreeMap<String, String>;
fn headers(mut data: &[u8]) -> Result<(Headers, &[u8]), Fail> {
    let mut fields = Headers::new();
    let mut last = String::new();
    for line in data.split_inclusive(|&b| b == b'\n') {
        let body = line.trim_ascii_end();
        if body.is_empty() {
            data = &data[line.len()..];
            break;
        }
        if body[0].is_ascii_whitespace() && !last.is_empty() {
            let field = fields.get_mut(&last).unwrap();
            field.push(' ');
            field.push_str(&lossy(body.trim_ascii_start()));
        } else {
            let Some(i) = body.iter().position(|&b| b == b':') else {
                break;
            };
            if i == 0 || !body[..i].iter().all(u8::is_ascii_graphic) {
                break;
            }
            last = lossy(&body[..i]).to_ascii_lowercase();
            fields.insert(
                last.clone(),
                lossy(body[i + 1..].trim_ascii_start()).into_owned(),
            );
        }
        data = &data[line.len()..];
    }
    for key in ["from", "subject", "date", "message-id"] {
        if let Some(s) = fields.get_mut(key) {
            *s = decode(s)?;
        }
    }
    Ok((fields, data))
}

fn content(fields: &Headers, data: &[u8], depth: u8) -> Result<Vec<u8>, Fail> {
    if depth > 8 {
        return Err("too many nested MIME parts".into());
    }
    let kind = fields
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("text/plain");
    let parameter = |key: &str| {
        kind.split(';')
            .skip(1)
            .filter_map(|s| s.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .map(|(_, v)| v.trim().trim_matches('"'))
    };
    if kind.to_ascii_lowercase().starts_with("multipart/") {
        let boundary = format!(
            "--{}",
            parameter("boundary").ok_or("missing MIME boundary")?
        );
        let mut start = None;
        let mut at = 0;
        let mut out = Vec::new();
        for line in data.split_inclusive(|&b| b == b'\n') {
            if let Some(end) = line.trim_ascii_end().strip_prefix(boundary.as_bytes())
                && (end.is_empty() || end == b"--")
            {
                if let Some(first) = start {
                    let (fields, body) = headers(&data[first..at])?;
                    out.extend(content(&fields, body, depth + 1)?);
                }
                if !end.is_empty() {
                    out.push(b'\n');
                    return Ok(out);
                }
                start = Some(at + line.len());
            }
            at += line.len();
        }
        return Err("unterminated multipart message".into());
    }
    let encoding = fields
        .get("content-transfer-encoding")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match encoding.as_str() {
        "base64" => base64(data),
        "quoted-printable" => quoted(data, false),
        "" | "7bit" | "8bit" | "binary" => Ok(data.to_vec()),
        _ => Err("unknown content transfer encoding".into()),
    }
}

#[derive(Default)]
pub(super) struct Options {
    pub keep: bool,
    pub non_patch: bool,
    pub message_id: bool,
    pub scissors: bool,
    pub no_body_headers: bool,
}

pub(super) struct Message {
    pub name: String,
    pub email: String,
    pub subject: String,
    pub date: String,
    pub body: Vec<u8>,
    pub patch: Vec<u8>,
}

fn subject(mut s: &str, opts: &Options) -> String {
    if opts.keep {
        return s.to_owned();
    }
    let mut out = String::new();
    loop {
        s = s.trim_start();
        if s.get(..3).is_some_and(|s| s.eq_ignore_ascii_case("re:")) {
            s = &s[3..];
            continue;
        }
        if let Some((tag, rest)) = s.strip_prefix('[').and_then(|s| s.split_once(']')) {
            if opts.non_patch && !tag.to_ascii_lowercase().contains("patch") {
                out.push_str(&format!("[{tag}] "));
            }
            s = rest;
            continue;
        }
        break;
    }
    out.push_str(&s.split_whitespace().collect::<Vec<_>>().join(" "));
    out
}

impl Message {
    pub fn parse(raw: &[u8], opts: &Options) -> Result<Self, Fail> {
        let data = if raw.starts_with(b"From ") {
            raw.iter()
                .position(|&b| b == b'\n')
                .map_or(&[][..], |i| &raw[i + 1..])
        } else {
            raw
        };
        let (mut fields, rest) = headers(data)?;
        let content = content(&fields, rest, 0)?;
        let skip_blank = |mut data: &[u8]| {
            let original = data.len();
            while let Some(i) = data.iter().position(|&b| b == b'\n') {
                if !data[..i].trim_ascii().is_empty() {
                    break;
                }
                data = &data[i + 1..];
            }
            original - data.len()
        };
        let mut body = &content[skip_blank(&content)..];
        if opts.scissors {
            let mut at = 0;
            for line in body.split_inclusive(|&b| b == b'\n') {
                at += line.len();
                if line.starts_with(b"diff ") {
                    break;
                }
                if line.windows(4).any(|s| s == b">8--" || s == b"--8<") {
                    body = &body[at + skip_blank(&body[at..])..];
                    break;
                }
            }
        }
        if !opts.no_body_headers {
            while let Some(pos) = body.iter().position(|&b| b == b'\n') {
                let Some((key, value)) = lossy(&body[..pos])
                    .split_once(':')
                    .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
                else {
                    break;
                };
                if !matches!(key.as_str(), "from" | "date" | "subject") {
                    break;
                }
                fields.insert(key, decode(&value)?);
                body = &body[pos + 1..];
                body = &body[skip_blank(body)..];
            }
        }
        let from = fields.remove("from").unwrap_or_default();
        let (name, email) = if let Some((name, rest)) = from.rsplit_once('<') {
            let (email, _) = rest.split_once('>').ok_or("invalid From address")?;
            let name = name
                .trim()
                .trim_matches('"')
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
            (
                if name.is_empty() {
                    email.to_owned()
                } else {
                    name
                },
                email.trim().to_owned(),
            )
        } else {
            (from.clone(), from)
        };
        if name.contains(['<', '>']) || email.contains(['<', '>']) {
            return Err("invalid From address".into());
        }
        let mut pos = 0;
        for line in body.split_inclusive(|&b| b == b'\n') {
            if line.trim_ascii_end() == b"---"
                || line.starts_with(b"diff ")
                || line.starts_with(b"--- ")
                || line.starts_with(b"Index: ")
            {
                break;
            }
            pos += line.len();
        }
        let (msg, patch) = body.split_at(pos);
        let mut msg = msg.to_vec();
        if opts.message_id
            && let Some(id) = fields.get("message-id")
        {
            writeln!(msg, "Message-ID: {id}")?;
        }
        Ok(Self {
            name,
            email,
            subject: subject(fields.get("subject").map_or("", String::as_str), opts),
            date: fields.remove("date").unwrap_or_default(),
            body: msg,
            patch: patch.to_vec(),
        })
    }
    pub fn info(&self) -> String {
        let mut out = String::new();
        for (k, v) in [
            ("Author", &self.name),
            ("Email", &self.email),
            ("Subject", &self.subject),
            ("Date", &self.date),
        ] {
            if !v.is_empty() {
                out.push_str(&format!("{k}: {v}\n"));
            }
        }
        out.push('\n');
        out
    }
}

pub(super) fn info(args: &[String]) -> CmdResult {
    let bad = || usage("mailinfo", "[-k | -b] [-m] [--scissors] <msg> <patch>");
    let mut opts = Options::default();
    let mut files = Vec::new();
    for arg in args.iter().map(String::as_str) {
        match arg {
            "-k" => opts.keep = true,
            "-b" => opts.non_patch = true,
            "-m" | "--message-id" => opts.message_id = true,
            "-u" | "--encoding=UTF-8" | "--encoding=utf-8" => (),
            "--scissors" => opts.scissors = true,
            "--no-scissors" => opts.scissors = false,
            "--no-inbody-headers" => opts.no_body_headers = true,
            _ if arg.starts_with('-') => return Err(bad()),
            _ => files.push(arg),
        }
    }
    let [msg, patch] = files[..] else {
        return Err(bad());
    };
    let mut raw = Vec::new();
    std::io::stdin().read_to_end(&mut raw)?;
    if raw.is_empty() {
        return Err(Fail::Code(1, format!("error: empty patch: '{patch}'")));
    }
    let message = Message::parse(&raw, &opts)?;
    for (path, data) in [(msg, &message.body), (patch, &message.patch)] {
        let path = std::env::current_dir()?.join(path);
        let wd = WorkDir::open(path.parent().ok_or_else(bad)?)?;
        wd.write_atomic(
            &path_bytes(Path::new(path.file_name().ok_or_else(bad)?)),
            data,
            0o666,
        )?;
    }
    emit(message.info().as_bytes());
    Ok(())
}
