//! The command grammar is line-oriented except for counted and delimited
//! data blocks. Read only as far as the current command so interactive
//! users can wait for query results before writing the rest of the stream.
use super::*;
use puregit::lfs::attributes::unquote_c;
use std::io::Read;

pub(super) struct Input<R> {
    reader: R,
    saved: Option<Vec<u8>>,
}

impl<R: BufRead> Input<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            saved: None,
        }
    }
    pub fn put(&mut self, line: Vec<u8>) {
        self.saved = Some(line);
    }
    pub fn line(&mut self) -> Result<Option<Vec<u8>>, Fail> {
        if let Some(line) = self.saved.take() {
            return Ok(Some(line));
        }
        let mut line = Vec::new();
        loop {
            line.clear();
            if self.reader.read_until(b'\n', &mut line)? == 0 {
                return Ok(None);
            }
            if line.ends_with(b"\n") {
                line.pop();
            }
            if !line.starts_with(b"#") {
                return Ok(Some(line));
            }
        }
    }

    pub fn required(&mut self) -> Result<Vec<u8>, Fail> {
        self.line()?.ok_or_else(|| "stream ends early".into())
    }

    pub fn field(&mut self, prefix: &[u8]) -> Result<Option<Vec<u8>>, Fail> {
        let Some(line) = self.line()? else {
            return Ok(None);
        };
        if let Some(value) = line.strip_prefix(prefix) {
            Ok(Some(value.to_vec()))
        } else {
            self.put(line);
            Ok(None)
        }
    }

    pub fn data(&mut self) -> Result<Vec<u8>, Fail> {
        let line = self.required()?;
        let raw = line
            .strip_prefix(b"data ")
            .ok_or_else(|| format!("Expected 'data n' command, found: {}", lossy(&line)))?;
        let mut bytes = Vec::new();
        if let Some(end) = raw.strip_prefix(b"<<") {
            loop {
                let pos = bytes.len();
                if self.reader.read_until(b'\n', &mut bytes)? == 0 {
                    return Err("EOF in data".into());
                }
                let part = &bytes[pos..];
                if part.strip_suffix(b"\n").unwrap_or(part) == end {
                    bytes.truncate(pos);
                    break;
                }
            }
        } else {
            let size = text(raw)?
                .parse::<u64>()
                .map_err(|_| "invalid data length")?;
            self.reader.by_ref().take(size).read_to_end(&mut bytes)?;
            if bytes.len() as u64 != size {
                return Err(format!(
                    "EOF in data ({} bytes remaining)",
                    size - bytes.len() as u64
                )
                .into());
            }
        }
        // A single optional LF after a data block is not part of it.
        if self.reader.fill_buf()?.first() == Some(&b'\n') {
            self.reader.consume(1);
        }
        Ok(bytes)
    }
}

pub(super) fn path(raw: &[u8]) -> Result<Vec<u8>, Fail> {
    if raw.starts_with(b"\"") {
        let (value, rest) = unquote_c(raw).ok_or("invalid quoted path")?;
        if !rest.is_empty() {
            return Err("garbage after quoted path".into());
        }
        Ok(value)
    } else {
        Ok(raw.to_vec())
    }
}

pub(super) fn split(raw: &[u8]) -> Result<(&[u8], &[u8]), Fail> {
    let pos = raw
        .iter()
        .position(|&c| c == b' ')
        .ok_or("missing space in command")?;
    Ok((&raw[..pos], &raw[pos + 1..]))
}

pub(super) fn pair(raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>), Fail> {
    let (a, b) = if raw.starts_with(b"\"") {
        let (path, tail) = unquote_c(raw).ok_or("invalid quoted source")?;
        (path, tail.strip_prefix(b" ").ok_or("missing destination")?)
    } else {
        let (a, b) = split(raw)?;
        (a.to_vec(), b)
    };
    Ok((a, path(b)?))
}
