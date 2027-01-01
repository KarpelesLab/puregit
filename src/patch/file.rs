//! Unified and Git extended file headers.
use super::{Binary, Hunk, Line};
use crate::error::{Error, Result};
use crate::lfs::attributes::unquote_c;
use crate::object::FileMode;
use alloc::vec::Vec;

/// A file in a patch. Paths have been unquoted and stripped but are still
/// untrusted. Validate them before passing them to any filesystem API.
#[derive(Default, Debug)]
pub struct FilePatch {
    /// Original path. Absent for a creation.
    pub old: Option<Vec<u8>>,
    /// Result path. Absent for a deletion.
    pub new: Option<Vec<u8>>,
    /// Expected input mode, when recorded.
    pub old_mode: Option<FileMode>,
    /// Mode to install, when recorded.
    pub new_mode: Option<FileMode>,
    /// Hexadecimal object names from the index line, possibly abbreviated.
    pub ids: Option<(Vec<u8>, Vec<u8>)>,
    /// Percentage of unchanged material for a copy or rename.
    pub similarity: Option<u8>,
    /// Whether to keep the source.
    pub copy: bool,
    /// Unified text changes.
    pub hunks: Vec<Hunk>,
    /// Whether the patch describes binary content.
    pub binary: bool,
    /// Binary replacement, if supplied.
    pub forward: Option<Binary>,
    /// Binary replacement to undo the change, if supplied.
    pub backward: Option<Binary>,
}

fn bad() -> Error {
    Error::Parse("corrupt patch header".into())
}

fn line(input: &[u8]) -> (&[u8], &[u8]) {
    match input.iter().position(|&b| b == b'\n') {
        Some(n) => (&input[..n], &input[n + 1..]),
        None => (input, &[]),
    }
}

fn mode(raw: &[u8]) -> Result<FileMode> {
    let bits =
        u32::from_str_radix(core::str::from_utf8(raw).map_err(|_| bad())?, 8).map_err(|_| bad())?;
    let mode = FileMode::from_mode_bits(bits)?;
    if mode == FileMode::Tree {
        return Err(bad());
    }
    Ok(mode)
}

fn name(raw: &[u8], strip: usize) -> Result<Option<Vec<u8>>> {
    let raw = raw.split(|&b| b == b'\t').next().ok_or_else(bad)?;
    let quoted;
    let mut path = if raw.starts_with(b"\"") {
        let (decoded, right) = unquote_c(raw).ok_or_else(bad)?;
        if !right.trim_ascii().is_empty() {
            return Err(bad());
        }
        quoted = decoded;
        &quoted[..]
    } else {
        raw
    };
    if path == b"/dev/null" {
        return Ok(None);
    }
    for _ in 0..strip {
        let slash = path.iter().position(|&b| b == b'/').ok_or_else(bad)?;
        path = &path[slash + 1..];
    }
    if path.is_empty() {
        return Err(bad());
    }
    Ok(Some(path.to_vec()))
}

fn names(data: &[u8], strip: usize) -> Result<(Vec<u8>, Vec<u8>)> {
    // In an unquoted "diff --git" header either name can contain spaces.
    // Prefer a split at which the two paths agree after prefix removal.
    // Try the midpoint first. It is exact for equal length prefixes
    // and ordinary unchanged names, even with many embedded spaces.
    let at = data.len() / 2;
    let pair = |i: usize| -> Option<(Vec<u8>, Vec<u8>)> {
        if data.get(i) != Some(&b' ') {
            return None;
        }
        Some((
            name(&data[..i], strip).ok()??,
            name(&data[i + 1..], strip).ok()??,
        ))
    };
    if let Some((a, b)) = pair(at)
        && a == b
    {
        return Ok((a, b));
    }
    // A rename/copy supplies explicit names below. Avoid attempting to
    // decode the whole header once for every space in the name.
    if data.starts_with(b"\"") {
        let (_, tail) = unquote_c(data).ok_or_else(bad)?;
        return pair(data.len() - tail.len()).ok_or_else(bad);
    }
    let split = data
        .windows(3)
        .position(|s| s == b" b/")
        .or_else(|| data.windows(2).position(|s| s == b" \""))
        .or_else(|| data.iter().position(|&c| c == b' '));
    split.and_then(pair).ok_or_else(bad)
}

impl FilePatch {
    /// Read the file changes in a patch or a mail message, skipping the
    /// introductory text. `strip` is the number of path components to drop
    /// (normally one). Use `recount` for manually edited unified hunks.
    pub fn parse_all(mut input: &[u8], strip: usize, recount: bool) -> Result<Vec<Self>> {
        let mut files = Vec::new();
        while !input.is_empty() {
            let (header, after) = line(input);
            let mut file = Self::default();
            let mut meta = false;
            let mut paired = false;
            if let Some(raw) = header.strip_prefix(b"diff --git ") {
                if raw.len() > 65536 {
                    return Err(bad());
                }
                let (old, new) = names(raw, strip)?;
                file.old = Some(old);
                file.new = Some(new);
                input = after;
                while !input.is_empty() {
                    let (row, rest) = line(input);
                    if let Some(raw) = row.strip_prefix(b"index ") {
                        let mut words = raw.split(|&b| b == b' ');
                        let pair = words.next().ok_or_else(bad)?;
                        let mid = pair.windows(2).position(|s| s == b"..").ok_or_else(bad)?;
                        let (a, b) = (&pair[..mid], &pair[mid + 2..]);
                        if [a, b]
                            .iter()
                            .any(|s| s.is_empty() || !s.iter().all(u8::is_ascii_hexdigit))
                        {
                            return Err(bad());
                        }
                        file.ids = Some((a.to_vec(), b.to_vec()));
                        if let Some(bits) = words.next() {
                            let value = mode(bits)?;
                            file.old_mode = Some(value);
                            file.new_mode = Some(value);
                        }
                    } else if let Some(raw) = row.strip_prefix(b"new file mode ") {
                        file.old = None;
                        file.new_mode = Some(mode(raw)?);
                        meta = true;
                    } else if let Some(raw) = row.strip_prefix(b"deleted file mode ") {
                        file.new = None;
                        file.old_mode = Some(mode(raw)?);
                        meta = true;
                    } else if let Some(raw) = row.strip_prefix(b"old mode ") {
                        file.old_mode = Some(mode(raw)?);
                        meta = true;
                    } else if let Some(raw) = row.strip_prefix(b"new mode ") {
                        file.new_mode = Some(mode(raw)?);
                        meta = true;
                    } else if let Some(raw) = row.strip_prefix(b"similarity index ") {
                        file.similarity = Some(
                            core::str::from_utf8(raw.strip_suffix(b"%").ok_or_else(bad)?)
                                .map_err(|_| bad())?
                                .parse()
                                .map_err(|_| bad())?,
                        );
                    } else if let Some(raw) = row
                        .strip_prefix(b"rename from ")
                        .or_else(|| row.strip_prefix(b"copy from "))
                    {
                        file.old = name(raw, strip.saturating_sub(1))?;
                        file.copy = row.starts_with(b"copy ");
                        meta = true;
                    } else if let Some(raw) = row
                        .strip_prefix(b"rename to ")
                        .or_else(|| row.strip_prefix(b"copy to "))
                    {
                        file.new = name(raw, strip.saturating_sub(1))?;
                        meta = true;
                    } else if !row.starts_with(b"dissimilarity index ") {
                        break;
                    }
                    input = rest;
                }
            } else if !header.starts_with(b"--- ") || !after.starts_with(b"+++ ") {
                input = after;
                continue;
            }
            if input.starts_with(b"--- ") {
                let (old, rest) = line(input);
                let (new, rest) = line(rest);
                file.old = name(&old[4..], strip)?;
                file.new = name(new.strip_prefix(b"+++ ").ok_or_else(bad)?, strip)?;
                paired = true;
                input = rest;
            }
            if let Some(mut rest) = input.strip_prefix(b"GIT binary patch\n") {
                file.binary = true;
                let (forward, next) = Binary::parse(rest, 1 << 30)?;
                file.forward = Some(forward);
                rest = next;
                if rest.starts_with(b"literal ") || rest.starts_with(b"delta ") {
                    let (reverse, next) = Binary::parse(rest, 1 << 30)?;
                    file.backward = Some(reverse);
                    rest = next;
                }
                input = rest;
            } else if input.starts_with(b"Binary files ") {
                file.binary = true;
                input = line(input).1;
            } else {
                while input.starts_with(b"@@ ") {
                    let (h, rest) = Hunk::parse(input, recount)?;
                    file.hunks.push(h);
                    input = rest;
                }
                if file.hunks.is_empty() && (!meta || paired) {
                    return Err(bad());
                }
            }
            if file.old.is_none() && file.new.is_none() {
                return Err(bad());
            }
            files.push(file);
        }
        Ok(files)
    }

    /// Reverse both the file metadata and the edits.
    pub fn reverse(&mut self) {
        core::mem::swap(&mut self.old, &mut self.new);
        core::mem::swap(&mut self.old_mode, &mut self.new_mode);
        core::mem::swap(&mut self.forward, &mut self.backward);
        if let Some((a, b)) = &mut self.ids {
            core::mem::swap(a, b);
        }
        for h in &mut self.hunks {
            h.reverse();
        }
    }

    /// Numbers of added and deleted lines.
    pub fn counts(&self) -> (usize, usize) {
        let mut count = (0, 0);
        for line in self.hunks.iter().flat_map(|h| &h.lines) {
            match line {
                Line::Add(_) => count.0 += 1,
                Line::Remove(_) => count.1 += 1,
                _ => (),
            }
        }
        count
    }
}
