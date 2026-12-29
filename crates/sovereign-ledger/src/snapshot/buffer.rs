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
            tests::watch(n);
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
    use std::cell::RefCell;
    use std::io::{Seek, Write};
    use std::path::PathBuf;

    thread_local! {
        static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
    }

    /// Off unless os5_re5 turns it on. Notes each new total, and whether it
    /// was a charge, and can make the real file longer at a chosen charge.
    #[derive(Default)]
    struct Watch {
        path: PathBuf,
        steps: Vec<(usize, u64)>,
        last: usize,
        charges: usize,
        totals: Vec<(bool, usize)>,
        growth: Vec<(usize, io::Result<(u64, u64)>)>,
    }

    /// Runs inside the reader and on release, so it keeps any error for the
    /// test and never panics. Only an increase counts as a charge.
    pub(super) fn watch(total: usize) {
        let _ = WATCH.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                if let Some(w) = slot.as_mut() {
                    let charge = total > w.last;
                    w.last = total;
                    w.totals.push((charge, total));
                    if !charge {
                        return;
                    }
                    w.charges += 1;
                    for (at, count) in &w.steps {
                        if *at == w.charges {
                            w.growth.push((*at, extend(&w.path, *count)));
                        }
                    }
                }
            }
        });
    }

    /// Appends `count` bytes through a second handle, each byte following from
    /// its offset. Returns the length before and after.
    fn extend(path: &Path, count: u64) -> io::Result<(u64, u64)> {
        let mut file = File::options().append(true).open(path)?;
        let before = file.metadata()?.len();
        let mut at = before;
        while at < before + count {
            let end = (at + (1 << 20)).min(before + count);
            let bytes: Vec<u8> = (at..end).map(|n| (n % 251) as u8).collect();
            file.write_all(&bytes)?;
            at = end;
        }
        Ok((before, file.metadata()?.len()))
    }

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

    /// Create it before the budget and reader. Clearing only empties the slot.
    struct Watched;
    impl Drop for Watched {
        fn drop(&mut self) {
            let _ = WATCH.try_with(|w| w.try_borrow_mut().map(|mut w| *w = None));
        }
    }

    /// One folder per case, removed before the next case starts.
    struct Folder(PathBuf);
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Passes a real file through unchanged and notes each read's result.
    struct Through<'a> {
        file: &'a File,
        reads: Vec<Result<usize, io::ErrorKind>>,
    }
    impl Read for Through<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let result = self.file.read(out);
            self.reads
                .push(result.as_ref().map(|n| *n).map_err(|e| e.kind()));
            result
        }
    }

    #[test]
    fn os5_re5_snapshot_grows_during_read() {
        const E: usize = ENVELOPE;
        let (limit, half, more) = (E as u64, E as u64 / 2, E as u64 / 2 + (1 << 20));
        let last = half + 1 + more;
        let mut done: Option<PathBuf> = None;
        for case in ["RE5a read", "RE5b read", "RE5c fill"] {
            assert!(done.is_none_or(|old| !old.exists()));
            let name = format!("os5-re5-{}-{}", &case[3..4], std::process::id());
            let folder = Folder(std::env::temp_dir().join(name));
            std::fs::create_dir(&folder.0).unwrap();
            let path = folder.0.join("growing.snap");
            let accepted = case == "RE5a read";
            let initial = if accepted { limit - 1 } else { half };
            File::create_new(&path).unwrap();
            assert_eq!(extend(&path, initial).unwrap(), (0, initial));
            let meta = path.symlink_metadata().unwrap();
            assert!(meta.is_file());
            assert_eq!(meta.len(), initial);
            File::open(&path).unwrap().read_exact(&mut [0]).unwrap();

            let _watched = Watched;
            WATCH.set(Some(Watch {
                path: path.clone(),
                steps: if accepted {
                    vec![(1, 1)]
                } else {
                    vec![(1, 1), (2, more)]
                },
                ..Watch::default()
            }));
            let budget = Budget::single();
            let mut position = "not observable".to_string();
            match case {
                "RE5a read" => {
                    let block = read(&path, &budget, E).unwrap();
                    assert_eq!(block.bytes.len(), E);
                    let same = |(n, b): (usize, &u8)| *b == (n % 251) as u8;
                    assert!(block.bytes.iter().enumerate().all(same));
                    assert_eq!(budget.live.get(), E);
                }
                "RE5b read" => {
                    let result = read(&path, &budget, E);
                    assert!(matches!(result, Err(SegmentCorrupted)));
                }
                _ => {
                    let mut file = File::open(&path).unwrap();
                    let length = file.metadata().unwrap().len();
                    assert_eq!(length, initial);
                    let mut input = Through {
                        file: &file,
                        reads: vec![],
                    };
                    let checks = RefCell::new(vec![]);
                    let result = fill(&mut input, &budget, length as usize, E, || {
                        let len = file.metadata().map(|m| m.len());
                        let noted = len.as_ref().map(|n| *n).map_err(|e| e.kind());
                        checks.borrow_mut().push(noted);
                        len
                    });
                    println!("{case}: reads {:?}, final checks {checks:?}", input.reads);
                    assert!(matches!(result, Err(SegmentCorrupted)));
                    assert_eq!(checks.into_inner(), [Ok(last)]);
                    let total: usize = input.reads.into_iter().map(|n| n.unwrap()).sum();
                    assert_eq!(total, E);
                    let at = file.stream_position().unwrap();
                    position = at.to_string();
                    assert_eq!(at, limit);
                }
            }
            assert_eq!(budget.live.get(), 0);

            let seen = WATCH.take().unwrap();
            let grown: Vec<_> = seen
                .growth
                .into_iter()
                .map(|(at, result)| {
                    let (before, after) = result.unwrap();
                    (at, before, after)
                })
                .collect();
            let end = path.symlink_metadata().unwrap().len();
            println!(
                "{case}: initial {initial}, final {end}, totals (charge, live) {:?}, growth (charge, before, after) {grown:?}, position: {position}",
                seen.totals
            );
            if accepted {
                let totals = [(true, E - 1), (true, 2 * E - 1), (false, E), (false, 0)];
                assert_eq!(seen.totals, totals);
                assert_eq!(grown, [(1, limit - 1, limit)]);
                assert_eq!(end, limit);
            } else {
                let totals = [(true, E / 2), (true, E / 2 + E), (false, E), (false, 0)];
                assert_eq!(seen.totals, totals);
                assert_eq!(grown, [(1, half, half + 1), (2, half + 1, last)]);
                assert_eq!(end, last);
            }
            let events: Vec<_> = seen.totals.iter().map(|(_, n)| *n).collect();
            assert_eq!(*budget.events.borrow(), events);
            done = Some(folder.0.clone());
        }
        assert!(done.is_some_and(|old| !old.exists()));
    }
}
