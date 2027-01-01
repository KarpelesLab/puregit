//! Parse and apply unified text hunks and binary patches. All offsets in the API are zero-based.
//! File names and filesystem policy stay with the caller.
use crate::error::{Error, Result};
use alloc::format;
use alloc::string::ToString;
use alloc::vec::Vec;
mod binary;
mod file;
pub use binary::{Binary, binary_patch};
pub use file::FilePatch;

/// One line of a unified patch, retaining the original line ending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    /// Unchanged bytes, required on both sides.
    Context(Vec<u8>),
    /// Bytes in the old version.
    Remove(Vec<u8>),
    /// Bytes in the new version.
    Add(Vec<u8>),
}

impl Line {
    fn data(&self) -> &[u8] {
        match self {
            Self::Context(v) | Self::Remove(v) | Self::Add(v) => v,
        }
    }
    fn context(&self) -> bool {
        matches!(self, Self::Context(_))
    }
    fn in_old(&self) -> bool {
        !matches!(self, Self::Add(_))
    }
    fn in_new(&self) -> bool {
        !matches!(self, Self::Remove(_))
    }
}

/// A single change, including its surrounding context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// First line on the original side, or the insertion point.
    pub old: usize,
    /// First line on the resulting side, or the deletion point.
    pub new: usize,
    /// Optional text after the second pair of at signs, including a leading space.
    pub heading: Vec<u8>,
    /// Context lines, removals and additions in patch order.
    pub lines: Vec<Line>,
}

fn invalid() -> Error {
    Error::Parse("corrupt patch hunk".into())
}
fn range(text: &[u8]) -> Result<(usize, usize)> {
    let text = core::str::from_utf8(text).map_err(|_| invalid())?;
    let (start, len) = text.split_once(',').unwrap_or((text, "1"));
    let len: usize = len.parse().map_err(|_| invalid())?;
    let start: usize = start.parse().map_err(|_| invalid())?;
    let start = start
        .checked_sub(usize::from(len != 0))
        .ok_or_else(invalid)?;
    start.checked_add(len).ok_or_else(invalid)?;
    Ok((start, len))
}

fn counts(lines: &[Line]) -> (usize, usize) {
    (
        lines.iter().filter(|l| l.in_old()).count(),
        lines.iter().filter(|l| l.in_new()).count(),
    )
}

impl Hunk {
    /// Read the first hunk from a patch and return the remaining bytes.
    /// With `recount`, stop at the next header instead of trusting line
    /// counts edited by hand.
    pub fn parse(input: &[u8], recount: bool) -> Result<(Self, &[u8])> {
        let end = input.iter().position(|&b| b == b'\n').ok_or_else(invalid)?;
        let header = input[..end].strip_prefix(b"@@ -").ok_or_else(invalid)?;
        let mut fields = header.splitn(3, |&b| b == b' ');
        let (old, left) = range(fields.next().ok_or_else(invalid)?)?;
        let (new, right) = range(
            fields
                .next()
                .and_then(|s| s.strip_prefix(b"+"))
                .ok_or_else(invalid)?,
        )?;
        let heading = fields
            .next()
            .and_then(|s| s.strip_prefix(b"@@"))
            .ok_or_else(invalid)?
            .to_vec();
        let mut rest = &input[end + 1..];
        let mut lines = Vec::new();
        let (mut before, mut after) = (0, 0);
        while !rest.is_empty() && (recount || before < left || after < right) {
            let row = rest
                .split_inclusive(|&c| c == b'\n')
                .next()
                .ok_or_else(invalid)?;
            if !matches!(row[0], b' ' | b'+' | b'-' | b'\n') {
                break;
            }
            let mut data = if row[0] == b'\n' {
                row.to_vec()
            } else {
                row[1..].to_vec()
            };
            rest = &rest[row.len()..];
            if rest.starts_with(b"\\ ") {
                if data.pop() != Some(b'\n') {
                    return Err(invalid());
                }
                let marker = rest
                    .iter()
                    .position(|&c| c == b'\n')
                    .map_or(rest.len(), |i| i + 1);
                rest = &rest[marker..];
            }
            let line = match row[0] {
                b'-' => Line::Remove(data),
                b'+' => Line::Add(data),
                _ => Line::Context(data),
            };
            before += usize::from(line.in_old());
            after += usize::from(line.in_new());
            lines.push(line);
        }
        if (!recount && (before != left || after != right)) || lines.iter().all(Line::context) {
            return Err(invalid());
        }
        Ok((
            Self {
                old,
                new,
                heading,
                lines,
            },
            rest,
        ))
    }

    /// Format with recomputed line counts and missing-final-newline markers.
    pub fn serialize(&self) -> Vec<u8> {
        let range = |start: usize, count: usize| match count {
            0 => format!("{start},0"),
            1 => start.saturating_add(1).to_string(),
            _ => format!("{},{}", start.saturating_add(1), count),
        };
        let (a, b) = counts(&self.lines);
        let mut out = format!("@@ -{} +{} @@", range(self.old, a), range(self.new, b)).into_bytes();
        out.extend(&self.heading);
        out.push(b'\n');
        for line in &self.lines {
            out.push(match line {
                Line::Context(_) => b' ',
                Line::Remove(_) => b'-',
                Line::Add(_) => b'+',
            });
            out.extend(line.data());
            if !line.data().ends_with(b"\n") {
                out.extend(b"\n\\ No newline at end of file\n");
            }
        }
        out
    }

    /// Exchange old and new sides in place.
    pub fn reverse(&mut self) {
        core::mem::swap(&mut self.old, &mut self.new);
        for line in &mut self.lines {
            *line = match line {
                Line::Context(_) => continue,
                Line::Remove(v) => Line::Add(core::mem::take(v)),
                Line::Add(v) => Line::Remove(core::mem::take(v)),
            }
        }
    }

    /// Split at unchanged lines. Adjacent pieces may share context.
    pub fn split(&self, context: usize) -> Vec<Self> {
        let mut out = Vec::new();
        let (mut old, mut new, mut start) = (self.old, self.new, 0);
        while start < self.lines.len() {
            let lead = self.lines[start..]
                .iter()
                .take_while(|l| l.context())
                .count();
            start += lead;
            if start == self.lines.len() {
                break;
            }
            let changed = self.lines[start..]
                .iter()
                .take_while(|l| !l.context())
                .count();
            let end = start + changed;
            let tail = self.lines[end..].iter().take_while(|l| l.context()).count();
            let skip = lead.saturating_sub(context);
            out.push(Self {
                old: old.saturating_add(skip),
                new: new.saturating_add(skip),
                heading: if out.is_empty() {
                    self.heading.clone()
                } else {
                    Vec::new()
                },
                lines: self.lines[start - lead + skip..end + tail.min(context)].to_vec(),
            });
            let (a, b) = counts(&self.lines[start..end]);
            old = old.saturating_add(lead + a);
            new = new.saturating_add(lead + b);
            start = end;
        }
        out
    }
}

/// Apply hunks to a snapshot. Context is checked against the input, so
/// independently selected adjacent hunks can safely share context.
/// When `offsets` is set, also try nearby lines if the expected position
/// has moved. Any unmatched or overlapping edit rejects the whole result.
pub fn apply(input: &[u8], hunks: &[Hunk], offsets: bool) -> Result<Vec<u8>> {
    apply_inner(input, hunks, offsets, None)
}

/// Apply all non-overlapping hunks whose preimages match. Return the resulting
/// bytes and the zero-based indices of rejected hunks, in input order. A
/// malformed hunk remains a hard error. This scans the input into lines once.
pub fn apply_with_rejects(
    input: &[u8],
    hunks: &[Hunk],
    offsets: bool,
) -> Result<(Vec<u8>, Vec<usize>)> {
    let mut rejected = Vec::new();
    let out = apply_inner(input, hunks, offsets, Some(&mut rejected))?;
    Ok((out, rejected))
}

fn apply_inner(
    input: &[u8],
    hunks: &[Hunk],
    offsets: bool,
    mut rejects: Option<&mut Vec<usize>>,
) -> Result<Vec<u8>> {
    let lines: Vec<_> = input.split_inclusive(|&b| b == b'\n').collect();
    let mut out = Vec::with_capacity(input.len());
    let mut cursor = 0usize;
    for (number, hunk) in hunks.iter().enumerate() {
        let old: Vec<_> = hunk
            .lines
            .iter()
            .filter(|line| line.in_old())
            .map(Line::data)
            .collect();
        let lead = hunk.lines.iter().take_while(|l| l.context()).count();
        let tail = hunk.lines.iter().rev().take_while(|l| l.context()).count();
        if lead == hunk.lines.len() {
            return Err(invalid());
        }
        let fail = || {
            Error::Parse(format!(
                "patch does not apply at line {}",
                hunk.old.saturating_add(1)
            ))
        };
        let start = lines.len().checked_sub(old.len()).and_then(|max| {
            let first = cursor.saturating_sub(lead);
            if first > max {
                return None;
            }
            let matches = |n: usize| n >= first && n <= max && lines[n..n + old.len()] == old;
            if matches(hunk.old) {
                return Some(hunk.old);
            }
            if !offsets || old.is_empty() {
                return None;
            }
            let center = hunk.old.clamp(first, max);
            (0..=(max - center).max(center - first))
                .flat_map(|i| [center.checked_add(i), center.checked_sub(i)])
                .flatten()
                .find(|&n| matches(n))
        });
        let Some(start) = start else {
            if let Some(rejected) = rejects.as_mut() {
                rejected.push(number);
                continue;
            }
            return Err(fail());
        };
        for line in &lines[cursor..start + lead] {
            out.extend(*line);
        }
        for line in &hunk.lines[lead..hunk.lines.len() - tail] {
            if line.in_new() {
                out.extend(line.data());
            }
        }
        cursor = start + old.len() - tail;
    }
    for line in &lines[cursor..] {
        out.extend(*line);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_and_reverse() {
        let a = b"a\nb\nc\nd\ne";
        let b = b"a\nB\nnew\nc\nD\ne\n";
        let bytes = crate::diff::hunks(a, b, &crate::diff::HunkOptions::default());
        let (hunk, rest) = Hunk::parse(&bytes, false).unwrap();
        assert!(rest.is_empty());
        assert_eq!(hunk.serialize(), bytes);
        let mut parts = hunk.split(3);
        assert_eq!(parts.len(), 2);
        assert_eq!(apply(a, &parts, false).unwrap(), b);
        assert_eq!(apply(a, &parts[..1], false).unwrap(), b"a\nB\nnew\nc\nd\ne");
        for part in &mut parts {
            part.reverse();
        }
        assert_eq!(apply(b, &parts, false).unwrap(), a);
        assert!(apply(a, &parts, false).is_err());
    }
    #[test]
    fn rejects_invalid_sizes_and_context() {
        for raw in [
            &b"@@ -0 +1 @@\n-a\n+b\n"[..],
            b"@@ -1,999999999999999999999999 +1 @@\n",
            b"@@ -1 +1 @@\n x\n",
            b"@@ -1 +1 @@\n-a\n",
        ] {
            assert!(Hunk::parse(raw, false).is_err());
        }
    }
}
