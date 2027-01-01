//! Validate the CGI body framing and gzip trailer before returning EOF.
use compcol::{Decoder, Status};
use std::io::{self, BufRead, BufReader, Read, Take};

/// A streaming gzip request body with separate limits on the encoded and
/// expanded data. Read through EOF to verify all members and the declared
/// HTTP length. Suitable as input to [`crate::server::receive_pack_from`]
/// with no declared *expanded* length.
pub struct GzipBody<R> {
    input: BufReader<Take<R>>,
    decoder: compcol::gzip::Decoder,
    declared: Option<u64>,
    encoded_left: u64,
    decoded_left: u64,
    complete: bool,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl<R: Read> GzipBody<R> {
    /// Both the wire size and decoded size are limited to `maximum` bytes.
    /// Without a declared length, the reader must end at the body boundary.
    pub fn new(input: R, length: Option<u64>, maximum: u64) -> Self {
        let limit = length.unwrap_or(u64::MAX).min(maximum.saturating_add(1));
        Self {
            input: BufReader::new(input.take(limit)),
            decoder: compcol::gzip::Decoder::new(),
            declared: length,
            encoded_left: maximum,
            decoded_left: maximum,
            complete: false,
        }
    }

    /// True after a successful read to the verified end of the request.
    pub fn complete(&self) -> bool {
        self.complete
    }
}

impl<R: Read> Read for GzipBody<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.complete {
            return Ok(0);
        }
        loop {
            let bytes = self.input.fill_buf()?;
            let eof = bytes.is_empty();
            let (progress, status) = if eof {
                if self.declared.is_some_and(|length| length != 0) {
                    return Err(invalid("truncated HTTP request"));
                }
                self.decoder.finish(out)?
            } else {
                self.decoder.decode(bytes, out)?
            };
            self.input.consume(progress.consumed);
            self.encoded_left = self
                .encoded_left
                .checked_sub(progress.consumed as u64)
                .ok_or_else(|| invalid("compressed request too large"))?;
            if let Some(left) = &mut self.declared {
                *left -= progress.consumed as u64;
            }
            self.decoded_left = self
                .decoded_left
                .checked_sub(progress.written as u64)
                .ok_or_else(|| invalid("expanded request too large"))?;
            if status == Status::StreamEnd {
                if !self.input.fill_buf()?.is_empty() || self.declared.is_some_and(|left| left != 0)
                {
                    return Err(invalid("unexpected gzip body length"));
                }
                self.complete = true;
            }
            if progress.written != 0 || self.complete {
                return Ok(progress.written);
            }
            if progress.consumed == 0 {
                return Err(invalid("incomplete gzip request"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_members_and_limits() {
        let bytes = vec![42; 150_000];
        let member = compcol::vec::compress_to_vec::<compcol::gzip::Gzip>(&bytes).unwrap();
        let compressed = member.repeat(2);
        let size = compressed.len() as u64;
        struct Bytes<'a>(&'a [u8]);
        impl Read for Bytes<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                let n = out.len().min(1);
                self.0.read(&mut out[..n])
            }
        }
        let read = |input: &[u8], n, limit| {
            let mut output = Vec::new();
            GzipBody::new(Bytes(input), n, limit).read_to_end(&mut output)?;
            Ok::<_, io::Error>(output)
        };
        assert_eq!(
            read(&compressed, Some(size), 300_000).unwrap(),
            bytes.repeat(2)
        );
        assert!(read(&compressed, None, 299_999).is_err());
        assert!(read(&compressed, Some(size + 1), 300_000).is_err());
        assert!(read(&compressed, Some(size - 1), 300_000).is_err());
        let mut junk = compressed;
        junk.push(0);
        assert!(read(&junk, None, 300_000).is_err());
        assert_eq!(read(&junk, Some(size), 300_000).unwrap(), bytes.repeat(2));
        assert!(read(&member[..10], None, 300_000).is_err());
        assert!(read(&member, None, 10).is_err());
    }
}
