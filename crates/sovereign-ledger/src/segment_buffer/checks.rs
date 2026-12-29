use super::*;
use crate::domain_integration::{LedgerEventMapper, MappedLedgerWrite};
use crate::{
    discover_ledger_tail, initialize_from_snapshot_or_replay, write_snapshot_with_root,
    EventRecord, EventType, LedgerAppendEngine, LedgerConfig, Lsn, ReplayIterator,
    RestorationError, RestorationSource,
};
use sovereign_core_asm::state::{StateCoordinate, StateVector};
use std::{
    cell::{Cell, RefCell},
    fs,
    io::{Seek, Write},
    path::PathBuf,
};

#[derive(Default, Clone, Copy)]
struct Trace {
    limit: Option<usize>,
    deny: usize,
    attempts: usize,
    allocations: usize,
    fail: usize,
    live: usize,
    peak: usize,
    releases: usize,
}

thread_local! {
    static TRACE: Cell<Option<Trace>> = const { Cell::new(None) };
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// Off unless an os5_re test turns it on. Notes each request in order, as
/// (size, already held), and can make the real file longer at a chosen request.
#[derive(Default)]
struct Watch {
    path: PathBuf,
    steps: Vec<(usize, Vec<u8>)>,
    requests: Vec<(usize, usize)>,
    growth: Vec<(usize, io::Result<(u64, u64)>)>,
}

/// Appends through a second handle. Returns the length before and after.
fn append(path: &Path, bytes: &[u8]) -> io::Result<(u64, u64)> {
    let mut file = fs::OpenOptions::new().append(true).open(path)?;
    let before = file.metadata()?.len();
    file.write_all(bytes)?;
    Ok((before, file.metadata()?.len()))
}

/// Runs inside the reader, so it keeps any error for the test and never panics.
fn watch(size: usize, resident: usize) {
    let _ = WATCH.try_with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            if let Some(w) = slot.as_mut() {
                w.requests.push((size, resident));
                let now = w.requests.len();
                for (at, bytes) in &w.steps {
                    if *at == now {
                        w.growth.push((now, append(&w.path, bytes)));
                    }
                }
            }
        }
    });
}

fn start(trace: Trace) {
    TRACE.set(Some(trace));
}

fn trace() -> Trace {
    TRACE.get().unwrap()
}

pub(super) fn budget(normal: usize) -> usize {
    TRACE
        .get()
        .and_then(|t| t.limit)
        .unwrap_or(normal)
        .min(normal)
}

pub(super) fn reserve(size: usize, resident: usize) -> Result<(), LedgerError> {
    if let Some(mut t) = TRACE.get() {
        assert_eq!(t.live, resident);
        t.attempts += 1;
        if t.attempts == t.deny {
            TRACE.set(Some(t));
            return Err(SegmentResourceRefused);
        }
        t.live += size;
        t.peak = t.peak.max(t.live);
        TRACE.set(Some(t));
    }
    watch(size, resident);
    Ok(())
}

pub(super) fn fail_allocation() -> bool {
    if let Some(mut t) = TRACE.get() {
        t.allocations += 1;
        TRACE.set(Some(t));
        return t.allocations == t.fail;
    }
    false
}

pub(super) fn release(size: usize) {
    if let Some(mut t) = TRACE.get() {
        if size != 0 {
            t.live = t.live.checked_sub(size).unwrap();
            t.releases += 1;
            TRACE.set(Some(t));
        }
    }
}

struct Ledger(LedgerConfig);
impl Ledger {
    fn new(name: &str, payloads: &[&[u8]]) -> Self {
        let dir = std::env::temp_dir().join(format!("os5-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let ledger = Self(LedgerConfig::new(dir.join("records")));
        let mut writer = LedgerAppendEngine::bootstrap(ledger.0.clone()).unwrap();
        for payload in payloads {
            writer.append(EventType::RegistryMutation, payload).unwrap();
        }
        writer.flush().unwrap();
        ledger
    }
}
impl Drop for Ledger {
    fn drop(&mut self) {
        fs::remove_dir_all(self.0.storage_root.parent().unwrap()).unwrap();
    }
}

#[test]
fn os5_v01_capacity_and_allocation_error() {
    start(Trace::default());
    let mut reader = SegmentBuffer::new(19).unwrap();
    reader.fill(&mut &b"hello"[..], 7).unwrap();
    assert_eq!(&*reader, b"hello");
    assert_eq!(reader.block.bytes.capacity(), 7);
    assert_eq!(reader.block.charge, 7);
    assert_eq!(trace().live, 7);
    reader.release();
    assert_eq!(trace().live, 0);
    start(Trace {
        fail: 1,
        ..Trace::default()
    });
    reader.fill(&mut io::empty(), 0).unwrap();
    assert_eq!(trace().allocations, 0);
    assert_eq!(reader.fill(&mut &b"x"[..], 1), Err(SegmentResourceRefused));
    assert_eq!((trace().peak, trace().live, trace().releases), (1, 0, 1));
}

#[test]
fn os5_v02_terminal_successor_refusal() {
    let ledger = Ledger::new("v2", &[b"first", b"second"]);
    start(Trace {
        deny: 2,
        ..Trace::default()
    });
    let mut it = ReplayIterator::bootstrap(ledger.0.clone(), Lsn(0)).unwrap();
    assert_eq!(it.next_record().unwrap().unwrap().payload, b"first");
    assert!(matches!(
        it.next_record(),
        Some(Err(SegmentResourceRefused))
    ));
    assert!(it.next_record().is_none());
    assert_eq!(
        (
            trace().attempts,
            trace().allocations,
            trace().releases,
            trace().live
        ),
        (2, 1, 1, 0)
    );
}

#[test]
fn os5_v03_release_before_successor() {
    let ledger = Ledger::new("v3", &[b"first", b"second"]);
    let largest = crate::config::MAX_RECORD_OVERHEAD + 6;
    start(Trace {
        limit: Some(largest + PROBE),
        ..Trace::default()
    });
    let mut it = ReplayIterator::bootstrap(ledger.0.clone(), Lsn(0)).unwrap();
    assert_eq!(it.next_record().unwrap().unwrap().payload, b"first");
    assert_eq!(trace().live, largest - 1);
    assert_eq!(it.next_record().unwrap().unwrap().payload, b"second");
    assert_eq!((trace().peak, trace().releases), (largest, 1));
    assert!(it.next_record().is_none());
    assert_eq!((trace().live, trace().releases), (0, 2));
}

#[test]
fn os5_v04_short_interrupted_growth_and_probe() {
    struct Short(&'static [u8], bool);
    impl Read for Short {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.0.read(&mut out[..1])
        }
    }
    start(Trace::default());
    let mut reader = SegmentBuffer::new(7).unwrap();
    reader.fill(&mut Short(b"abcdefg", false), 0).unwrap();
    assert_eq!(&*reader, b"abcdefg");
    assert_eq!(
        (trace().allocations, trace().peak, trace().live),
        (4, 4 + 7, 7)
    );
    reader.release();
    assert_eq!(trace().live, 0);
    assert_eq!(reader.fill(&mut &b"abcdefgh"[..], 7), Err(SegmentCorrupted));
    assert_eq!(trace().live, 0);
}

#[test]
fn os5_v05_growth_denial_and_allocation_failure() {
    for (deny, fail, peak) in [(2, 0, 2), (0, 2, 6)] {
        start(Trace {
            deny,
            fail,
            ..Trace::default()
        });
        let mut reader = SegmentBuffer::new(5).unwrap();
        assert_eq!(
            reader.fill(&mut &b"abcde"[..], 2),
            Err(SegmentResourceRefused)
        );
        assert!(reader.is_empty());
        assert_eq!((trace().live, trace().peak, trace().attempts), (0, peak, 2));
        assert_eq!(trace().releases, trace().allocations);
    }
}

struct Mapper;
impl LedgerEventMapper for Mapper {
    type Error = ();
    fn map<'a>(&self, event: &EventRecord<'a>) -> Result<MappedLedgerWrite<'a>, ()> {
        Ok(MappedLedgerWrite::new(
            StateCoordinate::new(7).unwrap(),
            event.payload,
        ))
    }
}

fn checkpoint(cfg: &LedgerConfig) {
    let mut state = StateVector::new();
    state
        .write(StateCoordinate::new(7).unwrap(), b"first")
        .unwrap();
    write_snapshot_with_root(cfg, Lsn(0), &state).unwrap();
}

// Each append publishes one segment. Count each opening, including repeated
// visits to the same segment, and refuse exactly once. Fallback would run on.
fn refused(cfg: &LedgerConfig, deny: usize) {
    start(Trace {
        deny,
        ..Trace::default()
    });
    assert!(matches!(
        initialize_from_snapshot_or_replay(cfg, Mapper),
        Err(RestorationError::Ledger(SegmentResourceRefused))
    ));
    assert_eq!(
        (trace().attempts, trace().releases, trace().live),
        (deny, deny - 1, 0)
    );
}

#[test]
fn os5_v06_tail_refusal() {
    let ledger = Ledger::new("v6", &[b"first"]);
    checkpoint(&ledger.0);
    assert_eq!(
        discover_ledger_tail(&ledger.0).unwrap().tail_lsn,
        Some(Lsn(0))
    );
    start(Trace {
        deny: 1,
        ..Trace::default()
    });
    assert_eq!(discover_ledger_tail(&ledger.0), Err(SegmentResourceRefused));
    refused(&ledger.0, 1);
}

#[test]
fn os5_v07_prefix_refusal() {
    let ledger = Ledger::new("v7", &[b"first"]);
    checkpoint(&ledger.0);
    assert!(matches!(
        initialize_from_snapshot_or_replay(&ledger.0, Mapper)
            .unwrap()
            .source,
        RestorationSource::SnapshotAtTail { .. }
    ));
    refused(&ledger.0, 2); // tail, then prefix
}

#[test]
fn os5_v08_delta_refusal() {
    let ledger = Ledger::new("v8", &[b"first", b"second", b"third"]);
    checkpoint(&ledger.0);
    assert!(matches!(
        initialize_from_snapshot_or_replay(&ledger.0, Mapper)
            .unwrap()
            .source,
        RestorationSource::SnapshotWithDeltas {
            deltas_applied: 2,
            ..
        }
    ));
    refused(&ledger.0, 6); // three tail, one prefix, checkpoint, first delta
    refused(&ledger.0, 7); // after first delta has been applied
}

#[test]
fn os5_v09_full_replay_refusal() {
    let ledger = Ledger::new("v9", &[b"first", b"second"]);
    assert!(matches!(
        initialize_from_snapshot_or_replay(&ledger.0, Mapper)
            .unwrap()
            .source,
        RestorationSource::FullReplay { final_lsn: Lsn(1) }
    ));
    refused(&ledger.0, 4); // two tail, one applied, then successor
}

#[test]
fn os5_v12_checkpoint_rewind_sequence_and_witness() {
    let ledger = Ledger::new("v12", &[b"first", b"second", b"third"]);
    let cfg = &ledger.0;
    let genesis = initialize_from_snapshot_or_replay(cfg, Mapper).unwrap();
    checkpoint(cfg);
    let restored = initialize_from_snapshot_or_replay(cfg, Mapper).unwrap();
    assert_eq!(genesis.state, restored.state);
    assert_eq!(
        restored
            .state
            .get(StateCoordinate::new(7).unwrap())
            .read_bytes(),
        b"third"
    );
    assert_eq!(restored.final_lsn, Some(Lsn(2)));
    let mut it = ReplayIterator::from_checkpoint_lsn(cfg.clone(), Lsn(0)).unwrap();
    for (lsn, expected) in [(1, &b"second"[..]), (2, &b"third"[..])] {
        let record = it.next_record().unwrap().unwrap();
        assert_eq!((record.lsn, record.payload), (Lsn(lsn), expected));
        assert_eq!(record.event_type, EventType::RegistryMutation);
    }
    assert!(it.next_record().is_none());
    assert!(ReplayIterator::from_checkpoint_lsn(cfg.clone(), Lsn(2))
        .unwrap()
        .next_record()
        .is_none());
    let witness = cfg.storage_root.with_file_name("records.trusted-history");
    let mut digests = fs::read(&witness).unwrap();
    digests[32] ^= 1;
    fs::write(witness, digests).unwrap();
    assert!(matches!(
        ReplayIterator::from_checkpoint_lsn(cfg.clone(), Lsn(0)),
        Err(SegmentCorrupted)
    ));
}

#[test]
fn os5_v13_empty_ledger_configuration_boundary() {
    let mut ledger = Ledger::new("v13", &[]);
    let cfg = &mut ledger.0;
    start(Trace::default());
    cfg.max_segment_size = isize::MAX as usize;
    assert_eq!(allowance(cfg.max_segment_size), Ok(usize::MAX));
    assert_eq!(discover_ledger_tail(cfg).unwrap().tail_lsn, None);
    assert!(ReplayIterator::bootstrap(cfg.clone(), Lsn(0))
        .unwrap()
        .next_record()
        .is_none());
    assert!(matches!(
        ReplayIterator::from_checkpoint_lsn(cfg.clone(), Lsn(0)),
        Err(LedgerError::LsnSequenceGap)
    ));
    assert!(LedgerAppendEngine::bootstrap(cfg.clone()).is_ok());
    assert!(matches!(
        initialize_from_snapshot_or_replay(cfg, Mapper)
            .unwrap()
            .source,
        RestorationSource::Empty
    ));
    cfg.max_segment_size += 1;
    assert_eq!(discover_ledger_tail(cfg), Err(SegmentResourceRefused));
    assert!(matches!(
        ReplayIterator::bootstrap(cfg.clone(), Lsn(0)),
        Err(SegmentResourceRefused)
    ));
    assert!(matches!(
        ReplayIterator::from_checkpoint_lsn(cfg.clone(), Lsn(0)),
        Err(SegmentResourceRefused)
    ));
    assert!(matches!(
        LedgerAppendEngine::bootstrap(cfg.clone()),
        Err(SegmentResourceRefused)
    ));
    assert!(matches!(
        initialize_from_snapshot_or_replay(cfg, Mapper),
        Err(RestorationError::Ledger(SegmentResourceRefused))
    ));
    assert_eq!(trace().attempts, 0);
    assert_eq!(fs::read_dir(&cfg.storage_root).unwrap().count(), 0);
}

/// A fresh recorder for one read. Create it before the reader, so that the
/// reader's buffers are released first. Clearing only empties the two slots.
struct Watched;
impl Watched {
    fn start(path: &Path, steps: Vec<(usize, Vec<u8>)>) -> Self {
        assert_eq!(TRACE.get().map_or(0, |t| t.live), 0);
        let guard = Self;
        start(Trace::default());
        WATCH.set(Some(Watch {
            path: path.into(),
            steps,
            ..Watch::default()
        }));
        guard
    }

    /// Prints and compares everything recorded for one finished read.
    fn check(
        &self,
        case: &str,
        requests: &[(usize, usize)],
        peak: usize,
        growth: &[(usize, u64, u64)],
        lengths: (u64, u64),
        position: Option<u64>,
    ) {
        let seen = WATCH.with_borrow_mut(|w| std::mem::take(w.as_mut().unwrap()));
        let grown: Vec<_> = seen
            .growth
            .into_iter()
            .map(|(at, result)| {
                let (before, after) = result.unwrap();
                (at, before, after)
            })
            .collect();
        let last = fs::symlink_metadata(&seen.path).unwrap().len();
        let position = position.map_or("not observable".into(), |n| n.to_string());
        println!(
            "{case}: initial {}, final {last}, requests (size, held) {:?}, allocations {}, peak {}, growth (request, before, after) {grown:?}, position: {position}",
            lengths.0, seen.requests, trace().allocations, trace().peak
        );
        assert_eq!(seen.requests, requests);
        assert_eq!(trace().attempts, requests.len());
        assert_eq!(trace().allocations, requests.len());
        assert_eq!(trace().peak, peak);
        assert_eq!(grown, growth);
        assert_eq!(last, lengths.1);
    }
}
impl Drop for Watched {
    fn drop(&mut self) {
        let _ = TRACE.try_with(|t| t.set(None));
        let _ = WATCH.try_with(|w| w.try_borrow_mut().map(|mut w| *w = None));
    }
}

const LIMIT: usize = 16_384;

/// A regular file of this length that can be opened and read.
fn ready(path: &Path, len: u64) {
    let meta = fs::symlink_metadata(path).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.len(), len);
    File::open(path).unwrap().read_exact(&mut [0]).unwrap();
}

/// One record that the ledger's own writer made exactly as long as the limit.
fn full(name: &str) -> (Ledger, PathBuf, Vec<u8>) {
    let mut ledger = Ledger::new(name, &[]);
    assert_eq!(ledger.0.max_segment_size, LIMIT);
    ledger.0.max_record_payload_size = LIMIT - crate::config::MAX_RECORD_OVERHEAD;
    let payload = vec![42; ledger.0.max_record_payload_size];
    LedgerAppendEngine::bootstrap(ledger.0.clone())
        .unwrap()
        .append(EventType::RegistryMutation, &payload)
        .unwrap();
    let path = ledger.0.storage_root.join("0000000000000000.seg");
    ready(&path, LIMIT as u64);
    (ledger, path, payload)
}

#[test]
fn os5_re1_oversized_segments_request_nothing() {
    let (ledger, path, _) = full("re1");
    let cfg = &ledger.0;
    let refused = |kind: &str, len: u64| {
        type Read<'a> = &'a dyn Fn() -> Result<(), LedgerError>;
        let load: Read = &|| SegmentBuffer::new(LIMIT)?.load(&path);
        let tail: Read = &|| discover_ledger_tail(cfg).map(|_| ());
        let replay: Read = &|| ReplayIterator::bootstrap(cfg.clone(), Lsn(0)).map(|_| ());
        for (way, read) in [("load", load), ("tail", tail), ("replay", replay)] {
            ready(&path, len);
            let watched = Watched::start(&path, vec![]);
            assert_eq!(read(), Err(SegmentCorrupted));
            let case = format!("RE1 {kind} {way}");
            watched.check(&case, &[], 0, &[], (len, len), None);
        }
    };
    append(&path, b"!").unwrap();
    refused("ordinary", LIMIT as u64 + 1);

    fs::remove_file(&path).unwrap();
    let file = File::create_new(&path).unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        assert!(std::process::Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(&path)
            .status()
            .unwrap()
            .success());
        // FILE_ATTRIBUTE_SPARSE_FILE, confirmed before the length is set.
        let attributes = fs::symlink_metadata(&path).unwrap().file_attributes();
        println!("RE1 sparse attribute {}", attributes & 0x200);
        assert_eq!(attributes & 0x200, 0x200);
    }
    file.set_len(1 << 30).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let blocks = file.metadata().unwrap().blocks();
        println!("RE1 sparse blocks {blocks}");
        assert_eq!(blocks, 0);
    }
    drop(file);
    refused("sparse", 1 << 30);
}

#[test]
fn os5_re2_largest_segment_and_peak() {
    let (ledger, path, payload) = full("re2");
    let len = LIMIT as u64;
    {
        ready(&path, len);
        let watched = Watched::start(&path, vec![]);
        let tail = discover_ledger_tail(&ledger.0).unwrap();
        assert_eq!(
            (tail.tail_lsn, tail.segments_scanned, tail.records_validated),
            (Some(Lsn(0)), 1, 1)
        );
        assert_eq!(trace().live, 0);
        watched.check("RE2 tail", &[(LIMIT, 0)], LIMIT, &[], (len, len), None);
    }
    ready(&path, len);
    let watched = Watched::start(&path, vec![]);
    let mut it = ReplayIterator::bootstrap(ledger.0.clone(), Lsn(0)).unwrap();
    assert_eq!(it.next_record().unwrap().unwrap().payload, payload);
    assert_eq!(trace().live, LIMIT);
    assert!(it.next_record().is_none());
    drop(it);
    assert_eq!(trace().live, 0);
    watched.check("RE2 replay", &[(LIMIT, 0)], LIMIT, &[], (len, len), None);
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
fn os5_re3_segment_grows_during_read() {
    let limit = LIMIT as u64;
    {
        let (_ledger, path, _) = full("re3a");
        let bytes = fs::read(&path).unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_len(limit - 1).unwrap();
        drop(file);
        ready(&path, limit - 1);
        let watched = Watched::start(&path, vec![(1, vec![bytes[LIMIT - 1]])]);
        let mut reader = SegmentBuffer::new(LIMIT).unwrap();
        reader.load(&path).unwrap();
        assert_eq!(&*reader, bytes);
        assert_eq!(trace().live, LIMIT);
        drop(reader);
        assert_eq!(trace().live, 0);
        watched.check(
            "RE3a load",
            &[(LIMIT - 1, 0), (LIMIT, LIMIT - 1)],
            2 * LIMIT - 1,
            &[(1, limit - 1, limit)],
            (limit - 1, limit),
            None,
        );
    }

    let half = LIMIT / 2;
    let (first, last) = (half as u64, half as u64 + 1 + (1 << 20));
    let requests = [(half, 0), (LIMIT, half)];
    let growth = [(1, first, first + 1), (2, first + 1, last)];
    let steps = || vec![(1, vec![1]), (2, vec![2; 1 << 20])];
    for (case, inner) in [("RE3b load", false), ("RE3c fill", true)] {
        let ledger = Ledger::new("re3", &[]);
        let path = ledger.0.storage_root.join("0000000000000000.seg");
        fs::write(&path, vec![0; half]).unwrap();
        ready(&path, first);
        let watched = Watched::start(&path, steps());
        let mut reader = SegmentBuffer::new(LIMIT).unwrap();
        let mut position = None;
        if inner {
            let mut file = File::open(&path).unwrap();
            let initial = file.metadata().unwrap().len();
            assert_eq!(initial, first);
            let mut input = Through {
                file: &file,
                reads: vec![],
            };
            let result = reader.fill(&mut input, initial as usize);
            println!("{case}: reads {:?}", input.reads);
            assert_eq!(result, Err(SegmentCorrupted));
            let total: usize = input.reads.into_iter().map(|n| n.unwrap()).sum();
            assert_eq!(total, LIMIT + 1);
            position = Some(file.stream_position().unwrap());
            assert_eq!(position, Some(limit + 1));
        } else {
            assert_eq!(reader.load(&path), Err(SegmentCorrupted));
        }
        assert!(reader.is_empty());
        assert_eq!(trace().live, 0);
        drop(reader);
        let lengths = (first, last);
        watched.check(case, &requests, half + LIMIT, &growth, lengths, position);
    }
}
