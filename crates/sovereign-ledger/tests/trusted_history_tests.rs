//! Findings #1 to #3: records, snapshots and history length checked against the trusted history.
//!
//! These show what the verifier refuses when the trusted history is intact. They do not show
//! that a deployment protects that file from whoever writes the segments.
use sovereign_core_asm::state::{StateCoordinate, StateVector};
use sovereign_ledger::domain_integration::{LedgerEventMapper, MappedLedgerWrite};
use sovereign_ledger::{
    initialize_from_snapshot_or_replay, write_snapshot_with_root, EventRecord, EventType,
    LedgerAppendEngine, LedgerConfig, LedgerError, Lsn, RestorationError,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Mapper;

impl LedgerEventMapper for Mapper {
    type Error = ();

    fn map<'p>(&self, event: &EventRecord<'p>) -> Result<MappedLedgerWrite<'p>, ()> {
        let coordinate = StateCoordinate::new(event.lsn.get() as u32).map_err(|_| ())?;
        Ok(MappedLedgerWrite::new(coordinate, event.payload))
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Ledger {
    config: LedgerConfig,
    root: PathBuf,
}

impl Ledger {
    /// Each append publishes its own segment.
    fn new(payloads: &[&[u8]]) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "sovereign_trusted_history_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let mut config = LedgerConfig::new(root.join("ledger"));
        config.max_segment_size = 4096 * 4;
        config.max_record_payload_size = 4096;
        let mut engine = LedgerAppendEngine::bootstrap(config.clone()).unwrap();
        for payload in payloads {
            engine.append(EventType::RegistryMutation, payload).unwrap();
        }
        engine.flush().unwrap();
        Self { config, root }
    }

    fn segment(&self, lsn: u64) -> PathBuf {
        self.config.storage_root.join(format!("{lsn:016x}.seg"))
    }

    fn history(&self) -> PathBuf {
        self.config
            .storage_root
            .with_file_name("ledger.trusted-history")
    }

    /// Write a correctly encoded record, with a valid checksum of its own.
    fn forge(&self, lsn: u64, event_type: EventType, payload: &[u8]) {
        let record = EventRecord {
            lsn: Lsn(lsn),
            event_type,
            payload,
            checksum: 0,
        };
        let mut bytes = [0; 256];
        let size = record.encode_into(&mut bytes).unwrap();
        assert!(EventRecord::decode(&bytes[..size]).is_ok());
        fs::write(self.segment(lsn), &bytes[..size]).unwrap();
    }

    /// Both ways in must refuse with the same reason, and refusing must change nothing.
    fn refused(&self, reason: LedgerError) {
        let before = self.files();
        assert_eq!(
            LedgerAppendEngine::bootstrap(self.config.clone()).err(),
            Some(reason.clone())
        );
        assert_eq!(
            initialize_from_snapshot_or_replay(&self.config, Mapper).err(),
            Some(RestorationError::Ledger(reason))
        );
        assert_eq!(self.files(), before);
    }

    fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(&self.config.storage_root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .chain(self.history().exists().then(|| self.history()))
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect();
        files.sort();
        files
    }

    fn restored(&self) -> StateVector {
        initialize_from_snapshot_or_replay(&self.config, Mapper)
            .unwrap()
            .state
    }
}

fn state(payloads: &[&[u8]]) -> StateVector {
    let mut state = StateVector::new();
    for (index, payload) in payloads.iter().enumerate() {
        state
            .write(StateCoordinate::new(index as u32).unwrap(), payload)
            .unwrap();
    }
    state
}

const THREE: &[&[u8]] = &[b"alpha", b"beta", b"gamma"];

// ---- #1: records

#[test]
fn changed_payload_or_type_with_a_new_checksum_is_refused() {
    for lsn in 0..3 {
        let ledger = Ledger::new(THREE);
        ledger.forge(lsn, EventType::RegistryMutation, b"other");
        ledger.refused(LedgerError::SegmentCorrupted);
        let ledger = Ledger::new(THREE);
        ledger.forge(lsn, EventType::KernelDirective, THREE[lsn as usize]);
        ledger.refused(LedgerError::SegmentCorrupted);
    }
}

#[test]
fn foreign_and_misplaced_records_are_refused() {
    let foreign = Ledger::new(&[b"alpha", b"theirs", b"gamma"]);
    let ledger = Ledger::new(THREE);
    fs::copy(foreign.segment(1), ledger.segment(1)).unwrap();
    ledger.refused(LedgerError::SegmentCorrupted);

    // A genuine record of this ledger, unchanged, under another position's name.
    let ledger = Ledger::new(THREE);
    fs::copy(ledger.segment(0), ledger.segment(1)).unwrap();
    ledger.refused(LedgerError::LsnSequenceGap);
    // The same content re-encoded for the new position.
    ledger.forge(1, EventType::RegistryMutation, b"alpha");
    ledger.refused(LedgerError::SegmentCorrupted);
}

#[test]
fn absent_short_or_mismatched_history_is_refused() {
    let ledger = Ledger::new(THREE);
    let good = fs::read(ledger.history()).unwrap();
    assert_eq!(good.len(), 3 * 32);
    fs::remove_file(ledger.history()).unwrap();
    ledger.refused(LedgerError::SegmentCorrupted);
    for changed in [&good[..0], &good[..64], &good[..95]] {
        fs::write(ledger.history(), changed).unwrap();
        ledger.refused(LedgerError::SegmentCorrupted);
    }
    for index in [0, 40, 95] {
        let mut changed = good.clone();
        changed[index] ^= 1;
        fs::write(ledger.history(), changed).unwrap();
        ledger.refused(LedgerError::SegmentCorrupted);
    }
    fs::write(ledger.history(), &good).unwrap();
    assert_eq!(ledger.restored(), state(THREE));
}

// ---- #2: snapshots

#[test]
fn forged_or_mislabelled_snapshots_never_decide_the_state() {
    let forged = state(&[b"alpha", b"forged", b"gamma"]);
    for (lsn, claimed) in [
        (2, &forged),
        (1, &state(THREE)),
        (2, &state(&THREE[..2])),
        (0, &forged),
    ] {
        let ledger = Ledger::new(THREE);
        write_snapshot_with_root(&ledger.config, Lsn(lsn), claimed).unwrap();
        assert_eq!(ledger.restored(), state(THREE), "snapshot at {lsn}");
    }
}

#[test]
fn snapshot_beyond_the_history_cannot_extend_it() {
    let ledger = Ledger::new(THREE);
    write_snapshot_with_root(&ledger.config, Lsn(9), &state(&[b"future"])).unwrap();
    assert_eq!(ledger.restored(), state(THREE));
}

#[test]
fn accepted_snapshots_equal_replay_of_their_prefix() {
    for lsn in 0..3 {
        let ledger = Ledger::new(THREE);
        let prefix = state(&THREE[..=lsn]);
        write_snapshot_with_root(&ledger.config, Lsn(lsn as u64), &prefix).unwrap();
        assert_eq!(ledger.restored(), state(THREE));
    }
}

// ---- #3: lost suffixes

#[test]
fn erased_final_segment_is_refused_and_kept_as_evidence() {
    let ledger = Ledger::new(THREE);
    fs::write(ledger.segment(2), b"").unwrap();
    // The empty file is evidence, not crash residue, so it must survive the refusal.
    ledger.refused(LedgerError::LsnSequenceGap);
    assert!(ledger.segment(2).exists());
}

#[test]
fn removed_suffixes_are_refused_and_their_numbers_cannot_be_reused() {
    for keep in 0..3 {
        let ledger = Ledger::new(THREE);
        for lsn in keep..3 {
            fs::remove_file(ledger.segment(lsn)).unwrap();
        }
        ledger.refused(LedgerError::LsnSequenceGap);
        // Not even a forged replacement can take the freed numbers.
        ledger.forge(keep, EventType::RegistryMutation, b"reused");
        ledger.refused(LedgerError::SegmentCorrupted);
    }
}

#[test]
fn running_writer_refuses_to_reuse_a_number_after_rollback() {
    let ledger = Ledger::new(&THREE[..1]);
    let mut stale = LedgerAppendEngine::bootstrap(ledger.config.clone()).unwrap();
    let mut current = LedgerAppendEngine::bootstrap(ledger.config.clone()).unwrap();
    current
        .append(EventType::RegistryMutation, b"committed")
        .unwrap();
    fs::remove_file(ledger.segment(1)).unwrap();
    assert!(stale
        .append(EventType::RegistryMutation, b"reused")
        .is_err());
    let history = fs::read(ledger.history()).unwrap();
    assert_eq!(history.len(), 2 * 32);
    assert!(LedgerAppendEngine::bootstrap(ledger.config.clone()).is_err());
}

#[test]
fn crash_residue_is_removed_only_when_nothing_committed_is_missing() {
    let ledger = Ledger::new(THREE);
    fs::write(ledger.segment(3), b"").unwrap();
    assert!(LedgerAppendEngine::bootstrap(ledger.config.clone()).is_ok());
    assert!(!ledger.segment(3).exists());
    assert_eq!(ledger.restored(), state(THREE));
}
