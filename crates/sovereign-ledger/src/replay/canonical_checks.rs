//! Slice C1 replay, restoration and lifetime checks.
//!
//! "synthetic" in a test name has the meaning given in `scan/checks.rs`.
use super::*;
use crate::domain_integration::MappedLedgerWrite;
use crate::scan::checks::{counting, failing, hooked, overlap, record, Ledger};
use crate::scan::Observation;
use crate::{
    initialize_from_snapshot_or_replay, write_snapshot_with_root, RestorationError,
    RestorationSource,
};
use sovereign_core_asm::state::StateCoordinate;
use std::cell::Cell;
use std::io::ErrorKind;
use std::rc::Rc;
use LedgerError::{InvalidChecksum, LsnSequenceGap, SegmentCorrupted, SegmentResourceRefused};

/// Constructor error, or every record's LSN and payload with the final error.
/// Also requires that nothing follows the end.
type Outcome = Result<(Vec<(u64, Vec<u8>)>, Option<LedgerError>), LedgerError>;

fn drain(iterator: Result<ReplayIterator, LedgerError>) -> Outcome {
    let mut iterator = iterator?;
    let mut records = Vec::new();
    let error = loop {
        match iterator.next_record() {
            Some(Ok(record)) => records.push((record.lsn.get(), record.payload.to_vec())),
            Some(Err(error)) => break Some(error),
            None => break None,
        }
    };
    assert!(iterator.next_record().is_none());
    Ok((records, error))
}

fn events(range: std::ops::Range<u64>) -> Vec<(u64, Vec<u8>)> {
    range.map(|lsn| (lsn, b"event".to_vec())).collect()
}

fn genesis(ledger: &Ledger) -> Result<ReplayIterator, LedgerError> {
    ReplayIterator::bootstrap_canonical(ledger.config.clone())
}

fn listed(ledger: &Ledger) -> Result<ReplayIterator, LedgerError> {
    ReplayIterator::bootstrap(ledger.config.clone(), Lsn(0))
}

fn after(ledger: &Ledger, lsn: u64) -> Result<ReplayIterator, LedgerError> {
    ReplayIterator::from_checkpoint_canonical(ledger.config.clone(), Lsn(lsn))
}

fn listed_after(ledger: &Ledger, lsn: u64) -> Result<ReplayIterator, LedgerError> {
    ReplayIterator::from_checkpoint_lsn(ledger.config.clone(), Lsn(lsn))
}

/// Nine records in segments of three, one and five.
fn several(name: &str) -> Ledger {
    let ledger = Ledger::new(name);
    for (base, end) in [(0, 3), (3, 4), (4, 9)] {
        let bytes: Vec<u8> = (base..end).flat_map(|n| record(n, b"event")).collect();
        ledger.segment(base, &bytes);
    }
    ledger.history(9);
    ledger
}

#[test]
fn os5_c1_v05_positions_match_the_listed_route() {
    let ledger = several("v05");
    for empty_last in [false, true] {
        if empty_last {
            ledger.segment(9, b"");
        }
        assert_eq!(drain(genesis(&ledger)), Ok((events(0..9), None)));
        assert_eq!(drain(listed(&ledger)), Ok((events(0..9), None)));
        for lsn in 0..9 {
            let expected = Ok((events(lsn + 1..9), None));
            assert_eq!(drain(after(&ledger, lsn)), expected);
            assert_eq!(drain(listed_after(&ledger, lsn)), expected);
        }
        for lsn in [9, 100, u64::MAX - 1] {
            assert_eq!(drain(after(&ledger, lsn)), Err(LsnSequenceGap));
            assert_eq!(drain(listed_after(&ledger, lsn)), Err(LsnSequenceGap));
        }
    }
    // Overflow comes before the census, which would otherwise refuse this name.
    std::fs::write(ledger.config.storage_root.join("bad.seg"), b"").unwrap();
    assert_eq!(
        after(&ledger, u64::MAX).err(),
        Some(LedgerError::LsnOverflow)
    );
    assert_eq!(after(&ledger, 0).err(), Some(SegmentCorrupted));
}

#[test]
fn os5_c1_v05_missing_and_empty_folders() {
    let ledger = Ledger::new("v05-folders");
    assert_eq!(drain(genesis(&ledger)), Ok((vec![], None)));
    assert_eq!(drain(after(&ledger, 0)), Err(LsnSequenceGap));
    ledger.history(1);
    assert_eq!(drain(genesis(&ledger)), Ok((vec![], Some(LsnSequenceGap))));
    std::fs::remove_dir(&ledger.config.storage_root).unwrap();
    assert_eq!(drain(genesis(&ledger)), Err(SegmentCorrupted));
    assert_eq!(drain(listed(&ledger)), Err(SegmentCorrupted));
    assert_eq!(drain(after(&ledger, 0)), Err(LsnSequenceGap));
    assert_eq!(drain(listed_after(&ledger, 0)), Err(LsnSequenceGap));
}

#[test]
fn os5_c1_v06_segment_lifetime() {
    let ledger = Ledger::dense("v06", 3);
    let mut iterator = genesis(&ledger).unwrap();
    assert_eq!(iterator.next_record().unwrap().unwrap().lsn, Lsn(0));
    // The last record was returned, so a rewind must still be possible.
    assert_eq!(iterator.offset, iterator.current_segment_bytes.len());
    assert!(!iterator.current_segment_bytes.is_empty());
    std::fs::remove_file(ledger.path(1)).unwrap();
    assert!(matches!(iterator.next_record(), Some(Err(LsnSequenceGap))));
    assert!(iterator.current_segment_bytes.is_empty());
    assert!(iterator.next_record().is_none());
}

#[test]
fn os5_c1_v06_synthetic_lookup_refusal_is_terminal() {
    let ledger = Ledger::dense("v06-memory", 3);
    let name = "0000000000000001.seg";
    let refuse = |body: &dyn Fn() -> Outcome| {
        failing(Observation::Lookup, name, 1, ErrorKind::OutOfMemory, body)
    };
    assert_eq!(
        refuse(&|| drain(genesis(&ledger))),
        Ok((events(0..1), Some(SegmentResourceRefused)))
    );
    assert_eq!(
        refuse(&|| drain(after(&ledger, 0))),
        Err(SegmentResourceRefused)
    );
}

/// Returns record 0, applies `change`, then drains the same iterator.
fn changed(name: &str, change: impl FnOnce(&Ledger)) -> Outcome {
    let ledger = Ledger::dense(name, 3);
    let mut iterator = genesis(&ledger).unwrap();
    assert_eq!(iterator.next_record().unwrap().unwrap().lsn, Lsn(0));
    let history = std::fs::read(ledger.history_path()).unwrap();
    change(&ledger);
    let outcome = drain(Ok(iterator));
    assert_eq!(std::fs::read(ledger.history_path()).unwrap(), history);
    outcome
}

#[test]
fn os5_c1_v08_changes_during_one_pass() {
    let stops = |error| Ok((vec![], Some(error)));
    assert_eq!(
        changed("v08-remove", |l| std::fs::remove_file(l.path(1)).unwrap()),
        stops(LsnSequenceGap)
    );
    assert_eq!(
        changed("v08-empty", |l| l.segment(1, b"")),
        stops(SegmentCorrupted)
    );
    let flip = |l: &Ledger| {
        let mut bytes = record(1, b"event");
        bytes[PAYLOAD_OFFSET] ^= 1;
        l.segment(1, &bytes);
    };
    assert_eq!(changed("v08-flip", flip), stops(InvalidChecksum));
    assert_eq!(
        changed("v08-rewrite", |l| l.segment(1, &record(1, b"other"))),
        stops(SegmentCorrupted)
    );
    assert_eq!(
        changed("v08-empty-last", |l| l.segment(2, b"")),
        Ok((events(1..2), Some(LsnSequenceGap)))
    );
    // Not detected in this pass.
    assert_eq!(
        changed("v08-loaded", |l| l.segment(0, &record(0, b"other"))),
        Ok((events(1..3), None))
    );
    assert_eq!(
        changed("v08-added", |l| l.segment(3, &record(3, b"event"))),
        Ok((events(1..3), None))
    );
}

#[test]
fn os5_c1_v08_change_between_census_and_first_lookup() {
    // The hook acts on real files and leaves every metadata outcome real.
    let ledger = Ledger::dense("v08-first", 3);
    let first = ledger.path(0);
    let hook = move |what, _: &std::path::Path| {
        if what == Observation::Lookup {
            let _ = std::fs::remove_file(&first);
        }
        None
    };
    assert_eq!(
        hooked(hook, || drain(genesis(&ledger))),
        Err(LsnSequenceGap)
    );
}

#[test]
fn os5_c1_v09_replay_owns_one_segment_path_at_a_time() {
    for count in [1, 21, 2_000] {
        let ledger = Ledger::dense("v09-replay", count);
        let n = count as usize;
        let (outcome, paths) = counting(|| drain(genesis(&ledger)));
        assert_eq!(outcome, Ok((events(0..count), None)));
        assert_eq!((paths.peak, paths.live, paths.created), (1, 0, 2 * n));
        let (outcome, paths) = counting(|| drain(after(&ledger, 0)));
        assert_eq!(outcome, Ok((events(1..count), None)));
        assert_eq!((paths.peak, paths.live, paths.created), (1, 0, 2 * n));
        // No path is held while the caller consumes a loaded segment.
        let (_, paths) = counting(|| genesis(&ledger).unwrap());
        assert_eq!((paths.peak, paths.live), (1, 0));
    }
    let ledger = Ledger::dense("v09-replay-error", 3);
    ledger.segment(1, b"short");
    let (outcome, paths) = counting(|| drain(genesis(&ledger)));
    assert_eq!(outcome, Ok((events(0..1), Some(SegmentCorrupted))));
    assert_eq!((paths.peak, paths.live), (1, 0));
    std::fs::remove_dir_all(&ledger.config.storage_root).unwrap();
    let (outcome, paths) = counting(|| drain(genesis(&ledger)));
    assert_eq!(outcome, Err(SegmentCorrupted));
    assert_eq!((paths.peak, paths.live, paths.created), (0, 0, 0));
    std::fs::create_dir(&ledger.config.storage_root).unwrap();
}

#[test]
fn os5_c1_v15_the_last_record_is_not_completion() {
    let ledger = Ledger::dense("v15", 3);
    ledger.history(4);
    let mut iterator = genesis(&ledger).unwrap();
    for lsn in 0..3 {
        assert_eq!(iterator.next_record().unwrap().unwrap().lsn, Lsn(lsn));
    }
    assert!(matches!(iterator.next_record(), Some(Err(LsnSequenceGap))));
    assert!(iterator.next_record().is_none());
}

#[test]
fn os5_c1_v03_listed_constructors_keep_their_rules() {
    let write = |l: &Ledger, name: &str, bytes: &[u8]| {
        std::fs::write(l.config.storage_root.join(name), bytes).unwrap();
    };
    // Every C1 observation would panic, so neither constructor makes one.
    let hook = |what, _: &std::path::Path| panic!("listed route used {what:?}");
    hooked(hook, || {
        // A parseable name, and an unparseable one, for bootstrap only.
        let short = Ledger::new("v03-short");
        write(&short, "0.seg", &record(0, b"event"));
        write(&short, "old.seg", b"ignored");
        short.history(1);
        assert_eq!(drain(listed(&short)), Ok((events(0..1), None)));
        assert_eq!(drain(listed_after(&short, 0)), Err(SegmentCorrupted));
        // A name that differs from its first record.
        let moved = Ledger::new("v03-moved");
        moved.segment(7, &record(0, b"event"));
        moved.segment(9, &record(1, b"event"));
        moved.history(2);
        assert_eq!(drain(listed(&moved)), Ok((events(0..2), None)));
        assert_eq!(drain(listed_after(&moved, 0)), Ok((events(1..2), None)));
        // An empty middle segment.
        moved.segment(8, b"");
        assert_eq!(drain(listed(&moved)), Ok((events(0..2), None)));
        assert_eq!(drain(listed_after(&moved, 0)), Ok((events(1..2), None)));
        // A non-zero start is compared with the first record.
        let later = Ledger::new("v03-later");
        later.segment(0, &record(1, b"event"));
        later.history(2);
        let from = |lsn| ReplayIterator::bootstrap(later.config.clone(), Lsn(lsn));
        assert_eq!(drain(from(1)), Ok((events(1..2), None)));
        assert_eq!(drain(from(0)), Ok((vec![], Some(LsnSequenceGap))));
        // Overlap: records 0 and 1, then the repeated record.
        let overlapped = overlap("v03-overlap");
        overlapped.segment(2, &record(2, b"event"));
        assert_eq!(
            drain(listed(&overlapped)),
            Ok((events(0..2), Some(LsnSequenceGap)))
        );
        let mut deltas = listed_after(&overlapped, 0).unwrap();
        assert_eq!(deltas.next_record().unwrap().unwrap().lsn, Lsn(1));
        assert!(matches!(deltas.next_record(), Some(Err(LsnSequenceGap))));
    });
}

/// Writes every record to one coordinate, counting calls. `act` sees each call.
struct Mapper<F>(Rc<Cell<usize>>, F);

impl<F: Fn(usize) -> Result<(), ()>> LedgerEventMapper for Mapper<F> {
    type Error = ();
    fn map<'a>(&self, event: &EventRecord<'a>) -> Result<MappedLedgerWrite<'a>, ()> {
        self.0.set(self.0.get() + 1);
        (self.1)(self.0.get())?;
        let coordinate = StateCoordinate::new(7).unwrap();
        Ok(MappedLedgerWrite::new(coordinate, event.payload))
    }
}

fn restore(
    ledger: &Ledger,
    act: impl Fn(usize) -> Result<(), ()>,
) -> (Result<RestorationSource, RestorationError<()>>, usize) {
    let calls = Rc::new(Cell::new(0));
    let result = initialize_from_snapshot_or_replay(&ledger.config, Mapper(calls.clone(), act));
    (result.map(|outcome| outcome.source), calls.get())
}

fn snapshot(ledger: &Ledger, payload: &[u8]) {
    let mut state = StateVector::new();
    let coordinate = StateCoordinate::new(7).unwrap();
    state.write(coordinate, payload).unwrap();
    write_snapshot_with_root(&ledger.config, Lsn(0), &state).unwrap();
}

#[test]
fn os5_c1_v04_overlap_never_reaches_the_mapper() {
    let ledger = overlap("v04");
    ledger.segment(2, &record(2, b"event"));
    let (result, calls) = restore(&ledger, |_| Ok(()));
    assert_eq!(result, Err(RestorationError::Ledger(LsnSequenceGap)));
    assert_eq!(calls, 0);
}

#[test]
fn os5_c1_v07_synthetic_lookup_refusal_has_no_fallback() {
    let ledger = Ledger::dense("v07", 3);
    snapshot(&ledger, b"event");
    let (result, calls) = restore(&ledger, |_| Ok(()));
    assert!(matches!(
        result,
        Ok(RestorationSource::SnapshotWithDeltas {
            deltas_applied: 2,
            ..
        })
    ));
    assert_eq!(calls, 3);
    // Lookups of record 0: tail, prefix, positioning. Of record 1: tail,
    // positioning. Of record 2: tail, then after the first delta is applied.
    for (name, nth, calls) in [
        ("0000000000000000.seg", 1, 0),
        ("0000000000000000.seg", 2, 0),
        ("0000000000000000.seg", 3, 1),
        ("0000000000000001.seg", 2, 1),
        ("0000000000000002.seg", 2, 2),
    ] {
        let outcome = failing(
            Observation::Lookup,
            name,
            nth,
            ErrorKind::OutOfMemory,
            || restore(&ledger, |_| Ok(())),
        );
        let refused = Err(RestorationError::Ledger(SegmentResourceRefused));
        assert_eq!(outcome, (refused, calls), "{name} {nth}");
    }
    // Full replay: tail, then after record 0 is applied.
    let ledger = Ledger::dense("v07-full", 2);
    let outcome = failing(
        Observation::Lookup,
        "0000000000000001.seg",
        2,
        ErrorKind::OutOfMemory,
        || restore(&ledger, |_| Ok(())),
    );
    let refused = Err(RestorationError::Ledger(SegmentResourceRefused));
    assert_eq!(outcome, (refused, 1));
}

#[test]
fn os5_c1_v02_synthetic_later_segment_blocks_prefix() {
    // N5: tail discovery succeeds, then the prefix census cannot classify a
    // segment that the prefix would not have read.
    let ledger = Ledger::dense("v02-n5", 3);
    snapshot(&ledger, b"event");
    let outcome = failing(
        Observation::CensusEntry,
        "0000000000000002.seg",
        2,
        ErrorKind::PermissionDenied,
        || restore(&ledger, |_| Ok(())),
    );
    let refused = Err(RestorationError::Ledger(SegmentCorrupted));
    assert_eq!(outcome, (refused, 0));
}

/// A name that no canonical walk can build and that is not valid Unicode.
#[cfg(unix)]
fn odd_name() -> std::ffi::OsString {
    std::os::unix::ffi::OsStringExt::from_vec(b"odd-\xff".to_vec())
}

#[cfg(unix)]
#[test]
fn os5_c1_v14_synthetic_odd_name_in_each_pass() {
    // The odd file is real and regular. Only its metadata failure is made up,
    // for the first `failures` censuses.
    let run = |name: &str, state: Option<&[u8]>, failures: usize| {
        let ledger = Ledger::dense(name, 1);
        if let Some(state) = state {
            snapshot(&ledger, state);
        }
        std::fs::write(ledger.config.storage_root.join(odd_name()), b"").unwrap();
        let seen = Cell::new(0);
        let hook = move |what, path: &std::path::Path| {
            if what != Observation::CensusEntry || path.file_name() != Some(&odd_name()) {
                return None;
            }
            seen.set(seen.get() + 1);
            (seen.get() <= failures).then(|| Err(ErrorKind::PermissionDenied.into()))
        };
        hooked(hook, || restore(&ledger, |_| Ok(())))
    };
    let refused = || Err(RestorationError::Ledger(SegmentCorrupted));
    // Readable from the start: refused by tail discovery, as before C1.
    assert_eq!(run("v14-tail", None, 0), (refused(), 0));
    // Cleared before the prefix check, before full replay, and never.
    assert_eq!(run("v14-prefix", Some(b"event"), 1), (refused(), 0));
    assert_eq!(run("v14-full", None, 1), (refused(), 0));
    assert_eq!(run("v14-mismatch", Some(b"other"), 2), (refused(), 1));
    assert!(matches!(
        run("v14-never", Some(b"event"), usize::MAX),
        (Ok(RestorationSource::SnapshotAtTail { .. }), 1)
    ));
}

#[cfg(unix)]
mod odd_link {
    use super::*;

    /// A link under an odd name whose target, outside the folder, is missing.
    fn fixture(name: &str) -> (Ledger, std::path::PathBuf) {
        let ledger = Ledger::dense(name, 1);
        let target = ledger.dir.join("target");
        let link = ledger.config.storage_root.join(odd_name());
        std::os::unix::fs::symlink(&target, link).unwrap();
        (ledger, target)
    }

    #[test]
    fn os5_c1_v14_constructors_differ_once_the_target_exists() {
        let (ledger, target) = fixture("v14-link");
        assert!(crate::discover_ledger_tail(&ledger.config).is_ok());
        assert_eq!(drain(genesis(&ledger)), Ok((events(0..1), None)));
        std::fs::write(target, b"").unwrap();
        assert_eq!(drain(listed(&ledger)), Ok((events(0..1), None)));
        assert_eq!(drain(genesis(&ledger)), Err(SegmentCorrupted));
        assert_eq!(drain(after(&ledger, 0)), Err(SegmentCorrupted));
        assert_eq!(drain(listed_after(&ledger, 0)), Err(SegmentCorrupted));
    }

    #[test]
    fn os5_c1_v14_step7_full_replay_inside_one_restoration() {
        for reject_second in [false, true] {
            let (ledger, target) = fixture("v14-step7");
            // Well formed, but its state is not the ledger's.
            snapshot(&ledger, b"other");
            assert!(!target.exists());
            let created = target.clone();
            let (result, calls) = restore(&ledger, move |call| {
                if call == 1 {
                    std::fs::File::create_new(&created).unwrap();
                }
                if reject_second && call == 2 {
                    return Err(());
                }
                Ok(())
            });
            assert!(target.exists());
            assert_eq!(result, Err(RestorationError::Ledger(SegmentCorrupted)));
            assert_eq!(calls, 1);
        }
    }
}
