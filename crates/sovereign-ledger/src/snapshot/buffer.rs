//! Snapshot byte storage only. Lists, paths and sorting are outside this allowance.
use crate::LedgerError::{self, SegmentCorrupted, SnapshotResourceRefused as Refused};
use std::{
    cell::Cell,
    fs::File,
    io::{self, Read},
    path::Path,
};

pub(super) const ENVELOPE: usize = 64 * 1024 * 1024;
pub(super) const TOTAL: usize = 128 * 1024 * 1024;
const PROBE: usize = 1;

#[cfg(test)]
thread_local! {
    pub(crate) static LIVE: Cell<usize> = const { Cell::new(0) };
}

pub(crate) struct Budget {
    limit: usize,
    live: Cell<usize>,
    #[cfg(test)]
    pub(super) events: std::cell::RefCell<Vec<usize>>,
    #[cfg(test)]
    pub(super) fail_at: Cell<Option<usize>>,
    #[cfg(test)]
    pub(super) first: usize,
    #[cfg(test)]
    pub(super) retention: usize,
}

impl Budget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            live: Cell::new(0),
            #[cfg(test)]
            events: Default::default(),
            #[cfg(test)]
            fail_at: Cell::new(None),
            #[cfg(test)]
            first: TOTAL,
            #[cfg(test)]
            retention: TOTAL,
        }
    }
    pub(crate) fn discovery() -> Self {
        Self::new(TOTAL + 2 * ENVELOPE + PROBE)
    }
    pub(super) fn single() -> Self {
        Self::new(2 * ENVELOPE + PROBE)
    }

    fn set_live(&self, n: usize) {
        self.live.set(n);
        #[cfg(test)]
        {
            LIVE.set(n);
            self.events.borrow_mut().push(n);
        }
    }

    // Reserve one byte of the allowance permanently for reader scratch.
    fn charge(&self, n: usize) -> Result<Charge<'_>, LedgerError> {
        let next = self.live.get().checked_add(n).ok_or(Refused)?;
        if next.checked_add(PROBE).ok_or(Refused)? > self.limit {
            return Err(Refused);
        }
        self.set_live(next);
        Ok(Charge { budget: self, n })
    }
}

pub(super) struct Charge<'a> {
    budget: &'a Budget,
    n: usize,
}

impl<'a> Charge<'a> {
    pub(super) fn empty(budget: &'a Budget) -> Self {
        Self { budget, n: 0 }
    }
    pub(super) fn absorb(&mut self, mut other: Self) {
        debug_assert!(std::ptr::eq(self.budget, other.budget));
        self.n += other.n; // already counted together by charge()
        other.n = 0;
    }
    pub(super) fn split(&mut self, n: usize) -> Self {
        self.n -= n;
        Self {
            budget: self.budget,
            n,
        }
    }
}

impl Drop for Charge<'_> {
    fn drop(&mut self) {
        if self.n != 0 {
            self.budget.set_live(self.budget.live.get() - self.n);
        }
    }
}

// Rust drops fields in declaration order. Storage must always precede its charge.
pub(super) struct Block<'a> {
    pub(super) bytes: Vec<u8>,
    pub(super) charge: Charge<'a>,
}

impl<'a> Block<'a> {
    pub(super) fn new(budget: &'a Budget, n: usize) -> Result<Self, LedgerError> {
        let charge = budget.charge(n)?;
        let mut bytes = Vec::new();
        #[cfg(test)]
        if budget.fail_at.get() == Some(budget.events.borrow().len()) {
            return Err(Refused);
        }
        // Rust 1.97.1: one exact request on an empty Vec<u8>. Never grow it in place.
        bytes.try_reserve_exact(n).map_err(|_| Refused)?;
        if bytes.capacity() != n {
            return Err(Refused);
        }
        bytes.resize(n, 0);
        Ok(Self { bytes, charge })
    }
}

pub(super) fn io_error(error: io::Error) -> LedgerError {
    if error.kind() == io::ErrorKind::OutOfMemory {
        Refused
    } else {
        SegmentCorrupted
    }
}

fn check_len(len: u64, remaining: usize) -> Result<usize, LedgerError> {
    if len > ENVELOPE as u64 {
        return Err(SegmentCorrupted);
    }
    if len > remaining as u64 {
        return Err(Refused);
    }
    Ok(len as usize)
}

pub(super) fn read<'a>(
    path: &Path,
    budget: &'a Budget,
    remaining: usize,
) -> Result<Block<'a>, LedgerError> {
    let meta = path.symlink_metadata().map_err(io_error)?;
    if !meta.is_file() {
        return Err(SegmentCorrupted);
    }
    let initial = check_len(meta.len(), remaining)?;
    let file = File::open(path).map_err(io_error)?;
    fill(&mut &file, budget, initial, remaining, || {
        file.metadata().map(|m| m.len())
    })
}

fn read_some(input: &mut impl Read, out: &mut [u8]) -> Result<usize, LedgerError> {
    loop {
        match input.read(out) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(n) if n > out.len() => return Err(SegmentCorrupted),
            result => return result.map_err(io_error),
        }
    }
}

fn fill<'a>(
    input: &mut impl Read,
    budget: &'a Budget,
    initial: usize,
    remaining: usize,
    final_len: impl FnOnce() -> io::Result<u64>,
) -> Result<Block<'a>, LedgerError> {
    let limit = remaining.min(ENVELOPE);
    let mut block = Block::new(budget, initial)?;
    let mut used = 0;
    loop {
        while used < block.bytes.len() {
            let n = read_some(input, &mut block.bytes[used..])?;
            if n == 0 {
                block.bytes.truncate(used);
                return Ok(block);
            }
            used += n;
        }
        if used == limit {
            // At the boundary use the opened regular file's length. Never probe beyond it.
            check_len(final_len().map_err(io_error)?, remaining)?;
            return Ok(block);
        }
        let mut probe = [0; PROBE];
        if read_some(input, &mut probe)? == 0 {
            return Ok(block);
        }
        let next = used
            .checked_mul(2)
            .unwrap_or(limit)
            .max(used.checked_add(1).ok_or(Refused)?)
            .min(limit);
        let mut replacement = Block::new(budget, next)?;
        replacement.bytes[..used].copy_from_slice(&block.bytes);
        replacement.bytes[used] = probe[0];
        used += 1;
        block = replacement;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn os5_sv1_sv4_oversize_before_charge() {
        let path = std::env::temp_dir().join(format!("sv1-{}", std::process::id()));
        for sparse in [false, true] {
            let mut file = File::create(&path).unwrap();
            if sparse {
                #[cfg(windows)]
                {
                    assert!(std::process::Command::new("fsutil")
                        .args(["sparse", "setflag"])
                        .arg(&path)
                        .status()
                        .unwrap()
                        .success());
                }
                file.set_len(ENVELOPE as u64 + 1).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    assert_eq!(file.metadata().unwrap().blocks(), 0);
                }
            } else {
                let chunk = vec![7; 1024 * 1024];
                for _ in 0..64 {
                    file.write_all(&chunk).unwrap();
                }
                file.write_all(&[7]).unwrap();
            }
            drop(file);
            let b = Budget::discovery();
            for remaining in [1, ENVELOPE, TOTAL] {
                assert!(matches!(read(&path, &b, remaining), Err(SegmentCorrupted)));
            }
            assert!(b.events.borrow().is_empty());
            std::fs::remove_file(&path).unwrap();
        }
    }

    struct Short<'a>(&'a [u8]);
    impl Read for Short<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.0.read(&mut out[..1])
        }
    }

    #[test]
    fn os5_sv3_sv4_growth_short_reads_probe_and_boundaries() {
        let b = Budget::single();
        let mut input = Short(b"0123456!");
        let block = fill(&mut input, &b, 0, 7, || Ok(7)).unwrap();
        assert_eq!(block.bytes, b"0123456");
        assert_eq!(input.0, b"!");
        assert_eq!(*b.events.borrow(), [0, 1, 3, 2, 6, 4, 11, 7]);
        drop(block);
        assert_eq!(b.live.get(), 0);
        for (len, error) in [(8, Refused), (ENVELOPE as u64 + 1, SegmentCorrupted)] {
            let mut input = Short(b"0123456!");
            assert!(matches!(fill(&mut input,&b,2,7,||Ok(len)),Err(e) if e==error));
            assert_eq!(input.0, b"!");
        }
        assert_eq!(
            check_len(ENVELOPE as u64 + 1, ENVELOPE),
            Err(SegmentCorrupted)
        );
        let short = fill(&mut Short(b"ok"), &b, 5, 10, || unreachable!()).unwrap();
        assert_eq!(short.bytes, b"ok");
        assert_eq!(b.live.get(), 5);
        drop(short);
        assert_eq!(b.live.get(), 0);
        assert_eq!(io_error(io::ErrorKind::OutOfMemory.into()), Refused);
    }

    #[test]
    fn os5_sv9_growth_failure_and_allowance() {
        assert_eq!(Budget::single().limit, 134217729);
        assert_eq!(Budget::discovery().limit, 268435457);
        let b = Budget::new(7);
        b.fail_at.set(Some(2));
        assert!(matches!(
            fill(&mut &b"abcdef"[..], &b, 2, 6, || unreachable!()),
            Err(Refused)
        ));
        assert_eq!(*b.events.borrow(), [2, 6, 2, 0]);
        let b = Budget::new(6);
        assert!(matches!(
            fill(&mut &b"abcdef"[..], &b, 2, 6, || unreachable!()),
            Err(Refused)
        ));
        assert_eq!(*b.events.borrow(), [2, 0]);
    }
}
