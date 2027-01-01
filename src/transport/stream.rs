//! Bounded stream framing shared by SSH and native git connections.
use crate::oid::HashAlgo;
use crate::protocol::{RefAdvertisement, pktline};
use crate::{Error, Result};
use std::io::{BufReader, Read};

const MAX_ADVERTISEMENT_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Decode each pkt-line exactly once. After the flush the peer waits for
/// our request, so there is no response data for this buffer to retain.
pub(super) fn advertisement(input: impl Read, algo: HashAlgo) -> Result<RefAdvertisement> {
    let mut stream = BufReader::new(input);
    let mut bytes = 0;
    let mut packets = 0;
    let mut next = || -> Result<Option<Vec<u8>>> {
        loop {
            let mut prefix = [0u8; 4];
            stream.read_exact(&mut prefix)?;
            let size = pktline::parse_len_prefix(&prefix)? as usize;
            packets += 1;
            bytes += size.max(4);
            if packets > pktline::MAX_PACKETS || bytes > MAX_ADVERTISEMENT_BYTES {
                return Err(Error::Protocol("advertisement exceeded size limit".into()));
            }
            match size {
                0 => return Ok(None),
                1 | 2 => continue,
                4..=pktline::MAX_PKTLINE_LEN => {
                    let mut payload = vec![0; size - 4];
                    stream.read_exact(&mut payload)?;
                    return Ok(Some(payload));
                }
                _ => {
                    return Err(Error::Protocol(
                        "invalid advertisement packet length".into(),
                    ));
                }
            }
        }
    };
    RefAdvertisement::parse_lines(algo, std::iter::from_fn(|| next().transpose()))
}

pub(super) fn push(
    mut stream: impl Read + std::io::Write,
    send: &mut super::PackSender<'_>,
) -> Result<Vec<u8>> {
    use std::io::Write;
    {
        let mut output = std::io::BufWriter::with_capacity(65536, &mut stream);
        send(&mut output)?;
        output.flush()?;
    }
    response(stream)
}

pub(super) fn response(input: impl Read) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    input.take(MAX_RESPONSE_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(Error::Protocol("response exceeded size limit".into()));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_fragmented_greetings_and_requires_flush() {
        struct Bytewise<'a>(&'a [u8]);
        impl Read for Bytewise<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let len = out.len().min(1);
                self.0.read(&mut out[..len])
            }
        }
        let mut data = pktline::encode_data(b"version 1\n").unwrap();
        for i in 0..128 {
            data.extend(
                pktline::encode_data(format!("{i:040x} refs/heads/branch{i}\n").as_bytes())
                    .unwrap(),
            );
        }
        assert!(advertisement(Bytewise(&data), HashAlgo::Sha1).is_err());
        data.extend_from_slice(b"0000");
        let advert = advertisement(Bytewise(&data), HashAlgo::Sha1).unwrap();
        assert_eq!(advert.refs.len(), 128);
        assert_eq!(advert.refs.last().unwrap().name, "refs/heads/branch127");
    }
}
