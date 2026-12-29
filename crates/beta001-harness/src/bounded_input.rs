//! Decoding from a frame that is already in memory, without trusting its declared sizes.
//!
//! A length is compared with the field cap and with the bytes that remain before any memory
//! is requested for it, so all fields together can never request more than the frame holds.

use std::io::{Error, ErrorKind, Read};

pub(crate) const MAX_FIELD_BYTES: usize = 16 * 1024 * 1024;
const FIRST_READ_BYTES: usize = 64 * 1024;

pub(crate) enum InputError {
    /// The frame ended inside a fixed-width value.
    Truncated,
    Malformed(&'static str),
}

pub(crate) struct BoundedInput<'a>(&'a [u8]);

impl<'a> BoundedInput<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    pub(crate) fn fixed<const N: usize>(&mut self) -> Result<[u8; N], InputError> {
        let (value, rest) = self.0.split_first_chunk().ok_or(InputError::Truncated)?;
        self.0 = rest;
        Ok(*value)
    }

    pub(crate) fn u32(&mut self) -> Result<u32, InputError> {
        self.fixed().map(u32::from_be_bytes)
    }

    pub(crate) fn u64(&mut self) -> Result<u64, InputError> {
        self.fixed().map(u64::from_be_bytes)
    }

    /// Borrow one length-prefixed field. The caller copies it only after this check.
    pub(crate) fn field(&mut self) -> Result<&'a [u8], InputError> {
        let length = self.u32()? as usize;
        if length > MAX_FIELD_BYTES {
            return Err(InputError::Malformed("Field too large"));
        }
        let (value, rest) = self
            .0
            .split_at_checked(length)
            .ok_or(InputError::Malformed("Incomplete field"))?;
        self.0 = rest;
        Ok(value)
    }

    /// Read a count of items that each need at least `smallest` more bytes.
    pub(crate) fn count(&mut self, max: usize, smallest: usize) -> Result<usize, InputError> {
        let count = self.u32()? as usize;
        if count > max {
            return Err(InputError::Malformed("Mutation count limit"));
        }
        if count > self.0.len() / smallest {
            return Err(InputError::Malformed("Mutation count exceeds the payload"));
        }
        Ok(count)
    }
}

/// Read a payload whose length was declared by a peer, reserving memory only as bytes arrive.
///
/// After the first 64 KiB the buffer at most doubles what has been received, and it never
/// exceeds `length`. While it grows, the old and new buffers can both be live, so the peak is
/// up to twice `length`.
pub(crate) fn read_payload(mut reader: impl Read, length: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while bytes.len() < length {
        let start = bytes.len();
        let step = start.max(FIRST_READ_BYTES).min(length - start);
        bytes
            .try_reserve_exact(step)
            .map_err(|_| Error::from(ErrorKind::OutOfMemory))?;
        bytes.resize(start + step, 0);
        reader.read_exact(&mut bytes[start..])?;
    }
    Ok(bytes)
}
