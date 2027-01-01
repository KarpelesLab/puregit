//! Parse entry headers once for memory, file and sequential pack readers.
use super::*;

pub(super) enum Base {
    Full(ObjectType),
    Offset(usize),
    Id(ObjectId),
}

pub(super) struct Frame {
    pub base: Base,
    pub size: usize,
    pub body: usize,
}

#[cfg(feature = "std")]
impl Pack {
    pub(crate) fn full_header(&self, offset: usize) -> Result<Option<(ObjectType, usize, usize)>> {
        self.as_bytes().frame(offset, self.algo).map(Frame::full)
    }
}

impl Frame {
    #[cfg(feature = "std")]
    fn full(self) -> Option<(ObjectType, usize, usize)> {
        match self.base {
            Base::Full(ty) => Some((ty, self.size, self.body)),
            _ => None,
        }
    }

    // A prefix of 48 bytes covers both the longest possible size varint
    // and a SHA-256 base id. 'offset' is relative to the start of the pack.
    pub(super) fn parse(prefix: &[u8], offset: usize, algo: HashAlgo) -> Result<Self> {
        let (ty, size, mut len) = parse_entry_header_at(prefix, 0)?;
        let base = match ty {
            PackObjectType::OfsDelta => {
                let (distance, used) = read_offset_varint(prefix, len)?;
                len += used;
                Base::Offset(
                    offset
                        .checked_sub(distance)
                        .filter(|&at| at >= 12 && at < offset)
                        .ok_or_else(|| Error::Pack("pack: invalid ofs-delta base".into()))?,
                )
            }
            PackObjectType::RefDelta => {
                let id = prefix
                    .get(len..len + algo.raw_len())
                    .ok_or_else(|| Error::Pack("pack: truncated ref-delta base id".into()))?;
                len += id.len();
                Base::Id(ObjectId::from_bytes(algo, id)?)
            }
            _ => Base::Full(ty.as_object_type().unwrap()),
        };
        let body = offset
            .checked_add(len)
            .ok_or_else(|| Error::Pack("pack: offset overflow".into()))?;
        Ok(Self { base, body, size })
    }
}

pub(super) trait Source {
    fn frame(&self, offset: usize, algo: HashAlgo) -> Result<Frame>;
    fn inflate(&self, body: usize, size: usize) -> Result<(Vec<u8>, usize)>;

    fn hash_full(
        &self,
        body: usize,
        algo: HashAlgo,
        ty: ObjectType,
        size: usize,
    ) -> Result<(ObjectId, usize)>;

    fn resolve(
        &self,
        algo: HashAlgo,
        offset: usize,
        locate: &dyn Fn(&ObjectId) -> Option<usize>,
        external: &ExternalResolver<'_>,
    ) -> Result<(ObjectType, Vec<u8>)> {
        let mut deltas = Vec::new();
        let mut visited = alloc::collections::BTreeSet::new();
        let mut cur = offset;
        let (ty, mut data) = loop {
            if deltas.len() > MAX_DELTA_CHAIN_DEPTH {
                return Err(Error::Pack("pack: delta chain too deep".into()));
            }
            if !visited.insert(cur) {
                return Err(Error::Pack("pack: delta chain is cyclic".into()));
            }
            let Frame { base, body, size } = self.frame(cur, algo)?;
            let next = match base {
                Base::Offset(at) => at,
                Base::Id(id) => match locate(&id) {
                    Some(at) => at,
                    None => {
                        deltas.push((body, size));
                        break external(&id)?;
                    }
                },
                Base::Full(ty) => break (ty, self.inflate(body, size)?.0),
            };
            deltas.push((body, size));
            cur = next;
        };
        for (body, size) in deltas.into_iter().rev() {
            let instructions = self.inflate(body, size)?.0;
            data = delta::apply_delta(&data, &instructions)?;
        }
        Ok((ty, data))
    }
}

impl Source for [u8] {
    fn hash_full(
        &self,
        body: usize,
        algo: HashAlgo,
        ty: ObjectType,
        size: usize,
    ) -> Result<(ObjectId, usize)> {
        compress::hash_slice(&self[body..], algo, ty, size)
    }

    fn frame(&self, offset: usize, algo: HashAlgo) -> Result<Frame> {
        Frame::parse(self.get(offset..).unwrap_or_default(), offset, algo)
    }

    fn inflate(&self, body: usize, size: usize) -> Result<(Vec<u8>, usize)> {
        compress::inflate_exact(&self[body..], size)
    }
}

#[cfg(feature = "std")]
pub(crate) mod disk {
    use super::*;
    use std::fs::File;
    use std::io::{BufReader, Read, Seek, SeekFrom};
    use std::sync::Mutex;

    // Keep a handle to the opened inode so a simultaneous repack can
    // retire its name without invalidating this repository's view.
    pub(crate) struct FilePack {
        reader: Mutex<BufReader<File>>,
        pub(crate) hash: ObjectId,
        pub(crate) count: usize,
    }

    impl FilePack {
        pub(crate) fn full_header(
            &self,
            offset: usize,
        ) -> Result<Option<(ObjectType, usize, usize)>> {
            self.frame(offset, self.hash.algo()).map(Frame::full)
        }

        pub(crate) fn read_chunk(&self, pos: usize, buf: &mut [u8]) -> Result<usize> {
            Ok(self.at(pos)?.read(buf)?)
        }

        pub(crate) fn open(mut file: File, algo: HashAlgo) -> Result<Self> {
            let mut header = [0; 12];
            file.rewind()?;
            file.read_exact(&mut header)?;
            let count = check_header(&header)? as usize;
            if file.seek(SeekFrom::End(-(algo.raw_len() as i64)))? < 12 {
                return Err(Error::Pack("pack: missing trailer".into()));
            }
            let mut buf = [0; 32];
            file.read_exact(&mut buf[..algo.raw_len()])?;
            let hash = ObjectId::from_bytes(algo, &buf[..algo.raw_len()])?;
            Ok(Self {
                reader: Mutex::new(BufReader::new(file)),
                hash,
                count,
            })
        }

        /// A few packfile-URI servers advertise the digest of the entire
        /// file, including the trailer. Only read it again for that case.
        #[cfg(feature = "client")]
        pub(crate) fn file_digest(&self) -> Result<ObjectId> {
            let mut input = self.at(0)?;
            let size = usize::try_from(input.get_ref().metadata()?.len())
                .map_err(|_| Error::Pack("pack too large".into()))?;
            crate::pack::checksum_file(&mut *input, self.hash.algo(), size)
        }

        pub(in crate::pack) fn at(
            &self,
            pos: usize,
        ) -> Result<std::sync::MutexGuard<'_, BufReader<File>>> {
            let mut reader = self.reader.lock().unwrap_or_else(|e| e.into_inner());
            let delta = pos as i128 - reader.stream_position()? as i128;
            reader.seek_relative(
                delta
                    .try_into()
                    .map_err(|_| Error::Pack("pack: offset out of range".into()))?,
            )?;
            Ok(reader)
        }

        pub(crate) fn read(
            &self,
            offset: usize,
            index: &PackIndex,
            external: &ExternalResolver<'_>,
        ) -> Result<(ObjectType, Vec<u8>)> {
            self.resolve(index.algo(), offset, &|id| index.offset_of(id), external)
        }
    }

    impl Source for FilePack {
        fn hash_full(
            &self,
            body: usize,
            algo: HashAlgo,
            ty: ObjectType,
            size: usize,
        ) -> Result<(ObjectId, usize)> {
            compress::hash_reader(&mut *self.at(body)?, algo, ty, size)
        }

        fn frame(&self, offset: usize, algo: HashAlgo) -> Result<Frame> {
            let mut reader = self.at(offset)?;
            let mut buf = [0; 48];
            let mut used = 0;
            while used < buf.len() {
                let n = reader.read(&mut buf[used..])?;
                if n == 0 {
                    break;
                }
                used += n;
            }
            Frame::parse(&buf[..used], offset, algo)
        }

        fn inflate(&self, body: usize, size: usize) -> Result<(Vec<u8>, usize)> {
            compress::inflate_reader(&mut *self.at(body)?, size)
        }
    }
}
