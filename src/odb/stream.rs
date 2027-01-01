//! A verified payload stream. Only storage that has to resolve deltas or
//! cannot expose a file needs to materialize the object before opening it.
use super::*;
use alloc::boxed::Box;
use std::io::{BufRead, BufReader, Read, Write};

/// An open object with its declared type and length. Metadata queries can
/// drop the stream without decompressing the payload. Only a successful
/// [`Self::copy_to`] verifies the payload against the object ID.
pub struct ObjectStream {
    id: ObjectId,
    ty: ObjectType,
    size: usize,
    input: Box<dyn Read + Send>,
}

impl ObjectStream {
    pub(crate) fn buffered(id: ObjectId, (ty, data): (ObjectType, Vec<u8>)) -> Self {
        Self::new(id, ty, data.len(), std::io::Cursor::new(data))
    }

    pub(crate) fn new(
        id: ObjectId,
        ty: ObjectType,
        size: usize,
        input: impl Read + Send + 'static,
    ) -> Self {
        Self {
            id,
            ty,
            size,
            input: Box::new(input),
        }
    }

    pub(super) fn loose(id: ObjectId, file: std::fs::File) -> Result<Self> {
        // Bound the header independently of any claimed payload length.
        let mut input = BufReader::with_capacity(128, decoder(file));
        let mut header = Vec::new();
        (&mut input).take(64).read_until(0, &mut header)?;
        let (ty, size, _) = crate::object::parse_loose_header(&header)?;
        Ok(Self::new(id, ty, size, input))
    }

    /// The physical object name, after applying any replacement refs.
    pub fn id(&self) -> ObjectId {
        self.id
    }

    /// The Git object type.
    pub fn object_type(&self) -> ObjectType {
        self.ty
    }

    /// The uncompressed payload length, excluding the loose header.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Copy the payload and check its exact size and Git object ID.
    /// On error, discard any output already written.
    pub fn copy_to(self, mut output: impl Write) -> Result<()> {
        let got = crate::hash::copy_object_reader(
            self.id.algo(),
            self.ty,
            self.size as u64,
            self.input,
            &mut output,
        )?;
        if got != self.id {
            return Err(Error::InvalidOid(alloc::format!(
                "object hash mismatch: expected {}, computed {got}",
                self.id
            )));
        }
        Ok(())
    }

    /// Read and verify up to `max` bytes, returning `None` immediately if
    /// the declared size exceeds the limit.
    pub fn read_if_small(self, max: usize) -> Result<Option<Vec<u8>>> {
        if self.size > max {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        self.copy_to(&mut bytes)?;
        Ok(Some(bytes))
    }
}

pub(crate) fn decoder(input: impl Read) -> impl Read {
    compcol::io::DecoderReader::new(input, compcol::zlib::Decoder::new())
}
