//! ZIP local records are written immediately. Only directory metadata
//! and the current blob's compressed data are retained.
use super::*;
use compcol::deflate::{Encoder, EncoderConfig};
use compcol::io::EncoderWriter;

pub(super) struct Zip<'a> {
    out: &'a mut dyn Write,
    central: Vec<u8>,
    position: u64,
    count: u64,
    comment: String,
    time: u32,
    dos: u32,
    level: u8,
}

fn u16le(out: &mut Vec<u8>, value: u16) {
    out.extend(value.to_le_bytes());
}
fn u32le(out: &mut Vec<u8>, value: u32) {
    out.extend(value.to_le_bytes());
}

impl<'a> Zip<'a> {
    pub(super) fn new(out: &'a mut dyn Write, time: u64, level: u8, id: Option<ObjectId>) -> Self {
        let zone = puregit::repository::identity::parse_git_date(&format!("@{time}"))
            .map(|(_, z)| z)
            .unwrap_or_default();
        let (y, m, d, h, min, s, _) = local_fields(time.min(u64::from(u32::MAX)) as i64, &zone);
        let dos = ((y.clamp(1980, 2107) as u32 - 1980) << 25)
            | (m << 21)
            | (d << 16)
            | (h << 11)
            | (min << 5)
            | (s / 2);
        Self {
            out,
            central: Vec::new(),
            position: 0,
            count: 0,
            comment: id.map(|i| i.to_hex()).unwrap_or_default(),
            time: time as u32,
            dos,
            level,
        }
    }
}

impl Output for Zip<'_> {
    fn entry(
        &mut self,
        name: &[u8],
        mode: FileMode,
        _id: ObjectId,
        content: &[u8],
    ) -> puregit::Result<()> {
        let invalid = || puregit::Error::Io("entry exceeds ZIP size limit".into());
        let len = u16::try_from(name.len()).map_err(|_| invalid())?;
        let mut crc = compcol::checksum::Crc32::new();
        crc.update(content);
        let crc = crc.finalize();
        let regular = matches!(mode, FileMode::Regular | FileMode::Executable);
        let compressed = if self.level > 0 && regular && !content.is_empty() {
            let mut enc = EncoderWriter::new(
                Vec::new(),
                Encoder::with_config(EncoderConfig::default().with_level(self.level)),
            );
            enc.write_all(content)?;
            Some(enc.finish()?).filter(|bytes| bytes.len() < content.len())
        } else {
            None
        };
        let method = if compressed.is_some() { 8 } else { 0 };
        let bytes = compressed.as_deref().unwrap_or(content);
        let flags = if !name.is_ascii() && std::str::from_utf8(name).is_ok() {
            0x800
        } else {
            0
        };
        let (creator, external) = match mode {
            FileMode::Executable => (0x317, 0o100755 << 16),
            FileMode::Symlink => (0x317, 0o120777 << 16),
            FileMode::Tree | FileMode::Gitlink => (0, 16),
            _ => (0, 0),
        };
        let mut common = Vec::new();
        u16le(&mut common, if method == 8 { 20 } else { 10 });
        u16le(&mut common, flags);
        u16le(&mut common, method);
        u32le(&mut common, self.dos);
        u32le(&mut common, crc);
        u32le(&mut common, bytes.len().try_into().map_err(|_| invalid())?);
        u32le(
            &mut common,
            content.len().try_into().map_err(|_| invalid())?,
        );
        u16le(&mut common, len);
        let mut extra = b"UT\x05\0\x01".to_vec();
        u32le(&mut extra, self.time);
        self.out.write_all(b"PK\x03\x04")?;
        self.out.write_all(&common)?;
        self.out.write_all(&(extra.len() as u16).to_le_bytes())?;
        self.out.write_all(name)?;
        self.out.write_all(&extra)?;
        self.out.write_all(bytes)?;
        let written = 30 + name.len() + extra.len() + bytes.len();
        if self.position >= u32::MAX as u64 {
            extra.extend([1, 0, 8, 0]);
            extra.extend(self.position.to_le_bytes());
        }
        let dir = &mut self.central;
        dir.extend(b"PK\x01\x02");
        u16le(dir, creator);
        dir.extend(&common);
        u16le(dir, extra.len() as u16);
        u16le(dir, 0);
        u16le(dir, 0);
        u16le(
            dir,
            u16::from((regular || mode == FileMode::Symlink) && !is_binary(content)),
        );
        u32le(dir, external);
        u32le(dir, self.position.min(u64::from(u32::MAX)) as u32);
        dir.extend(name);
        dir.extend(extra);
        self.position += written as u64;
        self.count += 1;
        Ok(())
    }

    fn finish(self) -> puregit::Result<()> {
        self.out.write_all(&self.central)?;
        let mut end = Vec::new();
        let size = self.central.len() as u64;
        if self.count >= 65535
            || self.position >= u64::from(u32::MAX)
            || size >= u64::from(u32::MAX)
        {
            end.extend(b"PK\x06\x06");
            end.extend(44u64.to_le_bytes());
            u16le(&mut end, 45);
            u16le(&mut end, 45);
            end.extend([0; 8]);
            for value in [self.count, self.count, size, self.position] {
                end.extend(value.to_le_bytes());
            }
            end.extend(b"PK\x06\x07");
            u32le(&mut end, 0);
            end.extend((self.position + size).to_le_bytes());
            u32le(&mut end, 1);
        }
        end.extend(b"PK\x05\x06");
        end.extend([0; 4]);
        let n = self.count.min(65535) as u16;
        u16le(&mut end, n);
        u16le(&mut end, n);
        u32le(&mut end, size.min(u64::from(u32::MAX)) as u32);
        u32le(&mut end, self.position.min(u64::from(u32::MAX)) as u32);
        u16le(&mut end, self.comment.len() as u16);
        end.extend(self.comment.as_bytes());
        self.out.write_all(&end)?;
        Ok(())
    }
}
