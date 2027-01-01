//! Append a single immutable table and atomically replace the stack list.
use super::*;

fn number(out: &mut Vec<u8>, mut n: u64) {
    let mut tmp = [0u8; 10];
    let mut pos = 9;
    tmp[pos] = (n & 127) as u8;
    while n >= 128 {
        n = (n >> 7) - 1;
        pos -= 1;
        tmp[pos] = 128 | (n & 127) as u8;
    }
    out.extend_from_slice(&tmp[pos..]);
}

fn string(out: &mut Vec<u8>, data: &[u8]) {
    number(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn u24(n: usize) -> Result<[u8; 3]> {
    if n > 0xff_ffff {
        return Err(Error::Reference("reftable block too large".into()));
    }
    Ok([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

#[derive(Default)]
struct Block {
    records: Vec<u8>,
    restarts: Vec<[u8; 3]>,
    previous: Vec<u8>,
    count: usize,
}

impl Block {
    fn key(&mut self, key: &[u8], kind: u8, header: usize) -> Result<()> {
        let same = if self.count.is_multiple_of(16) {
            0
        } else {
            self.previous
                .iter()
                .zip(key)
                .take_while(|(a, b)| a == b)
                .count()
        };
        if same == 0 {
            self.restarts.push(u24(header + 4 + self.records.len())?)
        }
        number(&mut self.records, same as u64);
        number(
            &mut self.records,
            ((key.len() - same) as u64) << 3 | kind as u64,
        );
        self.records.extend_from_slice(&key[same..]);
        self.previous.clear();
        self.previous.extend_from_slice(key);
        self.count += 1;
        Ok(())
    }

    fn append(mut self, out: &mut Vec<u8>, prefix: usize, kind: u8) -> Result<()> {
        for restart in &self.restarts {
            self.records.extend_from_slice(restart)
        }
        let n = u16::try_from(self.restarts.len()).map_err(|_| invalid())?;
        self.records.extend_from_slice(&n.to_be_bytes());
        let len = u24(prefix + 4 + self.records.len())?;
        out.push(kind);
        out.extend_from_slice(&len);
        if kind == b'g' {
            out.extend_from_slice(&crate::compress::deflate(&self.records)?)
        } else {
            out.append(&mut self.records)
        }
        Ok(())
    }
}

// Unaligned sections have no padding. Put an index after each section
// with multiple blocks. Index entries contain the final key and the
// absolute offset of a block, including the file header for block zero.
const TARGET: usize = 4096;

#[derive(Default)]
struct Section {
    blocks: Vec<Block>,
}

impl Section {
    fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    fn add(
        &mut self,
        key: &[u8],
        kind: u8,
        value: &[u8],
        prefix: usize,
        index: bool,
    ) -> Result<()> {
        // Reserve worst-case varints and an unshared key. An individual
        // long record may exceed TARGET. Group at least two index entries
        // so that even very long names make progress toward a single root.
        if self.blocks.last().is_none_or(|b| {
            (!index || b.count >= 2)
                && b.records.len() + b.restarts.len() * 3 + key.len() + value.len() + 29 + prefix
                    > TARGET
        }) {
            self.blocks.push(Block::default());
        }
        let h = if self.blocks.len() == 1 { prefix } else { 0 };
        let block = self.blocks.last_mut().ok_or_else(invalid)?;
        block.key(key, kind, h)?;
        block.records.extend_from_slice(value);
        Ok(())
    }

    fn write(mut self, out: &mut Vec<u8>, mut prefix: usize, mut kind: u8) -> Result<u64> {
        let mut root = 0;
        while !self.is_empty() {
            let multiple = self.blocks.len() > 1;
            let mut index = Section::default();
            let mut position = Vec::new();
            for block in self.blocks {
                if multiple {
                    position.clear();
                    number(&mut position, (out.len() - prefix) as u64);
                    index.add(&block.previous, 0, &position, 0, true)?;
                }
                block.append(out, prefix, kind)?;
                prefix = 0;
            }
            if !multiple {
                break;
            }
            root = out.len() as u64;
            self = index;
            kind = b'i';
        }
        Ok(root)
    }
}

fn encode(algo: HashAlgo, min: u64, max: u64, refs: Section, logs: Section) -> Result<Vec<u8>> {
    let mut out = b"REFT".to_vec();
    out.push(if algo == HashAlgo::Sha1 { 1 } else { 2 });
    out.extend_from_slice(&[0; 3]);
    out.extend_from_slice(&min.to_be_bytes());
    out.extend_from_slice(&max.to_be_bytes());
    if algo == HashAlgo::Sha256 {
        out.extend_from_slice(b"s256")
    }
    let mut footer = out.clone();
    let h = out.len();
    let ref_index = refs.write(&mut out, h, b'r')?;
    let prefix = if h == out.len() { h } else { 0 };
    let pos = if prefix == 0 && !logs.is_empty() {
        out.len() as u64
    } else {
        0
    };
    let log_index = logs.write(&mut out, prefix, b'g')?;
    footer.extend_from_slice(&ref_index.to_be_bytes());
    footer.extend_from_slice(&[0; 16]);
    footer.extend_from_slice(&pos.to_be_bytes());
    footer.extend_from_slice(&log_index.to_be_bytes());
    footer.extend_from_slice(&crc32(&footer).to_be_bytes());
    out.extend(footer);
    Ok(out)
}

fn header(algo: HashAlgo) -> usize {
    if algo == HashAlgo::Sha1 { 24 } else { 28 }
}

pub(in crate::refs) struct Update<'a, V: Vfs> {
    fs: Root<'a, V>,
    held: bool,
    new_file: Option<String>,
    retire: Vec<String>,
}

impl<V: Vfs> Drop for Update<'_, V> {
    fn drop(&mut self) {
        if self.held {
            if let Some(file) = self.new_file.take() {
                let _ = self.fs.remove_file(&file);
            }
            let _ = self.fs.remove_file(LOCK);
        }
    }
}

impl<'a, V: Vfs> Update<'a, V> {
    fn acquire(fs: Root<'a, V>) -> Result<Self> {
        take_lock(&*fs, LOCK, b"", REF_LOCK_TIMEOUT).map_err(|_| locked_by_others(LIST))?;
        Ok(Self {
            fs,
            held: true,
            new_file: None,
            retire: Vec::new(),
        })
    }

    // Compact the newest similarly sized tables while the writer holds
    // tables.list.lock. A large base stays put until the accumulated
    // updates are large enough to justify rewriting it.
    fn stage(&mut self, algo: HashAlgo, table: &[u8]) -> Result<()> {
        let list = self.fs.read(LIST)?;
        let files = core::str::from_utf8(&list).map_err(|_| invalid())?;
        if files.lines().count() >= 7 {
            let mut size = table.len() as u64;
            let mut start = files.len();
            for line in files.split_inclusive('\n').rev() {
                let path = table_path(line.trim_end_matches(['\r', '\n']))?;
                let len = table_size(&*self.fs, &path)?;
                if len > size.saturating_mul(2) {
                    break;
                }
                size = size.saturating_add(len);
                start -= line.len();
                self.retire.push(path);
            }
            if !self.retire.is_empty() {
                let (merged, _) =
                    merge_tables(&*self.fs, algo, &list[start..], Some(table), start > 0)?;
                return self.publish(&merged, list[..start].to_vec());
            }
        }
        self.publish(table, list)
    }

    fn publish(&mut self, table: &[u8], mut list: Vec<u8>) -> Result<()> {
        let min = int(&table[8..16]);
        let index = int(&table[16..24]);
        if !list.is_empty() && !list.ends_with(b"\n") {
            list.push(b'\n')
        }
        let hash = crc32(table);
        // Never replace an immutable file left over from an interrupted
        // writer, even if its index and contents match this transaction.
        for attempt in 0..128u32 {
            let file = format!(
                "0x{min:012x}-0x{index:012x}-{:08x}.ref",
                hash.wrapping_add(attempt)
            );
            let path = format!("reftable/{file}");
            match self.fs.create_new(&path, table) {
                Ok(()) => {
                    self.new_file = Some(path);
                    list.extend_from_slice(file.as_bytes());
                    list.push(b'\n');
                    return self.fs.write(LOCK, &list);
                }
                Err(_) if self.fs.exists(&path) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(Error::Reference("could not allocate table name".into()))
    }

    pub fn commit(mut self) -> Result<()> {
        if self.new_file.is_some() {
            self.fs.rename(LOCK, LIST)?;
            self.held = false;
            // Retire only after publishing the new list. Readers holding
            // the old list retry if an old path disappears in the meantime.
            for path in &self.retire {
                let _ = self.fs.remove_file(path);
            }
        }
        Ok(())
    }

    pub fn compact(fs: &'a V, algo: HashAlgo) -> Result<usize> {
        let mut tx = Self::acquire(Root::Here(fs))?;
        let list = fs.read(LIST)?;
        let files = core::str::from_utf8(&list).map_err(|_| invalid())?;
        if files.lines().count() < 2 {
            return Ok(0);
        }
        let (table, count) = merge_tables(fs, algo, &list, None, false)?;
        tx.retire = files.lines().map(table_path).collect::<Result<_>>()?;
        tx.publish(&table, Vec::new())?;
        tx.commit()?;
        Ok(count)
    }

    pub fn prepare(
        fs: Root<'a, V>,
        algo: HashAlgo,
        ordered: BTreeMap<&str, &RefEdit>,
    ) -> Result<Self> {
        let mut tx = Self::acquire(fs)?;
        let stack = Stack::load(&*tx.fs, algo, false)?;
        let index = stack.max.checked_add(1).ok_or_else(invalid)?;
        let mut block = Section::default();
        let mut names: alloc::collections::BTreeSet<_> =
            stack.refs.keys().map(String::as_str).collect();
        for (key, edit) in &ordered {
            let old = stack.refs.get(*key);
            let ok = match &edit.expected {
                Expected::Any => true,
                Expected::Missing => old.is_none(),
                Expected::Value(v) => old == Some(v),
            };
            if !ok {
                return Err(Error::Reference(format!(
                    "cannot lock ref {key:?}: unexpected value"
                )));
            }
            match &edit.change {
                RefChange::Delete => {
                    names.remove(key);
                }
                RefChange::Set(_) => {
                    names.insert(key);
                }
                RefChange::Verify => (),
            }
        }
        let mut value = Vec::new();
        for (key, edit) in ordered {
            let ty = match &edit.change {
                RefChange::Set(Reference::Direct(id)) if id.algo() == algo && !id.is_zero() => 1,
                RefChange::Set(Reference::Symbolic(target))
                    if target.starts_with("refs/") && is_valid_ref_name(target) =>
                {
                    3
                }
                RefChange::Set(_) => return Err(invalid()),
                RefChange::Delete if stack.refs.contains_key(key) => 0,
                _ => continue,
            };
            if ty != 0 {
                let prefix = format!("{key}/");
                if key
                    .match_indices('/')
                    .any(|(n, _)| names.contains(&key[..n]))
                    || names
                        .range(prefix.as_str()..)
                        .next()
                        .is_some_and(|s| s.starts_with(&prefix))
                {
                    return Err(Error::Reference(format!("conflicting ref name {key:?}")));
                }
            }
            value.clear();
            number(&mut value, 0);
            match &edit.change {
                RefChange::Set(Reference::Direct(id)) => value.extend_from_slice(id.as_bytes()),
                RefChange::Set(Reference::Symbolic(name)) => string(&mut value, name.as_bytes()),
                _ => (),
            }
            block.add(key.as_bytes(), ty, &value, header(algo), false)?;
        }
        if !block.is_empty() {
            tx.stage(
                algo,
                &encode(algo, index, index, block, Section::default())?,
            )?;
        }
        Ok(tx)
    }

    #[cfg(feature = "std")]
    pub fn log(fs: &'a V, algo: HashAlgo, key: &str, line: &[u8]) -> Result<()> {
        if !is_valid_ref_name(key) {
            return Err(invalid());
        }
        let mut tx = Self::acquire(Root::Here(fs))?;
        let index = Stack::load(fs, algo, false)?
            .max
            .checked_add(1)
            .ok_or_else(invalid)?;
        let mut block = Section::default();
        block.log_entry(algo, key, index, Some(line), header(algo))?;
        tx.stage(
            algo,
            &encode(algo, index, index, Section::default(), block)?,
        )?;
        tx.commit()
    }

    /// Compare the old log under the same lock as the ref update. A removed
    /// record gets a tombstone with its original key. Updated records keep
    /// their transaction numbers, including when relinking stash entries.
    #[cfg(feature = "std")]
    pub fn edit_log(
        fs: &'a V,
        algo: HashAlgo,
        key: &str,
        expected: &[u8],
        entries: &[Option<&[u8]>],
        tip: Option<(ObjectId, Option<ObjectId>)>,
    ) -> Result<()> {
        if !is_valid_ref_name(key) {
            return Err(invalid());
        }
        let mut tx = Self::acquire(Root::Here(fs))?;
        let stack = Stack::load(fs, algo, true)?;
        let index = stack.max.checked_add(1).ok_or_else(invalid)?;
        let previous: Vec<_> = stack
            .logs
            .iter()
            .filter(|((name, _), _)| name == key)
            .collect();
        if !previous
            .iter()
            .flat_map(|(_, line)| line.iter())
            .eq(expected.iter())
            || !(previous.len()..=previous.len() + 1).contains(&entries.len())
        {
            return Err(Error::Reference("reflog changed during update".into()));
        }
        let mut refs = Section::default();
        if let Some((old, new)) = tip {
            let current = stack.refs.get(key);
            if !(old.is_zero() && current.is_none() || current == Some(&Reference::Direct(old))) {
                return Err(Error::Reference("ref changed during reflog update".into()));
            }
            let mut value = Vec::new();
            number(&mut value, 0);
            if let Some(next) = new {
                if next.algo() != algo || next.is_zero() {
                    return Err(invalid());
                }
                value.extend_from_slice(next.as_bytes());
            }
            refs.add(
                key.as_bytes(),
                u8::from(new.is_some()),
                &value,
                header(algo),
                false,
            )?;
        }
        let mut logs = Section::default();
        let h = if tip.is_some() { 0 } else { header(algo) };
        for (i, line) in entries.iter().enumerate().rev() {
            let sequence = if let Some(((_, sequence), before)) = previous.get(i) {
                if *line == Some(before.as_slice()) {
                    continue;
                }
                *sequence
            } else {
                index
            };
            logs.log_entry(algo, key, sequence, *line, h)?;
        }
        if !refs.is_empty() || !logs.is_empty() {
            tx.stage(algo, &encode(algo, index, index, refs, logs)?)?;
        }
        tx.commit()
    }
}

#[cfg(feature = "std")]
impl Section {
    fn log_entry(
        &mut self,
        algo: HashAlgo,
        key: &str,
        index: u64,
        line: Option<&[u8]>,
        prefix: usize,
    ) -> Result<()> {
        let mut log_key = key.as_bytes().to_vec();
        log_key.push(0);
        log_key.extend_from_slice(&(!index).to_be_bytes());
        let Some(line) = line else {
            return self.add(&log_key, 0, &[], prefix, false);
        };
        let mut parts = line.splitn(3, |&b| b == b' ');
        let out = &mut Vec::new();
        for _ in 0..2 {
            let hex =
                core::str::from_utf8(parts.next().ok_or_else(invalid)?).map_err(|_| invalid())?;
            out.extend_from_slice(ObjectId::from_hex(algo, hex)?.as_bytes());
        }
        let rest = parts.next().ok_or_else(invalid)?;
        let mut fields = rest.splitn(2, |&b| b == b'\t');
        let sig =
            crate::object::Signature::parse(fields.next().ok_or_else(invalid)?.trim_ascii_end())?;
        string(out, &sig.name);
        string(out, &sig.email);
        number(out, u64::try_from(sig.time).map_err(|_| invalid())?);
        let zone = core::str::from_utf8(&sig.tz)
            .map_err(|_| invalid())?
            .parse::<i16>()
            .map_err(|_| invalid())?;
        let minutes = (zone / 100) * 60 + zone % 100;
        out.extend_from_slice(&minutes.to_be_bytes());
        string(out, fields.next().unwrap_or_default());
        self.add(&log_key, 1, out, prefix, false)
    }
}

fn table_size(fs: &impl Vfs, path: &str) -> Result<u64> {
    #[cfg(feature = "std")]
    if let Some(file) = fs.open_reftable_file(path)? {
        return Ok(file.metadata()?.len());
    }
    Ok(fs.read(path)?.len() as u64)
}

fn merge_tables(
    fs: &impl Vfs,
    algo: HashAlgo,
    list: &[u8],
    extra: Option<&[u8]>,
    keep_deletes: bool,
) -> Result<(Vec<u8>, usize)> {
    let mut stack = Stack {
        raw: Some(Records {
            keep_deletes,
            ..Records::default()
        }),
        ..Stack::default()
    };
    stack.apply(fs, algo, true, list)?;
    if let Some(table) = extra {
        stack.read(algo, true, table)?;
    }
    let raw = stack.raw.take().ok_or_else(invalid)?;
    let min = raw.min.ok_or_else(invalid)?;
    let mut refs = Section::default();
    let mut value = Vec::new();
    for (key, (index, kind, data)) in &raw.refs {
        value.clear();
        number(&mut value, index - min);
        value.extend_from_slice(data);
        refs.add(key.as_bytes(), *kind, &value, header(algo), false)?;
    }
    let mut logs = Section::default();
    let h = if refs.is_empty() { header(algo) } else { 0 };
    for (key, data) in &raw.logs {
        logs.add(key, u8::from(!data.is_empty()), data, h, false)?;
    }
    let table = encode(algo, min, stack.max, refs, logs)?;
    let mut check = Stack {
        raw: Some(Records {
            keep_deletes,
            ..Records::default()
        }),
        ..Stack::default()
    };
    check.read(algo, true, &table)?;
    if check.raw.as_ref() != Some(&raw) || check.max != stack.max {
        return Err(Error::Reference(
            "compaction changed reftable records".into(),
        ));
    }
    Ok((table, raw.refs.len()))
}

/// Encode a migration in one pass. Sharing an update index across
/// different logs is fine, but entries within each log must be ordered.
#[cfg(feature = "std")]
pub(in crate::refs) fn snapshot(
    algo: HashAlgo,
    values: &BTreeMap<String, Reference>,
    history: &BTreeMap<String, Vec<u8>>,
    peeled: &BTreeMap<ObjectId, Option<ObjectId>>,
) -> Result<Vec<u8>> {
    let mut refs = Section::default();
    let mut logs = Section::default();
    let mut value = Vec::new();
    let mut max = 1;
    for (name, reference) in values {
        value.clear();
        number(&mut value, 0);
        let kind = match reference {
            Reference::Direct(id) => {
                value.extend_from_slice(id.as_bytes());
                if let Some(Some(target)) = peeled.get(id) {
                    value.extend_from_slice(target.as_bytes());
                    2
                } else {
                    1
                }
            }
            Reference::Symbolic(target) => {
                string(&mut value, target.as_bytes());
                3
            }
        };
        refs.add(name.as_bytes(), kind, &value, header(algo), false)?;
    }
    for (name, data) in history {
        let mut end = data.len();
        let mut index = data.iter().filter(|&&b| b == b'\n').count() as u64;
        max = max.max(index);
        while end != 0 {
            let start = data[..end - 1]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |i| i + 1);
            logs.log_entry(algo, name, index, Some(&data[start..end]), 0)?;
            end = start;
            index = index.checked_sub(1).ok_or_else(invalid)?;
        }
    }
    encode(algo, 1, max, refs, logs)
}
