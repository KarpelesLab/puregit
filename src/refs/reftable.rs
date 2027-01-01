//! Git reftable v1 and v2. Read a stack oldest first, applying deletion
//! records as well as ordinary updates. The optional lookup indexes are
//! skipped during a sequential scan.
use super::*;

const LIST: &str = "reftable/tables.list";
const LOCK: &str = "reftable/tables.list.lock";

#[derive(Default)]
pub(super) struct Stack {
    pub refs: BTreeMap<String, Reference>,
    pub logs: BTreeMap<(String, u64), Vec<u8>>,
    max: u64,
    // Only retain exact record bytes while compacting. Preserve tag
    // peel results, update indexes and arbitrary reflog message bytes.
    raw: Option<Records>,
}

#[derive(Default, PartialEq, Eq)]
struct Records {
    // A suffix still needs to hide records in earlier tables. For logs,
    // an empty payload denotes a tombstone (live payloads start with IDs).
    keep_deletes: bool,
    min: Option<u64>,
    refs: BTreeMap<String, (u64, u8, Vec<u8>)>,
    logs: BTreeMap<Vec<u8>, Vec<u8>>,
}

fn invalid() -> Error {
    Error::Reference("invalid reftable".into())
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = compcol::checksum::Crc32::new();
    crc.update(data);
    crc.finalize()
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (v, tail) = input.split_at_checked(n).ok_or_else(invalid)?;
    *input = tail;
    Ok(v)
}

fn int(input: &[u8]) -> u64 {
    input.iter().fold(0, |n, &b| (n << 8) | u64::from(b))
}

fn var(input: &mut &[u8]) -> Result<u64> {
    let mut n = 0u64;
    loop {
        let b = take(input, 1)?[0];
        n = n.checked_mul(128).ok_or_else(invalid)? | u64::from(b & 127);
        if b & 128 == 0 {
            return Ok(n);
        }
        n = n.checked_add(1).ok_or_else(invalid)?;
    }
}

fn bytes<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = usize::try_from(var(input)?).map_err(|_| invalid())?;
    take(input, len)
}

fn name(data: &[u8]) -> Result<String> {
    let text = core::str::from_utf8(data).map_err(|_| invalid())?;
    if !is_valid_ref_name(text) {
        return Err(invalid());
    }
    Ok(text.into())
}

fn id(algo: HashAlgo, input: &mut &[u8]) -> Result<ObjectId> {
    ObjectId::from_bytes(algo, take(input, algo.raw_len())?)
}

fn with_list<T>(fs: &impl Vfs, mut read: impl FnMut(&[u8]) -> Result<T>) -> Result<T> {
    // A concurrent compaction may retire a file between reading the list
    // and opening it. Retry only when the list actually changed.
    let mut list = fs.read(LIST)?;
    for _ in 0..4 {
        let error = match read(&list) {
            Ok(result) => return Ok(result),
            Err(e) => e,
        };
        let next = fs.read(LIST)?;
        if list == next {
            return Err(error);
        }
        list = next;
    }
    Err(Error::Reference("reftable stack changed repeatedly".into()))
}

fn table_path(file: &str) -> Result<String> {
    if !(file.ends_with(".ref") || file.ends_with(".log"))
        || file.starts_with('.')
        || !file
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
    {
        return Err(invalid());
    }
    Ok(format!("reftable/{file}"))
}

fn header_len(data: &[u8], algo: HashAlgo) -> Result<usize> {
    match data.get(..5) {
        Some(b"REFT\x01") if algo == HashAlgo::Sha1 => Ok(24),
        Some(b"REFT\x02")
            if data.get(24..28)
                == Some(match algo {
                    HashAlgo::Sha1 => b"sha1",
                    HashAlgo::Sha256 => b"s256",
                }) =>
        {
            Ok(28)
        }
        _ => Err(invalid()),
    }
}

fn validate_footer(header: &[u8], footer: &[u8]) -> Result<()> {
    let n = header.len();
    if footer.len() != n + 44
        || header != &footer[..n]
        || u64::from(crc32(&footer[..n + 40])) != int(&footer[n + 40..])
        || int(&header[8..16]) > int(&header[16..24])
    {
        return Err(invalid());
    }
    Ok(())
}

fn decode_key(input: &mut &[u8], key: &mut Vec<u8>) -> Result<(usize, u64)> {
    let common = usize::try_from(var(input)?).map_err(|_| invalid())?;
    let packed = var(input)?;
    let len = usize::try_from(packed >> 3).map_err(|_| invalid())?;
    if common > key.len() || common.checked_add(len).is_none_or(|n| n > 1 << 20) {
        return Err(invalid());
    }
    key.truncate(common);
    key.extend_from_slice(take(input, len)?);
    Ok((common, packed & 7))
}

fn ref_value(algo: HashAlgo, kind: u64, input: &mut &[u8]) -> Result<Option<Reference>> {
    match kind {
        0 => Ok(None),
        1 | 2 => {
            let value = id(algo, input)?;
            if kind == 2 {
                id(algo, input)?;
            }
            Ok(Some(Reference::Direct(value)))
        }
        3 => Ok(Some(Reference::Symbolic(name(bytes(input)?)?))),
        _ => Err(invalid()),
    }
}

impl Stack {
    pub fn load(fs: &impl Vfs, algo: HashAlgo, logs: bool) -> Result<Self> {
        with_list(fs, |list| {
            let mut stack = Self::default();
            stack.apply(fs, algo, logs, list)?;
            Ok(stack)
        })
    }

    fn apply(&mut self, fs: &impl Vfs, algo: HashAlgo, logs: bool, list: &[u8]) -> Result<()> {
        for file in core::str::from_utf8(list).map_err(|_| invalid())?.lines() {
            self.read(algo, logs, &fs.read(&table_path(file)?)?)?;
        }
        Ok(())
    }

    fn read(&mut self, algo: HashAlgo, logs: bool, data: &[u8]) -> Result<()> {
        let header = header_len(data, algo)?;
        if data.len() < header * 2 + 44 {
            return Err(invalid());
        }
        let (body, footer) = data.split_at(data.len() - header - 44);
        validate_footer(&body[..header], footer)?;
        let block = int(&body[5..8]) as usize;
        let min = int(&body[8..16]);
        let max = int(&body[16..24]);
        self.max = self.max.max(max);
        if let Some(raw) = &mut self.raw {
            raw.min = Some(raw.min.map_or(min, |v| v.min(min)));
        }
        if !matches!(body.get(header), None | Some(b'r' | b'g')) {
            return Err(invalid());
        }
        let mut offset = header;
        let mut start = 0;
        while body.get(offset) == Some(&b'r') {
            let len = int(body.get(offset + 1..offset + 4).ok_or_else(invalid)?) as usize;
            let end = start + len;
            if block != 0 && len > block {
                return Err(invalid());
            }
            self.records(
                algo,
                body.get(offset + 4..end).ok_or_else(invalid)?,
                offset + 4 - start,
                Some((min, max)),
                None,
            )?;
            offset = if block > len && body.get(end) == Some(&0) {
                start + block
            } else {
                end
            };
            start = offset;
        }
        // Never compact a stack if the stream of reference records
        // ended before a recognizable section boundary.
        if !matches!(body.get(offset), None | Some(b'i' | b'o' | b'g')) || offset > body.len() {
            return Err(invalid());
        }
        if !logs {
            return Ok(());
        }
        let pos = usize::try_from(int(&footer[header + 24..header + 32])).map_err(|_| invalid())?;
        let first = if pos == 0 { header } else { pos };
        let mut input = body.get(first..).ok_or_else(invalid)?;
        if pos == 0 && offset > header && body.get(offset) == Some(&b'g') {
            return Err(invalid());
        }
        if pos != 0 && input.first() != Some(&b'g') {
            return Err(invalid());
        }
        if pos == 0 && body.get(header) != Some(&b'g') {
            return Ok(());
        }
        let mut prefix = if pos == 0 { header } else { 0 };
        while input.first() == Some(&b'g') {
            let len = int(&take(&mut input, 4)?[1..]) as usize;
            let size = len.checked_sub(4 + prefix).ok_or_else(invalid)?;
            let (data, used) = crate::compress::inflate_counted(input, size)?;
            if data.len() != size || used == 0 {
                return Err(invalid());
            }
            self.records(algo, &data, 4 + prefix, None, None)?;
            take(&mut input, used)?;
            prefix = 0;
        }
        if !matches!(input.first(), None | Some(b'i')) {
            return Err(invalid());
        }
        Ok(())
    }

    fn records(
        &mut self,
        algo: HashAlgo,
        data: &[u8],
        prefix: usize,
        range: Option<(u64, u64)>,
        only_log: Option<&str>,
    ) -> Result<bool> {
        let n = data.len().checked_sub(2).ok_or_else(invalid)?;
        let count = int(&data[n..]) as usize;
        let end = n.checked_sub(count * 3).ok_or_else(invalid)?;
        let mut restarts = data[end..n]
            .as_chunks::<3>()
            .0
            .iter()
            .map(|v| int(v) as usize)
            .peekable();
        if restarts.peek() != Some(&prefix) {
            return Err(invalid());
        }
        let mut input = &data[..end];
        let mut key = Vec::new();
        while !input.is_empty() {
            let at = prefix + end - input.len();
            let (common, kind) = decode_key(&mut input, &mut key)?;
            if restarts.peek() == Some(&at) {
                if common != 0 {
                    return Err(invalid());
                }
                restarts.next();
            }
            if let Some((min, max)) = range {
                let key = name(&key)?;
                let delta = var(&mut input)?;
                if delta > max - min {
                    return Err(invalid());
                }
                let start = input;
                let Some(value) = ref_value(algo, kind, &mut input)? else {
                    self.refs.remove(&key);
                    if let Some(raw) = &mut self.raw {
                        if raw.keep_deletes {
                            raw.refs.insert(key, (min + delta, 0, Vec::new()));
                        } else {
                            raw.refs.remove(&key);
                        }
                    }
                    continue;
                };
                if let Some(raw) = &mut self.raw {
                    raw.refs.insert(
                        key.clone(),
                        (
                            min + delta,
                            kind as u8,
                            start[..start.len() - input.len()].to_vec(),
                        ),
                    );
                }
                self.refs.insert(key, value);
            } else {
                let at = key.len().checked_sub(9).ok_or_else(invalid)?;
                if key[at] != 0 {
                    return Err(invalid());
                }
                if only_log.is_some_and(|target| &key[..at] > target.as_bytes()) {
                    return Ok(true);
                }
                let binary_key = &key;
                let key = (name(&key[..at])?, !int(&key[at + 1..]));
                match kind {
                    0 => {
                        self.logs.remove(&key);
                        if let Some(raw) = &mut self.raw {
                            if raw.keep_deletes {
                                raw.logs.insert(binary_key.clone(), Vec::new());
                            } else {
                                raw.logs.remove(binary_key);
                            }
                        }
                    }
                    1 => {
                        let start = input;
                        let old = id(algo, &mut input)?;
                        let new = id(algo, &mut input)?;
                        let who = bytes(&mut input)?;
                        let email = bytes(&mut input)?;
                        let time = var(&mut input)?;
                        let tz = int(take(&mut input, 2)?) as i16;
                        let msg = bytes(&mut input)?;
                        if only_log.is_some_and(|target| key.0 != target) {
                            continue;
                        }
                        if let Some(raw) = &mut self.raw {
                            raw.logs.insert(
                                binary_key.clone(),
                                start[..start.len() - input.len()].to_vec(),
                            );
                            continue;
                        }
                        let mut line = format!("{old} {new} ").into_bytes();
                        line.extend_from_slice(who);
                        line.extend_from_slice(b" <");
                        line.extend_from_slice(email);
                        let abs = tz.unsigned_abs();
                        let sign = if tz < 0 { '-' } else { '+' };
                        line.extend_from_slice(
                            format!("> {time} {sign}{:02}{:02}", abs / 60, abs % 60).as_bytes(),
                        );
                        if !msg.is_empty() {
                            line.push(b'\t');
                            line.extend_from_slice(msg.strip_suffix(b"\n").unwrap_or(msg));
                        }
                        line.push(b'\n');
                        self.logs.insert(key, line);
                    }
                    _ => return Err(invalid()),
                }
            }
        }
        if restarts.next().is_some() {
            return Err(invalid());
        }
        Ok(false)
    }

    pub fn resolved(&self) -> BTreeMap<String, ObjectId> {
        let mut out = BTreeMap::new();
        for (name, mut value) in &self.refs {
            if !name.starts_with("refs/") {
                continue;
            }
            for _ in 0..MAX_SYMREF_DEPTH {
                match value {
                    Reference::Direct(id) => {
                        out.insert(name.clone(), *id);
                        break;
                    }
                    Reference::Symbolic(target) => {
                        let Some(next) = self.refs.get(target) else {
                            break;
                        };
                        value = next;
                    }
                }
            }
        }
        out
    }
}

mod lookup;
pub(super) use lookup::{log, lookup};
mod worktree;
use worktree::Root;
mod write;
pub(super) use write::Update;
#[cfg(feature = "std")]
pub(super) use write::snapshot;
