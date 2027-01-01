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

    fn encode(mut self, algo: HashAlgo, index: u64, log: bool) -> Result<Vec<u8>> {
        let mut out = b"REFT".to_vec();
        out.push(if algo == HashAlgo::Sha1 { 1 } else { 2 });
        out.extend_from_slice(&[0; 3]); // one unaligned block
        out.extend_from_slice(&index.to_be_bytes());
        out.extend_from_slice(&index.to_be_bytes());
        if algo == HashAlgo::Sha256 {
            out.extend_from_slice(b"s256")
        }
        let mut footer = out.clone();
        footer.extend_from_slice(&[0; 40]);
        footer.extend_from_slice(&crc32(&footer).to_be_bytes());
        for restart in &self.restarts {
            self.records.extend_from_slice(restart)
        }
        let n = u16::try_from(self.restarts.len()).map_err(|_| invalid())?;
        self.records.extend_from_slice(&n.to_be_bytes());
        let len = u24(out.len() + 4 + self.records.len())?;
        out.push(if log { b'g' } else { b'r' });
        out.extend_from_slice(&len);
        if log {
            out.extend_from_slice(&crate::compress::deflate(&self.records)?)
        } else {
            out.append(&mut self.records)
        }
        out.extend(footer);
        Ok(out)
    }
}

fn header(algo: HashAlgo) -> usize {
    if algo == HashAlgo::Sha1 { 24 } else { 28 }
}

pub(in crate::refs) struct Update<'a, V: Vfs> {
    fs: &'a V,
    held: bool,
    new_file: Option<String>,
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
    fn acquire(fs: &'a V) -> Result<Self> {
        take_lock(fs, LOCK, b"", REF_LOCK_TIMEOUT).map_err(|_| locked_by_others(LIST))?;
        Ok(Self {
            fs,
            held: true,
            new_file: None,
        })
    }

    fn stage(&mut self, table: &[u8], index: u64) -> Result<()> {
        let mut list = self.fs.read(LIST)?;
        if !list.is_empty() && !list.ends_with(b"\n") {
            list.push(b'\n')
        }
        let hash = crc32(table);
        // Never replace an immutable file left over from an interrupted
        // writer, even if its index and contents match this transaction.
        for attempt in 0..128u32 {
            let file = format!(
                "0x{index:012x}-0x{index:012x}-{:08x}.ref",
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
        }
        Ok(())
    }

    pub fn prepare(fs: &'a V, algo: HashAlgo, ordered: BTreeMap<&str, &RefEdit>) -> Result<Self> {
        let mut tx = Self::acquire(fs)?;
        let stack = Stack::load(fs, algo, false)?;
        let index = stack.max.checked_add(1).ok_or_else(invalid)?;
        let mut block = Block::default();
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
            block.key(key.as_bytes(), ty, header(algo))?;
            number(&mut block.records, 0);
            match &edit.change {
                RefChange::Set(Reference::Direct(id)) => {
                    block.records.extend_from_slice(id.as_bytes())
                }
                RefChange::Set(Reference::Symbolic(name)) => {
                    string(&mut block.records, name.as_bytes())
                }
                _ => (),
            }
        }
        if block.count > 0 {
            tx.stage(&block.encode(algo, index, false)?, index)?;
        }
        Ok(tx)
    }

    #[cfg(feature = "std")]
    pub fn log(fs: &'a V, algo: HashAlgo, key: &str, line: &[u8]) -> Result<()> {
        if !is_valid_ref_name(key) {
            return Err(invalid());
        }
        let mut tx = Self::acquire(fs)?;
        let index = Stack::load(fs, algo, false)?
            .max
            .checked_add(1)
            .ok_or_else(invalid)?;
        let mut parts = line.splitn(3, |&b| b == b' ');
        let mut block = Block::default();
        let mut log_key = key.as_bytes().to_vec();
        log_key.push(0);
        log_key.extend_from_slice(&(!index).to_be_bytes());
        block.key(&log_key, 1, header(algo))?;
        let out = &mut block.records;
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
        tx.stage(&block.encode(algo, index, true)?, index)?;
        tx.commit()
    }
}
