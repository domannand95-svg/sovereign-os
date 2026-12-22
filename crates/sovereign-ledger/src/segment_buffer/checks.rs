use super::*;
use crate::domain_integration::{LedgerEventMapper, MappedLedgerWrite};
use crate::{
    discover_ledger_tail, initialize_from_snapshot_or_replay, write_snapshot_with_root,
    EventRecord, EventType, LedgerAppendEngine, LedgerConfig, Lsn, ReplayIterator,
    RestorationError, RestorationSource,
};
use sovereign_core_asm::state::{StateCoordinate, StateVector};
use std::{cell::Cell, fs};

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
