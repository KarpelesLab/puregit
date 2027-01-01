//! Borrowed commit message trailers, as used by shortlog and pretty formats.
use alloc::vec::Vec;

/// A trailer from the final paragraph. Continuation lines keep their indentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trailer<'a> {
    /// The token before the separator.
    pub key: &'a [u8],
    /// The value, without surrounding whitespace.
    pub value: &'a [u8],
}

/// A trailer block with its surrounding text. Non-trailer lines in a
/// recognized block are kept when rewriting the complete message.
#[derive(Debug)]
pub struct Block<'a> {
    /// Text before the trailer block.
    pub body: &'a [u8],
    /// Trailers and interspersed text, in input order.
    pub lines: Vec<Line<'a>>,
    /// Trailing blanks, comments and any patch after a divider.
    pub suffix: &'a [u8],
}

/// A line or a group of continued lines in a trailer block.
#[derive(Debug)]
pub enum Line<'a> {
    /// Parsed key and value.
    Trailer(Trailer<'a>),
    /// Other text to preserve during editing.
    Text(&'a [u8]),
}

/// Split a message for editing. The first line is always a subject. A
/// paragraph containing prose is accepted when it has a recognized token
/// and at least one trailer per four nonblank lines.
pub fn block<'a>(
    message: &'a [u8],
    separators: &[u8],
    divider: bool,
    known: impl Fn(&[u8]) -> bool,
) -> Block<'a> {
    let mut end = 0;
    let mut offset = 0;
    for raw in message.split_inclusive(|&b| b == b'\n') {
        if divider && raw.starts_with(b"---") && raw.get(3).is_none_or(u8::is_ascii_whitespace) {
            break;
        }
        offset += raw.len();
        if !raw.trim_ascii().is_empty() && !raw.starts_with(b"#") {
            end = offset;
        }
    }
    let input = &message[..end];
    let mut block = Block {
        body: input,
        lines: Vec::new(),
        suffix: &message[end..],
    };
    let mut start = 0;
    for raw in input.split_inclusive(|&b| b == b'\n') {
        start += raw.len();
        if raw.trim_ascii().is_empty() {
            block.body = &input[..start];
        }
    }
    if block.body.len() == end {
        return block;
    }
    let mut rest = &input[block.body.len()..];
    let (mut recognized, mut count) = (false, 0usize);
    while !rest.is_empty() {
        let end = rest
            .iter()
            .enumerate()
            .find(|&(i, b)| *b == b'\n' && !matches!(rest.get(i + 1), Some(b' ' | b'\t')))
            .map_or(rest.len(), |(i, _)| i);
        let line = &rest[..end];
        rest = rest.get(end + 1..).unwrap_or_default();
        if line.starts_with(b"#") {
            continue;
        }
        if let Some(at) = line.iter().position(|b| separators.contains(b)) {
            let key = line[..at].trim_ascii_end();
            if !key.is_empty() && key.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
                recognized |= key.eq_ignore_ascii_case(b"Signed-off-by") || known(key);
                count += 1;
                block.lines.push(Line::Trailer(Trailer {
                    key,
                    value: line[at + 1..].trim_ascii(),
                }));
                continue;
            }
        }
        block.lines.push(Line::Text(line));
    }
    if count != block.lines.len() && (!recognized || count * 4 < block.lines.len()) {
        block.lines.clear();
        block.body = input;
    }
    block
}

/// Parse the final trailer paragraph of a commit message, excluding trailing
/// comments and blank lines. Patch dividers are treated as ordinary text.
pub fn parse(message: &[u8]) -> Vec<Trailer<'_>> {
    block(message, b":", false, |_| false)
        .lines
        .into_iter()
        .filter_map(|line| match line {
            Line::Trailer(t) => Some(t),
            Line::Text(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn final_paragraph() {
        assert!(parse(b"Subject: value\n").is_empty());
        assert!(parse(b"Subject\n\nprose\nA: x\n").is_empty());
        let trailers = parse(b"Subject\n\nA: x\nB: yz\n more\n\n");
        assert_eq!(
            trailers,
            [
                Trailer {
                    key: b"A",
                    value: b"x"
                },
                Trailer {
                    key: b"B",
                    value: b"yz\n more"
                }
            ]
        );
    }
}
