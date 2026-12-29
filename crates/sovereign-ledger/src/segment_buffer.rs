//! Segment payload storage only. Snapshot reads retain their separate reader.
use crate::LedgerError::{self, SegmentCorrupted, SegmentResourceRefused};
use std::fs::File;
use std::io::{self, Read};
use std::ops::Deref;
use std::path::Path;

const PROBE: usize = 1;

pub(super) fn allowance(limit: usize) -> Result<usize, LedgerError> {
    limit
        .checked_mul(2)
        .and_then(|n| n.checked_add(PROBE))
        .ok_or(SegmentResourceRefused)
}

// A reader has one resident block and at most one replacement under construction.
// The charge is owned even while allocation is pending. Never clone or grow in place.
#[derive(Default)]
struct Block {
    bytes: Vec<u8>,
    charge: usize,
}

impl Block {
    fn allocate(size: usize, resident: usize, budget: usize) -> Result<Self, LedgerError> {
        let required = resident
            .checked_add(size)
            .and_then(|n| n.checked_add(PROBE))
            .ok_or(SegmentResourceRefused)?;
        if required > budget {
            return Err(SegmentResourceRefused);
        }
        if size == 0 {
            return Ok(Self::default());
        }
        #[cfg(test)]
        checks::reserve(size, resident)?;

        let mut block = Self {
            bytes: Vec::new(),
            charge: size,
        };
        // Rust 1.97.1 (8bab26f4), alloc/raw_vec grow_exact on an empty Vec<u8>
        // installs the requested element count. Re-audit on toolchain changes.
        // The equality check is a tripwire, not the pre-allocation bound.
        block
            .reserve_storage()
            .map_err(|_| SegmentResourceRefused)?;
        if block.bytes.capacity() != size {
            return Err(SegmentResourceRefused);
        }
        block.bytes.resize(size, 0);
        Ok(block)
    }

    fn reserve_storage(&mut self) -> Result<(), ()> {
        #[cfg(test)]
        if checks::fail_allocation() {
            return Err(());
        }
        self.bytes.try_reserve_exact(self.charge).map_err(|_| ())
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        drop(std::mem::take(&mut self.bytes));
        #[cfg(test)]
        checks::release(self.charge);
        self.charge = 0;
    }
}

pub(super) struct SegmentBuffer {
    limit: usize,
    budget: usize,
    block: Block,
}

impl SegmentBuffer {
    pub(super) fn new(limit: usize) -> Result<Self, LedgerError> {
        let budget = allowance(limit)?;
        #[cfg(test)]
        let budget = checks::budget(budget);
        Ok(Self {
            limit,
            budget,
            block: Block::default(),
        })
    }

    pub(super) fn release(&mut self) {
        self.block = Block::default();
    }

    pub(super) fn load(&mut self, path: &Path) -> Result<(), LedgerError> {
        let meta = path.symlink_metadata().map_err(read_error)?;
        if !meta.is_file() || meta.len() > self.limit as u64 {
            return Err(SegmentCorrupted);
        }
        let mut file = File::open(path).map_err(read_error)?;
        self.fill(&mut file, meta.len() as usize)
    }

    fn fill(&mut self, input: &mut impl Read, initial: usize) -> Result<(), LedgerError> {
        if self.block.charge != 0 || initial > self.limit {
            return Err(SegmentResourceRefused);
        }
        let mut block = Block::allocate(initial, 0, self.budget)?;
        let mut used = 0;
        let mut probe = [0; PROBE];
        loop {
            if used < block.charge {
                let count = read_some(input, &mut block.bytes[used..])?;
                if count == 0 {
                    break;
                }
                used += count;
                continue;
            }
            if read_some(input, &mut probe)? == 0 {
                break;
            }
            if used == self.limit {
                return Err(SegmentCorrupted);
            }
            let next = if used > self.limit / 2 {
                self.limit
            } else {
                (used * 2).max(1)
            };
            let mut replacement = Block::allocate(next, block.charge, self.budget)?;
            replacement.bytes[..used].copy_from_slice(&block.bytes);
            replacement.bytes[used] = probe[0];
            used += 1;
            block = replacement;
        }
        // A short file retains its original capacity and corresponding charge.
        block.bytes.truncate(used);
        self.block = block;
        Ok(())
    }
}

impl Deref for SegmentBuffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.block.bytes
    }
}

fn read_error(error: io::Error) -> LedgerError {
    match error.kind() {
        io::ErrorKind::OutOfMemory => SegmentResourceRefused,
        _ => SegmentCorrupted,
    }
}

fn read_some(input: &mut impl Read, bytes: &mut [u8]) -> Result<usize, LedgerError> {
    loop {
        match input.read(bytes) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return result.map_err(read_error),
        }
    }
}

#[cfg(test)]
mod checks;
