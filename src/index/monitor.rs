//! Git's FSMN v2 extension. A set bit marks a path that must be checked
//! even when the monitor reports no new events.
use super::*;
use crate::pack::ewah::Ewah;

/// The opaque token and dirty entry positions from a v2 fsmonitor snapshot.
#[derive(Debug, PartialEq, Eq)]
pub struct FsMonitor {
    /// Pass this argument to the hook verbatim.
    pub token: Vec<u8>,
    /// Positions in the index at the time the token was obtained.
    pub dirty: Vec<usize>,
}

impl FsMonitor {
    pub(crate) fn decode(data: &[u8], entries: usize) -> Option<Self> {
        let data = data.strip_prefix(&2u32.to_be_bytes())?;
        let end = data.iter().position(|&b| b == 0)?;
        if !(1..=4096).contains(&end) {
            return None;
        }
        let (size, bitmap) = data[end + 1..].split_at_checked(4)?;
        if u32::from_be_bytes(size.try_into().ok()?) as usize != bitmap.len() {
            return None;
        }
        let (bits, used) = Ewah::from_bytes(bitmap).ok()?;
        if used != bitmap.len() {
            return None;
        }
        Some(Self {
            token: data[..end].to_vec(),
            dirty: bits.checked_set_bits(entries).ok()?,
        })
    }

    /// Encode the extension payload for an index of the given length.
    pub fn encode(&self, entries: usize) -> Result<Vec<u8>> {
        if self.token.is_empty()
            || self.token.len() > 4096
            || self.token.contains(&0)
            || self
                .dirty
                .iter()
                .any(|i| *i >= entries || *i >= u32::MAX as usize)
        {
            return Err(Error::Parse("index: invalid fsmonitor data".into()));
        }
        let count = self.dirty.iter().max().map_or(0, |i| i + 1);
        let bitmap = Ewah::from_set_bits(&self.dirty, count).to_bytes();
        let mut data = 2u32.to_be_bytes().to_vec();
        data.extend(&self.token);
        data.push(0);
        data.extend((bitmap.len() as u32).to_be_bytes());
        data.extend(bitmap);
        Ok(data)
    }
}

impl Index {
    /// Read a v2 file monitor snapshot. Unknown or invalid optional data
    /// requires a full scan. Positions refer to the original entry order.
    pub fn fsmonitor(&self) -> Option<FsMonitor> {
        let mut blocks = extension_blocks(&self.extensions)
            .into_iter()
            .filter(|(sig, _)| sig == b"FSMN");
        let (_, block) = blocks.next()?;
        if blocks.next().is_some() {
            return None;
        }
        FsMonitor::decode(&block[8..], self.entries.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_bits_are_bounded_by_the_index() {
        for dirty in [Vec::new(), alloc::vec![0, 2, 64, 511]] {
            let state = FsMonitor {
                token: b"clock:12".to_vec(),
                dirty,
            };
            let bytes = state.encode(512).unwrap();
            assert_eq!(FsMonitor::decode(&bytes, 512).unwrap(), state);
            assert!(FsMonitor::decode(&bytes[..bytes.len() - 1], 512).is_none());
            if !state.dirty.is_empty() {
                assert!(FsMonitor::decode(&bytes, 511).is_none());
                assert!(state.encode(511).is_err());
            }
        }
    }
}
