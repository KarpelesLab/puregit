//! POSIX tar with Git's pax comment and 10 KiB blocking.
use super::*;
const BLOCK: usize = 512;
const RECORD: usize = 20 * BLOCK;
const ZERO: [u8; RECORD] = [0; RECORD];

pub(super) struct Tar<'a> {
    writer: &'a mut dyn Write,
    pos: usize,
    time: u64,
    mask: u32,
}

fn octal(dst: &mut [u8], n: u64) -> puregit::Result<()> {
    let width = dst.len() - 1;
    let text = format!("{n:0width$o}");
    if text.len() > width {
        return Err(puregit::Error::Io("tar field overflow".into()));
    }
    dst[..width].copy_from_slice(text.as_bytes());
    dst[width] = 0;
    Ok(())
}

fn pax(out: &mut Vec<u8>, key: &str, value: &[u8]) {
    let base = key.len() + value.len() + 3;
    let mut n = base;
    while base + n.to_string().len() != n {
        n = base + n.to_string().len();
    }
    out.extend(format!("{n} {key}=").bytes());
    out.extend(value);
    out.push(b'\n');
}

impl<'a> Tar<'a> {
    pub(super) fn new(
        writer: &'a mut dyn Write,
        time: u64,
        mask: u32,
        commit: Option<ObjectId>,
    ) -> puregit::Result<Self> {
        let mut tar = Self {
            writer,
            pos: 0,
            time,
            mask,
        };
        if let Some(id) = commit {
            let mut comment = Vec::new();
            pax(&mut comment, "comment", id.to_hex().as_bytes());
            tar.write(b"pax_global_header", b'g', 0o666, &comment, b"")?;
        }
        Ok(tar)
    }
    fn write(
        &mut self,
        name: &[u8],
        kind: u8,
        mode: u32,
        data: &[u8],
        link: &[u8],
    ) -> puregit::Result<()> {
        let mut h = [0; BLOCK];
        let file = if name.len() > 100 {
            let split =
                split_name(name).ok_or_else(|| puregit::Error::Io("tar path too long".into()))?;
            h[345..345 + split].copy_from_slice(&name[..split]);
            &name[split + 1..]
        } else {
            name
        };
        h[..file.len()].copy_from_slice(file);
        octal(&mut h[100..108], mode.into())?;
        octal(&mut h[108..116], 0)?;
        octal(&mut h[116..124], 0)?;
        octal(&mut h[124..136], data.len() as u64)?;
        octal(&mut h[136..148], self.time)?;
        h[148..156].fill(b' ');
        h[156] = kind;
        h[157..157 + link.len()].copy_from_slice(link);
        h[257..265].copy_from_slice(b"ustar\x0000");
        h[265..269].copy_from_slice(b"root");
        h[297..301].copy_from_slice(b"root");
        octal(&mut h[329..337], 0)?;
        octal(&mut h[337..345], 0)?;
        let checksum = h.iter().copied().map(u64::from).sum();
        octal(&mut h[148..156], checksum)?;
        self.writer.write_all(&h)?;
        self.writer.write_all(data)?;
        let padded = data.len().next_multiple_of(BLOCK);
        self.writer.write_all(&ZERO[..padded - data.len()])?;
        self.pos = (self.pos + BLOCK + padded) % RECORD;
        Ok(())
    }
}

fn split_name(name: &[u8]) -> Option<usize> {
    let at = name.len().saturating_sub(101);
    name[at..]
        .iter()
        .position(|&b| b == b'/')
        .map(|n| n + at)
        .filter(|&n| n <= 155 && n + 1 < name.len())
}

impl Output for Tar<'_> {
    fn entry(
        &mut self,
        name: &[u8],
        mode: FileMode,
        id: ObjectId,
        content: &[u8],
    ) -> puregit::Result<()> {
        let (kind, perm, data, link) = match mode {
            FileMode::Gitlink | FileMode::Tree => {
                (b'5', 0o777 & !self.mask, b"".as_slice(), b"".as_slice())
            }
            FileMode::Symlink => (b'2', 0o777, b"".as_slice(), content),
            FileMode::Executable => (b'0', 0o777 & !self.mask, content, b"".as_slice()),
            _ => (b'0', 0o666 & !self.mask, content, b"".as_slice()),
        };
        let mut extra = Vec::new();
        let long;
        let path = if name.len() > 100 && split_name(name).is_none() {
            pax(&mut extra, "path", name);
            long = format!("{id}.data");
            long.as_bytes()
        } else {
            name
        };
        let target;
        let link = if link.len() > 100 {
            pax(&mut extra, "linkpath", link);
            target = format!("{id}.paxheader");
            target.as_bytes()
        } else {
            link
        };
        if !extra.is_empty() {
            self.write(
                format!("{id}.paxheader").as_bytes(),
                b'x',
                0o666,
                &extra,
                b"",
            )?;
        }
        self.write(path, kind, perm, data, link)
    }
    fn finish(self) -> puregit::Result<()> {
        let remaining = RECORD - self.pos;
        self.writer.write_all(&ZERO[..remaining])?;
        if remaining < 2 * BLOCK {
            self.writer.write_all(&ZERO)?;
        }
        Ok(())
    }
}
