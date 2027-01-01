//! Git cruft pack timestamps. Row i belongs to the i-th object in the
//! sorted index, independent of the physical order of objects in the pack.
use super::*;
use crate::hash::hash_bytes;

fn hash_version(algo: HashAlgo) -> u32 {
    match algo {
        HashAlgo::Sha1 => 1,
        HashAlgo::Sha256 => 2,
    }
}

/// Encode the MTME version 1 sidecar for a pack. Times are Unix seconds.
pub fn encode(pack: ObjectId, times: impl IntoIterator<Item = u32>) -> Vec<u8> {
    let mut out = b"MTME\0\0\0\x01".to_vec();
    out.extend_from_slice(&hash_version(pack.algo()).to_be_bytes());
    for time in times {
        out.extend_from_slice(&time.to_be_bytes());
    }
    out.extend_from_slice(pack.as_bytes());
    out.extend(hash_bytes(pack.algo(), &out));
    out
}

/// Check the version, number of timestamps, associated pack and checksum.
pub fn parse(data: &[u8], pack: ObjectId, count: usize) -> Result<Vec<u32>> {
    let algo = pack.algo();
    let n = algo.raw_len();
    let invalid = || Error::Pack("invalid cruft pack mtimes".into());
    if count
        .checked_mul(4)
        .and_then(|len| len.checked_add(12 + 2 * n))
        != Some(data.len())
        || !data.starts_with(b"MTME\0\0\0\x01")
        || be32(&data[8..12]) != hash_version(algo)
    {
        return Err(invalid());
    }
    let end = data.len() - n;
    if &data[end - n..end] != pack.as_bytes() || hash_bytes(algo, &data[..end]) != data[end..] {
        return Err(invalid());
    }
    Ok(data[12..end - n]
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_be_bytes)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_both_hash_formats_and_associations() {
        for algo in [HashAlgo::Sha1, HashAlgo::Sha256] {
            let pack = ObjectId::zero(algo);
            let times = [1, 0, u32::MAX];
            let data = encode(pack, times);
            assert_eq!(parse(&data, pack, 3).unwrap(), times);
            assert!(parse(&data, pack, usize::MAX).is_err());
            assert!(parse(&data, pack, 4).is_err());
            for i in [0, 7, 11, 15, data.len() - 1] {
                let mut bad = data.clone();
                bad[i] ^= 3;
                assert!(parse(&bad, pack, 3).is_err());
            }
        }
    }
}
