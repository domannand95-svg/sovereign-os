//! Slice C1 census, lookup and tail checks.
//!
//! "synthetic" in a test name means that a metadata outcome was made up by the
//! hook below. It shows how C1 handles that outcome, not that a platform or
//! allocator produced it. Every other test uses real files.
use super::*;
use crate::{discover_ledger_tail, EventType, TailDiscovery};
use std::cell::{Cell, RefCell};
use LedgerError::{
    CommittedHistoryMissing, InvalidChecksum, LsnSequenceGap, SegmentCorrupted,
    SegmentResourceRefused, UnsupportedVersion,
};

type Hook = Box<dyn FnMut(Observation, &Path) -> Option<io::Result<EntryKind>>>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Paths {
    pub(crate) live: usize,
    pub(crate) peak: usize,
    pub(crate) created: usize,
}

thread_local! {
    static PATHS: Cell<Paths> = const { Cell::new(Paths { live: 0, peak: 0, created: 0 }) };
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

pub(super) fn path_created() {
    let mut p = PATHS.get();
    p.live += 1;
    p.created += 1;
    p.peak = p.peak.max(p.live);
    PATHS.set(p);
}

pub(super) fn path_dropped() {
    let mut p = PATHS.get();
    p.live = p.live.checked_sub(1).unwrap();
    PATHS.set(p);
}

pub(super) fn synthetic(what: Observation, path: &Path) -> Option<io::Result<EntryKind>> {
    let mut hook = HOOK.take()?;
    let outcome = hook(what, path);
    HOOK.set(Some(hook));
    outcome
}

/// Runs `body`, returning its result and the C1 path counts it caused.
pub(crate) fn counting<T>(body: impl FnOnce() -> T) -> (T, Paths) {
    PATHS.set(Paths::default());
    let result = body();
    (result, PATHS.get())
}

/// Runs `body` with `hook` able to replace, or act at, any C1 observation.
pub(crate) fn hooked<T>(
    hook: impl FnMut(Observation, &Path) -> Option<io::Result<EntryKind>> + 'static,
    body: impl FnOnce() -> T,
) -> T {
    HOOK.set(Some(Box::new(hook)));
    let result = body();
    HOOK.set(None);
    result
}

/// Makes the `nth` observation of this kind on this file name fail.
pub(crate) fn failing<T>(
    what: Observation,
    name: &'static str,
    nth: usize,
    kind: io::ErrorKind,
    body: impl FnOnce() -> T,
) -> T {
    let seen = std::rc::Rc::new(Cell::new(0));
    let count = seen.clone();
    let result = hooked(
        move |w, path| {
            if w != what || path.file_name() != Some(name.as_ref()) {
                return None;
            }
            count.set(count.get() + 1);
            (count.get() == nth).then(|| Err(kind.into()))
        },
        body,
    );
    assert!(seen.get() >= nth, "the synthetic failure was never reached");
    result
}

pub(crate) fn record(lsn: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0; payload.len() + RECORD_HEADER_LEN + RECORD_CHECKSUM_LEN];
    EventRecord {
        lsn: Lsn(lsn),
        event_type: EventType::RegistryMutation,
        payload,
        checksum: 0,
    }
    .encode_into(&mut out)
    .unwrap();
    out
}

fn bad_checksum(lsn: u64) -> Vec<u8> {
    let mut bytes = record(lsn, b"event");
    *bytes.last_mut().unwrap() ^= 1;
    bytes
}

fn unknown_type(lsn: u64) -> Vec<u8> {
    let mut bytes = record(lsn, b"event");
    bytes[crate::EVENT_TYPE_OFFSET] = 0xff;
    bytes
}

/// A ledger folder whose segments and history are written directly.
pub(crate) struct Ledger {
    pub(crate) dir: PathBuf,
    pub(crate) config: LedgerConfig,
}

impl Ledger {
    pub(crate) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("os5-c1-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let config = LedgerConfig::new(dir.join("records"));
        fs::create_dir(&config.storage_root).unwrap();
        Self { dir, config }
    }

    /// `count` segments of one record each, with matching history.
    pub(crate) fn dense(name: &str, count: u64) -> Self {
        let ledger = Self::new(name);
        for lsn in 0..count {
            ledger.segment(lsn, &record(lsn, b"event"));
        }
        ledger.history(count);
        ledger
    }

    pub(crate) fn path(&self, base: u64) -> PathBuf {
        self.config.storage_root.join(format!("{base:016x}.seg"))
    }

    pub(crate) fn segment(&self, base: u64, bytes: &[u8]) {
        fs::write(self.path(base), bytes).unwrap();
    }

    pub(crate) fn history_path(&self) -> PathBuf {
        self.dir.join("records.trusted-history")
    }

    /// History entries for records `0..count`, each with payload `event`.
    pub(crate) fn history(&self, count: u64) {
        let mut bytes = Vec::new();
        for lsn in 0..count {
            bytes.extend_from_slice(blake3::hash(&record(lsn, b"event")).as_bytes());
        }
        fs::write(self.history_path(), bytes).unwrap();
    }

    fn tail(&self) -> Result<TailDiscovery, LedgerError> {
        discover_ledger_tail(&self.config)
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

/// Tail discovery as accepted at tree 1506a6bd, kept as the comparison.
fn listed_tail(config: &LedgerConfig) -> Result<TailDiscovery, LedgerError> {
    crate::segment_buffer::allowance(config.max_segment_size)?;
    let segments = enumerate_segments_strict(config)?;
    let mut tail_lsn: Option<Lsn> = None;
    let mut records_validated = 0;
    for (index, (base_lsn, path)) in segments.iter().enumerate() {
        let expected_base = match tail_lsn {
            Some(previous) => previous.next()?,
            None => Lsn(0),
        };
        if *base_lsn != expected_base {
            return Err(LsnSequenceGap);
        }
        let (segment_tail, record_count) = scan_segment_records(path, config, *base_lsn)?;
        if record_count == 0 {
            if index + 1 != segments.len() {
                return Err(SegmentCorrupted);
            }
        } else {
            tail_lsn = segment_tail;
            records_validated += record_count;
        }
    }
    crate::witness::require_all_present(config, records_validated as u64)?;
    Ok(TailDiscovery {
        tail_lsn,
        segments_scanned: segments.len(),
        records_validated,
    })
}

fn found(tail: Option<u64>, segments: usize, records: usize) -> Result<TailDiscovery, LedgerError> {
    Ok(TailDiscovery {
        tail_lsn: tail.map(Lsn),
        segments_scanned: segments,
        records_validated: records,
    })
}

#[test]
fn os5_c1_v01_valid_ledgers_match_the_listed_tail() {
    let check = |ledger: &Ledger, expected: Result<TailDiscovery, LedgerError>| {
        assert_eq!(ledger.tail(), expected);
        assert_eq!(listed_tail(&ledger.config), expected);
    };
    check(&Ledger::new("v01-empty"), found(None, 0, 0));
    let missing = Ledger::new("v01-missing");
    fs::remove_dir(&missing.config.storage_root).unwrap();
    check(&missing, found(None, 0, 0));
    check(&Ledger::dense("v01-one", 1), found(Some(0), 1, 1));
    // More than ten segments, so names pass from decimal digits to letters.
    let many = Ledger::dense("v01-many", 21);
    check(&many, found(Some(20), 21, 21));
    many.segment(21, b"");
    check(&many, found(Some(20), 22, 21));
    let empty = Ledger::new("v01-empty-genesis");
    empty.segment(0, b"");
    check(&empty, found(None, 1, 0));
    let several = Ledger::new("v01-several");
    let join = |r: std::ops::Range<u64>| r.flat_map(|n| record(n, b"event")).collect::<Vec<_>>();
    several.segment(0, &join(0..3));
    several.segment(3, &join(3..4));
    several.segment(4, &join(4..9));
    several.history(9);
    check(&several, found(Some(8), 3, 9));
    // Unrelated files and folders are still ignored.
    fs::write(several.config.storage_root.join("notes.txt"), b"x").unwrap();
    fs::create_dir(several.path(9)).unwrap();
    check(&several, found(Some(8), 3, 9));
}

#[test]
fn os5_c1_v01_missing_root_still_checks_history() {
    let ledger = Ledger::dense("v01-history", 1);
    fs::remove_dir_all(&ledger.config.storage_root).unwrap();
    assert_eq!(ledger.tail(), Err(CommittedHistoryMissing));
    assert_eq!(listed_tail(&ledger.config), Err(CommittedHistoryMissing));
    fs::write(ledger.history_path(), b"").unwrap();
    assert_eq!(ledger.tail(), found(None, 0, 0));
}

/// Base 0 holds records 0 and 1, and base 1 repeats record 1.
pub(crate) fn overlap(name: &str) -> Ledger {
    let ledger = Ledger::new(name);
    ledger.segment(0, &[record(0, b"event"), record(1, b"event")].concat());
    ledger.segment(1, &record(1, b"event"));
    ledger.history(3);
    ledger
}

#[test]
fn os5_c1_v02_overlap_reports_the_first_error_in_walk_order() {
    let check = |name: &str, base2: Option<Vec<u8>>, history: u64, expected| {
        let ledger = overlap(&format!("v02-{name}"));
        if let Some(bytes) = base2 {
            ledger.segment(2, &bytes);
        }
        ledger.history(history);
        assert_eq!(listed_tail(&ledger.config), Err(LsnSequenceGap), "{name}");
        assert_eq!(ledger.tail(), Err(expected), "{name}");
    };
    let good = || record(2, b"event");
    check("valid", Some(good()), 3, LsnSequenceGap);
    check("absent", None, 3, LsnSequenceGap);
    check("wrong-lsn", Some(record(5, b"event")), 3, LsnSequenceGap);
    check("empty", Some(vec![]), 3, SegmentCorrupted);
    check("cut-off", Some(good()[..9].to_vec()), 3, SegmentCorrupted);
    check("oversized", Some(vec![0; 16_385]), 3, SegmentCorrupted);
    check("no-history", Some(good()), 2, SegmentCorrupted);
    check(
        "other-history",
        Some(record(2, b"other")),
        3,
        SegmentCorrupted,
    );
    check("unknown-type", Some(unknown_type(2)), 3, UnsupportedVersion);
    check("bad-checksum", Some(bad_checksum(2)), 3, InvalidChecksum);
    let ledger = overlap("v02-directory");
    fs::create_dir(ledger.path(2)).unwrap();
    assert_eq!(listed_tail(&ledger.config), Err(LsnSequenceGap));
    assert_eq!(ledger.tail(), Err(LsnSequenceGap));
}

#[test]
fn os5_c1_v02_synthetic_overlap_census_failures() {
    let ledger = overlap("v02-census");
    ledger.segment(2, &record(2, b"event"));
    for (kind, expected) in [
        (io::ErrorKind::PermissionDenied, SegmentCorrupted),
        (io::ErrorKind::OutOfMemory, SegmentResourceRefused),
    ] {
        let name = "0000000000000002.seg";
        let result = failing(Observation::CensusEntry, name, 1, kind, || ledger.tail());
        assert_eq!(result, Err(expected));
    }
}

#[test]
fn os5_c1_v02_refusals_that_do_not_change() {
    let check = |ledger: &Ledger, expected: LedgerError| {
        assert_eq!(listed_tail(&ledger.config), Err(expected));
        assert_eq!(ledger.tail(), Err(expected));
    };
    let gap = Ledger::dense("v02-gap", 3);
    fs::remove_file(gap.path(1)).unwrap();
    check(&gap, LsnSequenceGap);
    gap.segment(0, &bad_checksum(0));
    check(&gap, InvalidChecksum);
    let middle = Ledger::dense("v02-middle", 3);
    middle.segment(1, b"");
    check(&middle, SegmentCorrupted);
    for name in ["old.seg", "000000000000000A.seg", "0000000000000003.SEG"] {
        let ledger = Ledger::dense("v02-name", 1);
        ledger.segment(0, &bad_checksum(0));
        fs::write(ledger.config.storage_root.join(name), b"").unwrap();
        check(&ledger, SegmentCorrupted);
    }
    // Short history fails on a record. Surplus history fails at the final count.
    let history = Ledger::dense("v02-history", 3);
    history.history(2);
    check(&history, SegmentCorrupted);
    history.history(4);
    check(&history, CommittedHistoryMissing);
    fs::remove_file(history.history_path()).unwrap();
    check(&history, SegmentCorrupted);
    fs::create_dir(history.history_path()).unwrap();
    check(&history, SegmentCorrupted);
}

#[test]
fn os5_c1_v02_synthetic_metadata_failures_come_first() {
    use io::ErrorKind::{OutOfMemory, PermissionDenied};
    use Observation::{CensusEntry, CensusRoot, Lookup};
    let plain = || Ledger::dense("v02-order", 3);
    let missing = || {
        let ledger = plain();
        fs::remove_file(ledger.path(1)).unwrap();
        ledger
    };
    let checksum = || {
        let ledger = plain();
        ledger.segment(0, &bad_checksum(0));
        ledger
    };
    let version = || {
        let ledger = plain();
        ledger.segment(0, &unknown_type(0));
        ledger
    };
    type Make<'a> = &'a dyn Fn() -> Ledger;
    let rows: [(Make, Observation, &'static str); 7] = [
        (&plain, CensusEntry, "0000000000000001.seg"),
        (&plain, CensusEntry, "0000000000000002.seg"),
        (&missing, Lookup, "0000000000000001.seg"),
        (&checksum, CensusEntry, "0000000000000001.seg"),
        (&plain, CensusRoot, "records"),
        (&checksum, Lookup, "0000000000000000.seg"),
        (&version, Lookup, "0000000000000000.seg"),
    ];
    for (make, what, name) in rows {
        let ledger = make();
        for (kind, expected) in [
            (PermissionDenied, SegmentCorrupted),
            (OutOfMemory, SegmentResourceRefused),
        ] {
            let result = failing(what, name, 1, kind, || ledger.tail());
            assert_eq!(result, Err(expected), "{what:?} {name} {kind:?}");
        }
    }
}

#[test]
fn os5_c1_v02_synthetic_newly_refused_cases() {
    use io::ErrorKind::{NotFound, PermissionDenied};
    use Observation::{CensusEntry, CensusRoot, Lookup};
    // N2 and N4: an entry the ledger does not need, unreadable or gone.
    let ledger = Ledger::dense("v02-n2", 2);
    ledger.segment(2, b"");
    let accepted = found(Some(1), 3, 2);
    assert_eq!(ledger.tail(), accepted);
    let last = "0000000000000002.seg";
    for kind in [PermissionDenied, NotFound] {
        let result = failing(CensusEntry, last, 1, kind, || ledger.tail());
        assert_eq!(result, Err(SegmentCorrupted));
    }
    // N6: the extra lookup, for a needed segment and for the empty last one.
    for name in ["0000000000000001.seg", last] {
        let result = failing(Lookup, name, 1, PermissionDenied, || ledger.tail());
        assert_eq!(result, Err(SegmentCorrupted));
    }
    assert_eq!(ledger.tail(), accepted);
    // N3: an unreadable root with no history.
    let empty = Ledger::new("v02-n3");
    let result = failing(CensusRoot, "records", 1, PermissionDenied, || empty.tail());
    assert_eq!(result, Err(SegmentCorrupted));
    let result = failing(CensusRoot, "records", 1, NotFound, || empty.tail());
    assert_eq!(result, found(None, 0, 0));
    // An unreadable entry that does not claim a segment name is still ignored.
    let notes = Ledger::dense("v02-notes", 1);
    fs::write(notes.config.storage_root.join("notes.txt"), b"").unwrap();
    let result = failing(CensusEntry, "notes.txt", 1, PermissionDenied, || {
        notes.tail()
    });
    assert_eq!(result, found(Some(0), 1, 1));
}

fn locate(ledger: &Ledger, base: u64) -> Result<PathBuf, LedgerError> {
    SegmentWalk { remaining: 1 }
        .locate(&ledger.config, Lsn(base))
        .map(|path| path.to_path_buf())
}

#[test]
fn os5_c1_v10_lookup_of_real_entries() {
    let ledger = Ledger::dense("v10-real", 1);
    assert_eq!(locate(&ledger, 0), Ok(ledger.path(0)));
    assert_eq!(locate(&ledger, 1), Err(LsnSequenceGap));
    fs::create_dir(ledger.path(1)).unwrap();
    assert_eq!(locate(&ledger, 1), Err(LsnSequenceGap));
    fs::remove_dir_all(&ledger.config.storage_root).unwrap();
    assert_eq!(locate(&ledger, 0), Err(SegmentCorrupted));
    assert_eq!(
        SegmentWalk::census(&ledger.config).err(),
        Some(SegmentCorrupted)
    );
}

#[test]
fn os5_c1_v10_synthetic_lookup_classification() {
    use io::ErrorKind::{NotFound, Other, OutOfMemory, PermissionDenied};
    use Observation::{Lookup, LookupLeaf, LookupRoot};
    let ledger = Ledger::new("v10-synthetic");
    type Outcome = Result<EntryKind, io::ErrorKind>;
    let run = |follow: Outcome, leaf: Outcome, root: Outcome| {
        let hook = move |what, _: &Path| {
            let outcome = match what {
                Lookup => follow,
                LookupLeaf => leaf,
                LookupRoot => root,
                _ => unreachable!(),
            };
            Some(outcome.map_err(Into::into))
        };
        hooked(hook, || locate(&ledger, 0)).err()
    };
    let (file, dir) = (Ok(EntryKind::File), Ok(EntryKind::Directory));
    let gone = Err(NotFound);
    assert_eq!(run(file, gone, gone), None);
    assert_eq!(run(dir, gone, gone), Some(LsnSequenceGap));
    assert_eq!(run(Ok(EntryKind::Other), gone, gone), Some(LsnSequenceGap));
    assert_eq!(run(gone, gone, dir), Some(LsnSequenceGap));
    assert_eq!(run(gone, file, dir), Some(SegmentCorrupted));
    assert_eq!(run(gone, gone, file), Some(SegmentCorrupted));
    assert_eq!(run(gone, gone, gone), Some(SegmentCorrupted));
    for kind in [PermissionDenied, Other] {
        assert_eq!(run(Err(kind), gone, dir), Some(SegmentCorrupted));
        assert_eq!(run(gone, Err(kind), dir), Some(SegmentCorrupted));
        assert_eq!(run(gone, gone, Err(kind)), Some(SegmentCorrupted));
    }
    let memory = Err(OutOfMemory);
    assert_eq!(run(memory, gone, dir), Some(SegmentResourceRefused));
    assert_eq!(run(gone, memory, dir), Some(SegmentResourceRefused));
    assert_eq!(run(gone, gone, memory), Some(SegmentResourceRefused));
}

#[test]
fn os5_c1_v09_tail_owns_one_segment_path_at_a_time() {
    for count in [1, 21, 2_000] {
        let ledger = Ledger::dense("v09-tail", count);
        let (result, paths) = counting(|| ledger.tail());
        let n = count as usize;
        assert_eq!(result, found(Some(count - 1), n, n));
        // Each segment is listed once and located once.
        assert_eq!((paths.peak, paths.live, paths.created), (1, 0, 2 * n));
    }
    // A failure before any path exists has a peak of zero.
    let ledger = Ledger::dense("v09-errors", 3);
    let (result, paths) = counting(|| {
        let denied = io::ErrorKind::PermissionDenied;
        failing(Observation::CensusRoot, "records", 1, denied, || {
            ledger.tail()
        })
    });
    assert_eq!(result, Err(SegmentCorrupted));
    assert_eq!(paths, Paths::default());
    ledger.segment(1, &bad_checksum(1));
    let (result, paths) = counting(|| ledger.tail());
    assert_eq!(result, Err(InvalidChecksum));
    assert_eq!((paths.peak, paths.live), (1, 0));
    fs::remove_file(ledger.path(1)).unwrap();
    let (result, paths) = counting(|| ledger.tail());
    assert_eq!(result, Err(LsnSequenceGap));
    assert_eq!((paths.peak, paths.live), (1, 0));
    fs::write(ledger.config.storage_root.join("bad.seg"), b"").unwrap();
    let (result, paths) = counting(|| ledger.tail());
    assert_eq!(result, Err(SegmentCorrupted));
    assert_eq!((paths.peak, paths.live), (1, 0));
}

#[cfg(unix)]
mod links {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn os5_c1_v10_real_links() {
        // N1: a link that claims a segment name but cannot be followed.
        for (name, target) in [
            ("0000000000000001.seg", "gone"),
            ("old.seg", "gone"),
            ("0000000000000001.seg", "0000000000000001.seg"),
        ] {
            let ledger = Ledger::dense("v10-links", 1);
            symlink(target, ledger.config.storage_root.join(name)).unwrap();
            assert_eq!(listed_tail(&ledger.config), found(Some(0), 1, 1));
            assert_eq!(ledger.tail(), Err(SegmentCorrupted));
        }
        // A broken link under another name is still ignored.
        let ledger = Ledger::dense("v10-other", 1);
        symlink("gone", ledger.config.storage_root.join("notes")).unwrap();
        assert_eq!(ledger.tail(), found(Some(0), 1, 1));
        // The lookup itself tells a broken link from an absent name.
        symlink("gone", ledger.path(1)).unwrap();
        assert_eq!(locate(&ledger, 1), Err(SegmentCorrupted));
        // A link to a regular file is counted, then rejected by the reader.
        fs::remove_file(ledger.path(1)).unwrap();
        fs::write(ledger.dir.join("elsewhere"), record(1, b"event")).unwrap();
        symlink(ledger.dir.join("elsewhere"), ledger.path(1)).unwrap();
        ledger.history(2);
        assert_eq!(locate(&ledger, 1), Ok(ledger.path(1)));
        assert_eq!(listed_tail(&ledger.config), Err(SegmentCorrupted));
        assert_eq!(ledger.tail(), Err(SegmentCorrupted));
    }

    #[test]
    fn os5_c1_v02_real_links_come_before_later_errors() {
        let check = |ledger: &Ledger, today| {
            assert_eq!(listed_tail(&ledger.config), Err(today));
            assert_eq!(ledger.tail(), Err(SegmentCorrupted));
        };
        let needed = Ledger::dense("v02-link-needed", 3);
        fs::remove_file(needed.path(1)).unwrap();
        symlink("gone", needed.path(1)).unwrap();
        check(&needed, LsnSequenceGap);
        needed.segment(0, &bad_checksum(0));
        check(&needed, InvalidChecksum);
        let last = Ledger::dense("v02-link-last", 3);
        fs::remove_file(last.path(2)).unwrap();
        symlink("gone", last.path(2)).unwrap();
        check(&last, CommittedHistoryMissing);
        let linked = overlap("v02-link-overlap");
        fs::write(linked.dir.join("elsewhere"), record(2, b"event")).unwrap();
        symlink(linked.dir.join("elsewhere"), linked.path(2)).unwrap();
        check(&linked, LsnSequenceGap);
    }

    #[test]
    fn os5_c1_v02_linked_roots() {
        let violation = Err(LedgerError::WriteViolation);
        // A linked root with a readable folder: unchanged until an entry in it
        // cannot be classified.
        let ledger = Ledger::dense("v02-root", 1);
        let mut config = ledger.config.clone();
        config.storage_root = ledger.dir.join("alias");
        symlink(&ledger.config.storage_root, &config.storage_root).unwrap();
        fs::copy(
            ledger.history_path(),
            ledger.dir.join("alias.trusted-history"),
        )
        .unwrap();
        assert_eq!(listed_tail(&config), violation);
        assert_eq!(discover_ledger_tail(&config), violation);
        symlink("gone", ledger.path(1)).unwrap();
        assert_eq!(listed_tail(&config), violation);
        assert_eq!(discover_ledger_tail(&config), Err(SegmentCorrupted));
        // A link to a missing folder is unchanged.
        config.storage_root = ledger.dir.join("dangling");
        symlink("gone", &config.storage_root).unwrap();
        assert_eq!(listed_tail(&config), violation);
        assert_eq!(discover_ledger_tail(&config), violation);
        // A looping root. Record how this platform reports it first.
        config.storage_root = ledger.dir.join("loop");
        symlink("loop", &config.storage_root).unwrap();
        assert!(config.storage_root.is_symlink());
        let kind = fs::metadata(&config.storage_root).unwrap_err().kind();
        println!("looping root metadata: {kind:?}");
        assert_ne!(kind, io::ErrorKind::NotFound);
        assert_ne!(kind, io::ErrorKind::OutOfMemory);
        assert_eq!(listed_tail(&config), violation);
        assert_eq!(discover_ledger_tail(&config), Err(SegmentCorrupted));
    }
}
