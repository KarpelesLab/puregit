//! The link extension. Its two EWAH bitmaps address the original shared
//! index, before any deletions. Replacements inherit names in bitmap order.
use super::*;
use crate::pack::ewah::Ewah;
use core::cmp::Ordering;

fn invalid() -> Error {
    Error::Parse("index: inconsistent split index".into())
}

fn order(a: &IndexEntry, b: &IndexEntry) -> Ordering {
    a.path.cmp(&b.path).then(a.stage.cmp(&b.stage))
}

fn valid_order(entries: &[IndexEntry]) -> bool {
    entries.is_sorted_by(|a, b| {
        a.path < b.path || a.path == b.path && a.stage != 0 && a.stage < b.stage
    })
}

fn bitmap(data: &mut &[u8], limit: usize) -> Result<Vec<usize>> {
    let (bits, len) = Ewah::from_bytes(data)?;
    *data = &data[len..];
    bits.checked_set_bits(limit)
}

fn shared_index(algo: HashAlgo, bytes: &[u8], id: ObjectId) -> Result<Index> {
    if id.is_zero() || id.algo() != algo || !bytes.ends_with(id.as_bytes()) {
        return Err(Error::Parse("index: shared index checksum mismatch".into()));
    }
    let shared = Index::parse(algo, bytes)?;
    if shared.is_sparse() || !valid_order(&shared.entries) {
        return Err(invalid());
    }
    Ok(shared)
}

impl Index {
    /// The base checksum for a split index, or `None` for a standalone index.
    pub fn shared_id(&self) -> Option<ObjectId> {
        self.shared
    }

    /// Read either a standalone index or the combination of a split index
    /// and its shared base. The callback receives the checksum identifying
    /// the requested base. A base must be self-contained and checksummed.
    pub fn parse_with_shared(
        algo: HashAlgo,
        data: &[u8],
        load: impl FnOnce(ObjectId) -> Result<Vec<u8>>,
    ) -> Result<Self> {
        let mut index = Self::parse_raw(algo, data, true)?;
        let Some((_, block)) = extension_blocks(&index.extensions)
            .into_iter()
            .find(|(sig, _)| sig == b"link")
        else {
            return Ok(index);
        };
        let len = algo.raw_len();
        let (raw, mut maps) = block[8..].split_at_checked(len).ok_or_else(invalid)?;
        let id = ObjectId::from_bytes(algo, raw)?;
        if id.is_zero() {
            return Err(invalid());
        }
        let base = shared_index(algo, &load(id)?, id)?;
        let count = base.entries.len();
        let (deleted, replaced) = if maps.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            (bitmap(&mut maps, count)?, bitmap(&mut maps, count)?)
        };
        if !maps.is_empty() || replaced.len() > index.entries.len() {
            return Err(invalid());
        }
        let mut merged =
            Vec::with_capacity(count + index.entries.len() - replaced.len() - deleted.len());
        let mut removed = deleted.into_iter().peekable();
        let mut updates = replaced.into_iter().peekable();
        let mut edits = index.entries.into_iter();
        for (i, original) in base.entries.into_iter().enumerate() {
            let gone = removed.next_if_eq(&i).is_some();
            if updates.next_if_eq(&i).is_some() {
                let mut replacement = edits.next().ok_or_else(invalid)?;
                if gone || !replacement.path.is_empty() {
                    return Err(invalid());
                }
                replacement.path = original.path;
                merged.push(replacement);
            } else if !gone {
                merged.push(original);
            }
        }
        for addition in edits {
            if addition.path.is_empty() {
                return Err(invalid());
            }
            merged.push(addition);
        }
        merged.sort_by(order);
        if !valid_order(&merged) {
            return Err(invalid());
        }
        index.entries = merged;
        index.shared = Some(id);
        // The raw entry block described only the delta. Never preserve
        // its link extension when serializing as a self-contained index.
        index.parsed = None;
        Ok(index)
    }

    /// Encode a delta relative to the given base bytes. Returns `None` if
    /// the proportion of new entries exceeds `max_percent` and a fresh base
    /// should be installed. Pass 100 to reuse the base unconditionally.
    pub fn split_delta(
        &self,
        id: ObjectId,
        bytes: &[u8],
        max_percent: u32,
    ) -> Result<Option<Vec<u8>>> {
        let base = shared_index(self.algo, bytes, id)?;
        if self.is_sparse() || !valid_order(&self.entries) || max_percent > 100 {
            return Err(invalid());
        }
        let (mut deleted, mut replaced) = (Vec::new(), Vec::new());
        let (mut updates, mut added) = (Vec::new(), Vec::new());
        let mut current = self.entries.iter().peekable();
        for (i, old) in base.entries.iter().enumerate() {
            while let Some(new) = current.next_if(|new| order(new, old).is_lt()) {
                added.push(new);
            }
            if let Some(new) = current.next_if(|new| order(new, old).is_eq()) {
                if new != old {
                    replaced.push(i);
                    updates.push(new);
                }
            } else {
                deleted.push(i);
            }
        }
        added.extend(current);
        if max_percent == 0
            || added.len() as u64 * 100 > u64::from(max_percent) * self.entries.len() as u64
        {
            return Ok(None);
        }
        let mut link = id.as_bytes().to_vec();
        for bits in [&deleted, &replaced] {
            let size = bits.last().map_or(0, |n| n + 1);
            link.extend(Ewah::from_set_bits(bits, size).to_bytes());
        }
        updates.extend(added);
        Ok(Some(self.encode(&updates, replaced.len(), Some(&link))))
    }

    /// Encode a primary index whose entries all reside in a new shared
    /// index with the given checksum.
    pub fn shared_link(&self, id: ObjectId) -> Result<Vec<u8>> {
        if id.is_zero() || id.algo() != self.algo || self.is_sparse() {
            return Err(invalid());
        }
        let mut link = id.as_bytes().to_vec();
        let empty = Ewah::from_set_bits(&[], 0).to_bytes();
        link.extend_from_slice(&empty);
        link.extend_from_slice(&empty);
        Ok(self.encode(&[], 0, Some(&link)))
    }
}
