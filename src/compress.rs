//! zlib (RFC 1950) compression, the on-disk encoding for git data.
//!
//! Both loose objects and the object contents inside a packfile are stored as
//! zlib streams. These are thin one-shot wrappers over [`compcol`]'s pure-Rust
//! `zlib` codec, mapping its errors into [`crate::Error`].
//!
//! The capped [`inflate_capped`] variant is the one object/pack code should
//! prefer: a loose object header declares its uncompressed size, so we can
//! bound the output and refuse a corrupt or hostile stream that would otherwise
//! decompress without limit.

use alloc::vec::Vec;
use compcol::zlib::Zlib;

use crate::error::{Error, Result};

/// Compresses `data` into a zlib stream (default compression level).
pub fn deflate(data: &[u8]) -> Result<Vec<u8>> {
    Ok(compcol::vec::compress_to_vec::<Zlib>(data)?)
}

/// Decompresses a complete zlib stream with no explicit output bound.
///
/// Prefer [`inflate_capped`] wherever the expected size is known (it always is
/// for git objects, which prefix their uncompressed length).
pub fn inflate(data: &[u8]) -> Result<Vec<u8>> {
    Ok(compcol::vec::decompress_to_vec::<Zlib>(data)?)
}

/// Decompresses a zlib stream, refusing to produce more than `max` bytes.
///
/// Used by the loose-object and packfile readers, which know the declared
/// uncompressed size up front: a stream that tries to exceed it is corrupt (or
/// malicious) and is rejected rather than allowed to exhaust memory. `data` may
/// contain trailing bytes after the zlib stream (a packfile object is followed
/// by more objects and the pack checksum); decoding stops cleanly at the stream
/// end and ignores them.
///
/// This drives the streaming decoder over a fixed scratch buffer and enforces
/// `max` against the accumulated output itself, rather than delegating the
/// bound to the codec. That deliberately avoids `compcol`'s
/// `decompress_to_vec_capped`, whose budgeted decoder spins forever when the
/// decoded size meets the cap exactly while the stream trailer (or following
/// pack bytes) is still unconsumed — the common case for a packed object, whose
/// cap is its exact declared size.
pub fn inflate_capped(data: &[u8], max: usize) -> Result<Vec<u8>> {
    inflate_counted(data, max).map(|(out, _consumed)| out)
}

/// Decompresses one zlib stream and returns the output plus the *exact*
/// compressed length, suitable for packfile iteration. Since compcol 0.7.9
/// guarantees that bytes after the trailer are never counted as consumed,
/// there is no need to inflate shorter prefixes to recover the boundary.
pub fn inflate_exact(data: &[u8], max: usize) -> Result<(Vec<u8>, usize)> {
    inflate_counted(data, max)
}

/// Like [`inflate_capped`], but also returns the consumed zlib stream length.
pub fn inflate_counted(data: &[u8], max: usize) -> Result<(Vec<u8>, usize)> {
    decode_counted(compcol::zlib::Decoder::new(), data, max, true)
}

/// Decode a gzip member, bounding the expanded body of a smart HTTP request.
#[cfg(feature = "server")]
pub fn gunzip_capped(data: &[u8], max: usize) -> Result<Vec<u8>> {
    let (bytes, consumed) = decode_counted(compcol::gzip::Decoder::new(), data, max, true)?;
    if consumed != data.len() {
        return Err(Error::Compression("trailing data after gzip stream".into()));
    }
    Ok(bytes)
}

// The same progress and output checks apply to a memory slice and a
// buffered file. Leave any bytes beyond this zlib member in the reader.
trait Input {
    fn bytes(&mut self) -> Result<&[u8]>;
    fn advance(&mut self, n: usize);
}

impl Input for &[u8] {
    fn bytes(&mut self) -> Result<&[u8]> {
        Ok(self)
    }
    fn advance(&mut self, n: usize) {
        *self = &self[n..];
    }
}

#[cfg(feature = "std")]
pub(crate) fn inflate_reader(
    reader: &mut impl std::io::BufRead,
    max: usize,
) -> Result<(Vec<u8>, usize)> {
    read_member(reader, max, true)
}

#[cfg(feature = "std")]
pub(crate) fn read_member(
    reader: &mut impl std::io::BufRead,
    max: usize,
    collect: bool,
) -> Result<(Vec<u8>, usize)> {
    decode_counted(compcol::zlib::Decoder::new(), Stream(reader), max, collect)
}

#[cfg(feature = "std")]
struct Stream<'a, R>(&'a mut R);
#[cfg(feature = "std")]
impl<R: std::io::BufRead> Input for Stream<'_, R> {
    fn bytes(&mut self) -> Result<&[u8]> {
        Ok(self.0.fill_buf()?)
    }
    fn advance(&mut self, n: usize) {
        self.0.consume(n);
    }
}

// Count the exact compressed input while hashing an entire pack member.
// Passing the original bytes through the callback avoids allocating a
// buffer as large as the uncompressed object during indexing.
fn hash_member(
    input: impl Input,
    algo: crate::HashAlgo,
    ty: crate::object::ObjectType,
    size: usize,
) -> Result<(crate::ObjectId, usize)> {
    use purecrypto::hash::{Digest, Sha1, Sha256};
    fn run<D: Digest>(
        input: impl Input,
        algo: crate::HashAlgo,
        ty: crate::object::ObjectType,
        size: usize,
    ) -> Result<(crate::ObjectId, usize)> {
        let mut digest = D::new();
        digest.update(&crate::hash::loose_header(ty, size));
        let (written, consumed) =
            visit_counted(compcol::zlib::Decoder::new(), input, size, |bytes| {
                digest.update(bytes)
            })?;
        if written != size {
            return Err(Error::Pack("pack: incorrect object length".into()));
        }
        Ok((
            crate::ObjectId::from_bytes(algo, digest.finalize().as_ref())?,
            consumed,
        ))
    }
    match algo {
        crate::HashAlgo::Sha1 => run::<Sha1>(input, algo, ty, size),
        crate::HashAlgo::Sha256 => run::<Sha256>(input, algo, ty, size),
    }
}

pub(crate) fn hash_slice(
    data: &[u8],
    algo: crate::HashAlgo,
    ty: crate::object::ObjectType,
    size: usize,
) -> Result<(crate::ObjectId, usize)> {
    hash_member(data, algo, ty, size)
}

#[cfg(feature = "std")]
pub(crate) fn hash_reader(
    reader: &mut impl std::io::BufRead,
    algo: crate::HashAlgo,
    ty: crate::object::ObjectType,
    size: usize,
) -> Result<(crate::ObjectId, usize)> {
    hash_member(Stream(reader), algo, ty, size)
}

fn decode_counted(
    dec: impl compcol::Decoder,
    data: impl Input,
    max: usize,
    collect: bool,
) -> Result<(Vec<u8>, usize)> {
    let mut out = Vec::new();
    let (_, consumed) = visit_counted(dec, data, max, |bytes| {
        if collect {
            out.extend_from_slice(bytes);
        }
    })?;
    Ok((out, consumed))
}

fn visit_counted(
    mut dec: impl compcol::Decoder,
    mut data: impl Input,
    max: usize,
    mut visit: impl FnMut(&[u8]),
) -> Result<(usize, usize)> {
    use compcol::Status;
    // A real (non-empty) scratch buffer means `OutputFull` always reflects a
    // full *scratch* — guaranteeing forward progress — never an exhausted
    // budget that would stall.
    let mut scratch = [0u8; 16 * 1024];

    let mut consumed = 0usize;
    let mut written = 0usize;
    loop {
        let chunk = data.bytes()?;
        if chunk.is_empty() {
            break;
        }
        let (progress, status) = dec.decode(chunk, &mut scratch).map_err(map_err)?;
        data.advance(progress.consumed);
        written = written.saturating_add(progress.written);
        visit(&scratch[..progress.written]);
        consumed += progress.consumed;
        if written > max {
            return Err(Error::Compression("inflate exceeded declared size".into()));
        }
        match status {
            Status::StreamEnd => return Ok((written, consumed)),
            Status::InputEmpty if progress.consumed != 0 => continue,
            Status::InputEmpty => break,
            Status::OutputFull => {
                // `OutputFull` with forward progress means our scratch filled —
                // drain and continue. `OutputFull` with *no* progress is how the
                // zlib decoder signals it has finished the stream (and will not
                // consume the trailing pack bytes): stop and flush via finish().
                if progress.written == 0 && progress.consumed == 0 {
                    break;
                }
            }
        }
    }
    // Flush: the decoder must now report the stream end. A non-end status with
    // nothing left to write means the input was truncated mid-stream.
    loop {
        let (progress, status) = dec.finish(&mut scratch).map_err(map_err)?;
        written = written.saturating_add(progress.written);
        visit(&scratch[..progress.written]);
        if written > max {
            return Err(Error::Compression("inflate exceeded declared size".into()));
        }
        match status {
            Status::StreamEnd => return Ok((written, consumed)),
            _ if progress.written == 0 => {
                return Err(Error::Compression("truncated zlib stream".into()));
            }
            _ => continue,
        }
    }
}

fn map_err(e: compcol::Error) -> Error {
    use alloc::format;
    Error::Compression(format!("{e:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "server")]
    fn bounded_gzip() {
        let data = [7u8; 40960];
        let z = compcol::vec::compress_to_vec::<compcol::gzip::Gzip>(&data).unwrap();
        assert_eq!(gunzip_capped(&z, data.len()).unwrap(), data);
        assert!(gunzip_capped(&z, data.len() - 1).is_err());
        assert!(gunzip_capped(&z[..z.len() - 1], data.len()).is_err());
    }

    #[test]
    #[cfg(feature = "std")]
    fn read_fragmented_member() {
        use std::io::{BufReader, Read};
        let plain = (0..70000).map(|i| (i * 37) as u8).collect::<Vec<_>>();
        let mut wire = deflate(&plain).unwrap();
        let len = wire.len();
        wire.extend_from_slice(b"next");
        for cap in [1, 2, 7, 1024] {
            let mut reader = BufReader::with_capacity(cap, wire.as_slice());
            assert_eq!(
                inflate_reader(&mut reader, plain.len()).unwrap(),
                (plain.clone(), len)
            );
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).unwrap();
            assert_eq!(rest, b"next");
        }
        assert!(inflate_reader(&mut &wire[..len - 1], plain.len()).is_err());
    }

    #[test]
    fn roundtrip() {
        let msg = b"the quick brown fox jumps over the lazy dog";
        let z = deflate(msg).unwrap();
        assert_eq!(inflate(&z).unwrap(), msg);
        assert_eq!(inflate_capped(&z, msg.len()).unwrap(), msg);
    }

    #[test]
    fn cap_is_enforced() {
        let z = deflate(&[7u8; 4096]).unwrap();
        assert!(inflate_capped(&z, 16).is_err());
    }

    // Regression: a packed object is decoded with a cap equal to its exact
    // declared size, and its zlib stream is followed by trailing bytes (the
    // next object + the pack checksum). The exact-cap-with-trailer case must
    // terminate, not spin. The empty payload (cap 0) is the sharpest version.
    #[test]
    fn exact_cap_with_trailing_bytes() {
        for payload in [&b""[..], &b"hello\n"[..], &[9u8; 5000][..]] {
            let mut z = deflate(payload).unwrap();
            z.extend_from_slice(b"TRAILING-PACK-BYTES-AND-CHECKSUM");
            let got = inflate_capped(&z, payload.len()).unwrap();
            assert_eq!(got, payload, "exact-cap decode for len {}", payload.len());
        }
    }

    #[test]
    fn over_cap_by_one_is_rejected() {
        let z = deflate(b"hello\n").unwrap();
        assert!(inflate_capped(&z, 5).is_err()); // declares 5, stream yields 6
    }

    // A scratch-buffer-sized output (forcing several real `OutputFull` drains)
    // must still decode correctly and not be confused with the no-progress
    // "done" signal.
    #[test]
    fn large_output_drains_correctly() {
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut z = deflate(&payload).unwrap();
        z.extend_from_slice(b"TRAILER");
        assert_eq!(inflate_capped(&z, payload.len()).unwrap(), payload);
    }

    // inflate_exact must report the exact compressed stream length even with
    // trailing bytes present (packfile iteration relies on it to locate the next
    // object). The empty payload is the sharp case where the raw decoder
    // over-reads its bit buffer past the stream end.
    #[test]
    fn inflate_exact_reports_true_length() {
        for payload in [&b""[..], &b"hi\n"[..], &[5u8; 1000][..], &[0u8; 70_000][..]] {
            let stream = deflate(payload).unwrap();
            let exact = stream.len();

            let (out, n) = inflate_exact(&stream, payload.len()).unwrap();
            assert_eq!(out, payload);
            assert_eq!(n, exact, "no-trailer exact for len {}", payload.len());

            let mut with_trailer = stream.clone();
            with_trailer.extend_from_slice(b"NEXTOBJECTHEADER....");
            let (out2, n2) = inflate_exact(&with_trailer, payload.len()).unwrap();
            assert_eq!(out2, payload);
            assert_eq!(n2, exact, "with-trailer exact for len {}", payload.len());
        }
    }
}
