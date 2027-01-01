//! Seek one name, starting in the newest table. A deletion record stops
//! the search just like a live value. Absent names fall through to older
//! tables, including when the current table holds only reflog entries.
use super::*;
use alloc::borrow::Cow;

pub(in crate::refs) fn lookup(
    fs: &impl Vfs,
    algo: HashAlgo,
    name: &str,
) -> Result<Option<Reference>> {
    with_list(fs, |list| {
        for file in core::str::from_utf8(list)
            .map_err(|_| invalid())?
            .lines()
            .rev()
        {
            let mut source = Source::open(fs, &table_path(file)?)?;
            if let Hit::Value(value) = source.find(algo, name.as_bytes())? {
                return Ok(value);
            }
        }
        Ok(None)
    })
}

/// Decode only the log blocks intersecting the key range for one name.
/// Process stacks oldest first so later tombstones cancel older lines.
pub(in crate::refs) fn log(fs: &impl Vfs, algo: HashAlgo, name: &str) -> Result<Option<Vec<u8>>> {
    with_list(fs, |list| {
        let mut stack = Stack::default();
        for file in core::str::from_utf8(list).map_err(|_| invalid())?.lines() {
            let mut source = Source::open(fs, &table_path(file)?)?;
            source.read_log(algo, name, &mut stack)?;
        }
        if stack.logs.is_empty() {
            return Ok(None);
        }
        Ok(Some(stack.logs.into_values().flatten().collect()))
    })
}

/// For a log-only append the validated tables' high water marks are
/// enough. Avoid materializing every live reference under the writer lock.
#[cfg(feature = "std")]
pub(super) fn max_index(fs: &impl Vfs, algo: HashAlgo) -> Result<u64> {
    with_list(fs, |list| {
        let mut max = 0;
        for file in core::str::from_utf8(list).map_err(|_| invalid())?.lines() {
            let mut source = Source::open(fs, &table_path(file)?)?;
            max = max.max(source.layout(algo)?.max);
        }
        Ok(max)
    })
}

struct Layout {
    header: usize,
    limit: u64,
    alignment: u64,
    min: u64,
    max: u64,
    ref_index: u64,
    log_start: u64,
    log_index: u64,
}

enum Source {
    Memory(Vec<u8>),
    #[cfg(feature = "std")]
    File(std::fs::File, u64),
}

enum Hit {
    Value(Option<Reference>),
    Index(u64),
    Missing,
    Next,
}

impl Source {
    fn open(fs: &impl Vfs, path: &str) -> Result<Self> {
        #[cfg(feature = "std")]
        if let Some(mut file) = fs.open_reftable_file(path)? {
            use std::io::Read;
            let size = file.metadata()?.len();
            if size > 8192 {
                return Ok(Self::File(file, size));
            }
            let mut data = alloc::vec![0;size as usize];
            file.read_exact(&mut data)?;
            return Ok(Self::Memory(data));
        }
        Ok(Self::Memory(fs.read(path)?))
    }

    fn len(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            #[cfg(feature = "std")]
            Self::File(_, size) => *size,
        }
    }

    fn read(&mut self, at: u64, len: usize) -> Result<Cow<'_, [u8]>> {
        let end = at
            .checked_add(len as u64)
            .filter(|&e| e <= self.len())
            .ok_or_else(invalid)?;
        match self {
            Self::Memory(bytes) => Ok(Cow::Borrowed(&bytes[at as usize..end as usize])),
            #[cfg(feature = "std")]
            Self::File(file, _) => {
                use std::io::{Read, Seek, SeekFrom};
                file.seek(SeekFrom::Start(at))?;
                let mut data = alloc::vec![0;len];
                file.read_exact(&mut data)?;
                Ok(Cow::Owned(data))
            }
        }
    }

    fn layout(&mut self, algo: HashAlgo) -> Result<Layout> {
        let first = self.read(0, 28)?;
        let header = header_len(&first, algo)?;
        let mut head = [0; 28];
        head[..header].copy_from_slice(&first[..header]);
        let footer_len = header + 44;
        let limit = self
            .len()
            .checked_sub(footer_len as u64)
            .filter(|&n| n >= header as u64)
            .ok_or_else(invalid)?;
        let footer = self.read(limit, footer_len)?;
        validate_footer(&head[..header], &footer)?;
        Ok(Layout {
            header,
            limit,
            alignment: int(&head[5..8]),
            min: int(&head[8..16]),
            max: int(&head[16..24]),
            ref_index: int(&footer[header..header + 8]),
            log_start: int(&footer[header + 24..header + 32]),
            log_index: int(&footer[header + 32..header + 40]),
        })
    }

    fn inflate_log(&mut self, at: u64, limit: u64, size: usize) -> Result<(Vec<u8>, usize)> {
        if at >= limit {
            return Err(invalid());
        }
        match self {
            Self::Memory(data) => {
                crate::compress::inflate_counted(&data[at as usize..limit as usize], size)
            }
            #[cfg(feature = "std")]
            Self::File(file, _) => {
                use std::io::{BufReader, Read, Seek, SeekFrom};
                file.seek(SeekFrom::Start(at))?;
                crate::compress::inflate_reader(&mut BufReader::new(file.take(limit - at)), size)
            }
        }
    }

    fn read_log(&mut self, algo: HashAlgo, name: &str, stack: &mut Stack) -> Result<()> {
        let Layout {
            header,
            limit,
            log_start,
            log_index,
            ..
        } = self.layout(algo)?;
        let mut pos = if log_index == 0 { log_start } else { log_index };
        let mut searching = log_index != 0;
        let mut depth = 0;
        // Each key is name, NUL, then the inverted update index. The
        // shortest key sorting before all entries for this name is enough.
        let mut needle = name.as_bytes().to_vec();
        needle.push(0);
        loop {
            let prefix = if pos == 0 { header } else { 0 };
            let offset = pos.checked_add(prefix as u64).ok_or_else(invalid)?;
            if offset == limit && !searching {
                return Ok(());
            }
            if pos < log_start || offset > limit || limit - offset < 4 {
                return Err(invalid());
            }
            let info = self.read(offset, 4)?;
            let kind = info[0];
            let length = int(&info[1..]) as usize;
            if kind == b'i' && searching {
                if pos == 0 || length < 4 || length as u64 > limit - pos || depth >= 64 {
                    return Err(invalid());
                }
                let data = self.read(offset + 4, length - 4)?;
                match search(&data, 4, b'i', algo, 0, &needle)? {
                    Hit::Index(child) if child < pos => {
                        pos = child;
                        depth += 1;
                        continue;
                    }
                    Hit::Next => return Ok(()),
                    _ => return Err(invalid()),
                }
            }
            if !searching && (kind == b'i' || (pos == 0 && kind == b'r')) {
                return Ok(());
            }
            if kind != b'g' || (searching && depth == 0) {
                return Err(invalid());
            }
            searching = false;
            // Log lengths are uncompressed. Advance by the exact number
            // of input bytes consumed by the zlib stream, with no padding.
            let size = length.checked_sub(prefix + 4).ok_or_else(invalid)?;
            let (data, used) = self.inflate_log(offset + 4, limit, size)?;
            if data.len() != size || used == 0 {
                return Err(invalid());
            }
            if stack.records(algo, &data, prefix + 4, None, Some(name))? {
                return Ok(());
            }
            pos = offset + 4 + used as u64;
        }
    }

    fn find(&mut self, algo: HashAlgo, needle: &[u8]) -> Result<Hit> {
        let Layout {
            header,
            limit,
            alignment,
            min,
            max,
            ref_index,
            ..
        } = self.layout(algo)?;
        let delta = max - min;
        let mut pos = ref_index;
        let indexed = pos != 0;
        let mut depth = 0;
        loop {
            let prefix = if pos == 0 { header } else { 0 };
            let offset = pos.checked_add(prefix as u64).ok_or_else(invalid)?;
            if !indexed && offset == limit {
                return Ok(Hit::Missing);
            }
            if offset >= limit {
                return Err(invalid());
            }
            let info = self.read(offset, 4)?;
            let kind = info[0];
            match kind {
                b'i' if indexed && pos != 0 => (),
                b'r' if !indexed || depth > 0 => (),
                b'g' | b'o' if !indexed => return Ok(Hit::Missing),
                _ => return Err(invalid()),
            }
            let len = int(&info[1..]);
            if len <= (prefix + 4) as u64
                || len > limit - pos
                || (kind == b'r' && alignment > 0 && len > alignment)
            {
                return Err(invalid());
            }
            let data = self.read(offset + 4, len as usize - prefix - 4)?;
            match search(&data, prefix + 4, kind, algo, delta, needle)? {
                Hit::Index(child) => {
                    // Parents follow their children on disk. Bound the
                    // depth independently of the number of blocks.
                    if child >= pos || depth >= 64 {
                        return Err(invalid());
                    }
                    pos = child;
                    depth += 1;
                }
                Hit::Next if kind == b'r' && !indexed => {
                    let end = pos + len;
                    pos = if alignment > len && end < limit && self.read(end, 1)?[0] == 0 {
                        pos.checked_add(alignment).ok_or_else(invalid)?
                    } else {
                        end
                    };
                }
                Hit::Next => return Ok(Hit::Missing),
                other => return Ok(other),
            }
        }
    }
}

// Find the last restart key <= needle, then decode only the following
// run of prefix-compressed records. In an index, take the first upper
// bound >= needle, which may be the very next restart.
fn search(
    data: &[u8],
    prefix: usize,
    kind: u8,
    algo: HashAlgo,
    max_delta: u64,
    needle: &[u8],
) -> Result<Hit> {
    let n = data.len().checked_sub(2).ok_or_else(invalid)?;
    let count = int(&data[n..]) as usize;
    let end = n.checked_sub(count * 3).ok_or_else(invalid)?;
    let records = &data[..end];
    let restart = |i: usize| -> Result<usize> {
        let at = end + i * 3;
        int(&data[at..at + 3])
            .checked_sub(prefix as u64)
            .filter(|&x| x < end as u64)
            .map(|x| x as usize)
            .ok_or_else(invalid)
    };
    if count == 0 || restart(0)? != 0 {
        return Err(invalid());
    }
    let mut lo = 0;
    let mut hi = count;
    let mut key = Vec::new();
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        let mut entry = &records[restart(mid)?..];
        key.clear();
        decode_key(&mut entry, &mut key)?;
        if key.as_slice() <= needle {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let mut input = &records[restart(lo)?..];
    key.clear();
    while !input.is_empty() {
        let (_, value_type) = decode_key(&mut input, &mut key)?;
        let number = var(&mut input)?;
        if kind == b'i' {
            if value_type != 0 {
                return Err(invalid());
            }
            if key.as_slice() >= needle {
                return Ok(Hit::Index(number));
            }
        } else {
            if number > max_delta {
                return Err(invalid());
            }
            if key.as_slice() > needle {
                return Ok(Hit::Missing);
            }
            let value = ref_value(algo, value_type, &mut input)?;
            if key == needle {
                name(&key)?;
                return Ok(Hit::Value(value));
            }
        }
    }
    Ok(Hit::Next)
}
