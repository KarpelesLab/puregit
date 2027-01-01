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

/// Parse the final paragraph of a commit message. The subject and paragraphs
/// containing ordinary prose are not interpreted as lists of trailers.
pub fn parse(message: &[u8]) -> Vec<Trailer<'_>> {
    let message = message.trim_ascii_end();
    let mut offset = message.len();
    let mut start = None;
    for line in message.rsplit(|&b| b == b'\n') {
        if line.trim_ascii().is_empty() {
            start = Some(offset + 1);
            break;
        }
        offset = offset.saturating_sub(line.len() + 1);
    }
    let Some(start) = start else {
        return Vec::new();
    };
    let mut trailers = Vec::new();
    let mut rest = &message[start..];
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
        let Some(at) = line.iter().position(|&b| b == b':') else {
            return Vec::new();
        };
        let key = line[..at].trim_ascii_end();
        if key.is_empty() || !key.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
            return Vec::new();
        }
        trailers.push(Trailer {
            key,
            value: line[at + 1..].trim_ascii(),
        });
    }
    trailers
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
