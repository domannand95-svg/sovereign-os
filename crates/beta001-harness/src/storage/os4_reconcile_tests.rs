use super::*;
use crate::network::{ReplicationError, StateReplicator};
use std::collections::BTreeMap;
use std::path::Path;

fn applied(dir: &Path, tick: u64, p: &CommitRecordPayload, offset: u64) {
    let digest = CommitLogFrame::compute_checksum(tick, &p.encode_canonical());
    let expected = crate::storage::RecoveredResult {
        execution_id: p.execution_id.clone(),
        digest,
        sequence_tick: tick,
        file_offset: offset,
    };
    check(dir, tick, p, Reconciliation::Applied(expected));
}
fn check(dir: &Path, tick: u64, p: &CommitRecordPayload, want: Reconciliation) {
    let before = files(dir);
    let result = StorageEngine::reconcile(dir, tick, p);
    assert_eq!(files(dir), before, "reconciliation changed storage");
    assert_eq!(result, want);
    if let Reconciliation::Applied(ref r) = result {
        println!(
            "MATCH id={} digest={} tick={} offset={}",
            r.execution_id.as_str(),
            hex::encode(r.digest),
            r.sequence_tick,
            r.file_offset
        );
    }
}
pub(super) fn files(dir: &Path) -> BTreeMap<std::ffi::OsString, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|f| {
            let f = f.unwrap();
            (f.file_name(), fs::read(f.path()).unwrap())
        })
        .collect()
}
const POLICY: SyncPolicy = SyncPolicy::FsyncOnCommit;
fn fixture() -> (tempfile::TempDir, StorageEngine, CommitRecordPayload, Image) {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::open(dir.path(), POLICY).unwrap();
    let b = accept(
        &engine,
        "exe_001",
        vec![StateMutation::put(b"seed", b"a")],
        POLICY,
    );
    let (p, a) = payload(&b, "exe_002", vec![StateMutation::put(b"k", b"b")]);
    (dir, engine, p, a)
}
fn uncertain(fault: &str) -> (tempfile::TempDir, CommitRecordPayload, Image) {
    let (dir, e, p, a) = fixture();
    e.writer.lock().unwrap().inject(fault, u64::MAX);
    assert!(
        matches!(e.commit_record(2,p.clone()),Err(EngineError::OutcomeUnknown{sequence_tick:2,execution_id,..}) if execution_id==p.execution_id)
    );
    drop(e);
    (dir, p, a)
}
#[test]
fn a6_verified_other_transaction_at_original_tick() {
    let (dir, e, p, _) = fixture();
    accept(
        &e,
        "exe_other",
        vec![StateMutation::put(b"k", b"b")],
        POLICY,
    );
    drop(e);
    check(dir.path(), 2, &p, Reconciliation::Absent);
    let mut bad = p.clone();
    bad.post_revision += 1;
    check(dir.path(), 2, &bad, Reconciliation::OutcomeUnknown);
}
#[test]
fn a7_exact_once_in_verified_history() {
    let (dir, e, p, _) = fixture();
    let offset = image(&e).log.len() as u64;
    e.commit_record(2, p.clone()).unwrap();
    e.create_snapshot().unwrap();
    accept(&e, "exe_003", vec![StateMutation::delete(b"k")], POLICY);
    drop(e);
    applied(dir.path(), 2, &p, offset);
}
#[test]
fn a7_complete_sync_and_flush_failures() {
    for fault in ["sync", "flush"] {
        let (dir, mut e, p, a) = fixture();
        if fault == "flush" {
            drop(e);
            e = StorageEngine::open(dir.path(), SyncPolicy::FsyncPeriodic).unwrap();
        }
        let offset = image(&e).log.len() as u64;
        e.writer.lock().unwrap().inject(fault, u64::MAX);
        assert!(matches!(
            e.commit_record(2, p.clone()),
            Err(EngineError::OutcomeUnknown { .. })
        ));
        drop(e);
        for _ in 0..2 {
            applied(dir.path(), 2, &p, offset);
            let e = StorageEngine::open(dir.path(), POLICY).unwrap();
            assert_eq!(image(&e), a);
        }
    }
}
#[test]
fn a8_no_log_prefix_only_and_pruned_are_not_absence() {
    let (dir, e, p, _) = fixture();
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
    e.commit_record(2, p.clone()).unwrap();
    e.compact().unwrap();
    drop(e);
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
    fs::remove_file(dir.path().join("commit.log")).unwrap();
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
}
#[test]
fn a8_mismatch_duplicate_corrupt_and_torn() {
    let (dir, e, p, a) = fixture();
    e.commit_record(2, p.clone()).unwrap();
    drop(e);
    let mut other = p.clone();
    other.package_digest = Sha256Digest::new("a".repeat(64)).unwrap();
    check(dir.path(), 2, &other, Reconciliation::OutcomeUnknown);
    check(dir.path(), 1, &p, Reconciliation::OutcomeUnknown);
    let (_, dup) = payload(&a, "exe_002", vec![StateMutation::put(b"k", b"c")]);
    let path = dir.path().join("commit.log");
    fs::write(&path, dup.log).unwrap();
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
    let mut bytes = a.log;
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, &bytes).unwrap();
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
    fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
}
#[test]
fn a8_partial_open_must_not_truncate() {
    let (dir, p, _) = uncertain("partial");
    let before = files(dir.path());
    let opened = StorageEngine::open(dir.path(), POLICY);
    assert_eq!(files(dir.path()), before);
    assert!(opened.is_err());
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
}
#[test]
fn a8_disappearing_complete_frame_is_not_absence() {
    let (dir, e, p, _) = fixture();
    let prefix = image(&e).log;
    e.writer.lock().unwrap().inject("sync", u64::MAX);
    assert!(matches!(
        e.commit_record(2, p.clone()),
        Err(EngineError::OutcomeUnknown { .. })
    ));
    drop(e);
    fs::write(dir.path().join("commit.log"), prefix).unwrap();
    assert!(StorageEngine::open(dir.path(), POLICY).is_err());
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
}
#[test]
fn a9_rebased_duplicate_after_reopen_is_refused() {
    let (dir, p, a) = uncertain("sync");
    for _ in 0..2 {
        let e = StorageEngine::open(dir.path(), POLICY).unwrap();
        let before = files(dir.path());
        assert!(e.commit_record(2, p.clone()).is_err());
        let (again, _) = payload(&a, "exe_002", p.mutations.clone());
        assert!(e.commit_record(3, again).is_err());
        assert_eq!(image(&e), a);
        assert_eq!(files(dir.path()), before);
    }
}
#[test]
fn a9_acknowledged_id_reuse_is_refused() {
    let (dir, e, p, a) = fixture();
    e.commit_record(2, p.clone()).unwrap();
    drop(e);
    let e = StorageEngine::open(dir.path(), POLICY).unwrap();
    let (again, _) = payload(&a, "exe_002", p.mutations);
    assert!(e.commit_record(3, again).is_err());
    assert_eq!(image(&e), a);
}
#[test]
fn a9_replication_preserves_unknown() {
    // Isolate process-wide signing configuration from other unit tests.
    if std::env::var_os("OS4_REPLICA_CHILD").is_none() {
        let key = ed25519_dalek::SigningKey::from_bytes(&[32; 32]);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("OS4_REPLICA_CHILD", "1")
            .env("SOVEREIGN_REPLICA_CLUSTER", "test")
            .env(
                "SOVEREIGN_PRIMARY_KEY",
                hex::encode(key.verifying_key().as_bytes()),
            )
            .output()
            .unwrap();
        assert!(
            status.status.success()
                && String::from_utf8_lossy(&status.stdout).contains("1 passed;"),
            "{status:?}"
        );
        return;
    }
    let (dir, e, p, _) = fixture();
    let key = ed25519_dalek::SigningKey::from_bytes(&[32; 32]);
    let frame = StateReplicator::signed_commit("test", &key, 2, &p);
    e.writer.lock().unwrap().inject("sync", u64::MAX);
    assert!(
        matches!(StateReplicator::ingest_replicated_frame(&e,&frame),Err(ReplicationError::Engine(EngineError::OutcomeUnknown{execution_id,sequence_tick:2,..})) if execution_id==p.execution_id)
    );
    let before = files(dir.path());
    assert!(matches!(
        StateReplicator::ingest_replicated_frame(&e, &frame),
        Err(ReplicationError::Engine(EngineError::WriteFenced { .. }))
    ));
    assert_eq!(files(dir.path()), before);
}
#[test]
fn a10_reopened_compaction_refused_before_snapshot() {
    let (dir, p, _) = uncertain("sync");
    let e = StorageEngine::open(dir.path(), POLICY).unwrap();
    use std::io::Seek;
    let mut log = File::open(dir.path().join("commit.log")).unwrap();
    CommitLogFrame::read_from(&mut log, DEFAULT_MAX_FRAME_PAYLOAD_BYTES).unwrap();
    let offset = log.stream_position().unwrap();
    let before = files(dir.path());
    assert!(matches!(e.compact(), Err(EngineError::WriteFenced { .. })));
    assert!(matches!(
        e.create_snapshot(),
        Err(EngineError::WriteFenced { .. })
    ));
    assert_eq!(files(dir.path()), before);
    applied(dir.path(), 2, &p, offset);
}

#[test]
fn a9_compaction_and_reopen_do_not_forget_an_id() {
    let (dir, e, p, _) = fixture();
    e.commit_record(2, p.clone()).unwrap();
    e.compact().unwrap();
    drop(e);
    let e = StorageEngine::open(dir.path(), POLICY).unwrap();
    let b = accept(
        &e,
        "exe_003",
        vec![StateMutation::put(b"k", b"later")],
        POLICY,
    );
    e.compact().unwrap();
    drop(e);
    let e = StorageEngine::open(dir.path(), POLICY).unwrap();
    let (again, _) = payload(&b, "exe_002", p.mutations);
    let before = files(dir.path());
    assert!(e.commit_record(4, again).is_err());
    assert_eq!(files(dir.path()), before);
}
#[test]
fn a9_snapshot_without_id_history_cannot_authorize_reuse() {
    let (dir, e, p, a) = fixture();
    e.commit_record(2, p.clone()).unwrap();
    e.compact().unwrap();
    drop(e);
    // Simulate a legacy directory with only its snapshot and pruned log.
    for path in fs::read_dir(dir.path()).unwrap() {
        let path = path.unwrap().path();
        if path.file_name().unwrap() != "commit.log" && path.extension().is_none_or(|s| s != "snap")
        {
            fs::remove_file(path).unwrap()
        }
    }
    let before = files(dir.path());
    if let Ok(e) = StorageEngine::open(dir.path(), POLICY) {
        let (again, _) = payload(&a, "exe_002", p.mutations);
        assert!(e.commit_record(3, again).is_err());
    }
    assert_eq!(files(dir.path()), before);
}
#[test]
fn a10_already_open_handle_cannot_prune_pending_attempt() {
    let (dir, e, p, _) = fixture();
    let second = StorageEngine::open(dir.path(), POLICY).unwrap();
    e.writer.lock().unwrap().inject("sync", u64::MAX);
    assert!(matches!(
        e.commit_record(2, p),
        Err(EngineError::OutcomeUnknown { .. })
    ));
    let before = files(dir.path());
    assert!(second.compact().is_err());
    assert_eq!(files(dir.path()), before);
}

// Exercise the original replication control in separate writer and reader
// processes. The retained request is a test input, not a service journal.
fn fresh_result(scenario: &str) {
    let key = ed25519_dalek::SigningKey::from_bytes(&[32; 32]);
    if let Some(root) = std::env::var_os("OS4_RESULT_FIXTURE") {
        let root = Path::new(&root);
        let dir = root.join("storage");
        let request = root.join("request");
        let offset_file = root.join("offset");
        if std::env::var("OS4_RESULT_PHASE").unwrap() == "submit" {
            let policy = if scenario == "flush" {
                SyncPolicy::FsyncPeriodic
            } else {
                POLICY
            };
            let e = StorageEngine::open(&dir, policy).unwrap();
            let before = accept(
                &e,
                "exe_seed",
                vec![StateMutation::put(b"key", b"seed")],
                policy,
            );
            let (a, _) = payload(&before, "exe_A", vec![StateMutation::put(b"key", b"A")]);
            let bytes = a.encode_canonical();
            fs::write(&request, &bytes).unwrap();
            assert_eq!(
                hex::encode(CommitLogFrame::compute_checksum(2, &bytes)),
                "55a1eafc994a4f9dd75ef6e1a2df76ba6440ef296f5e8686b746713f9a67b513"
            );
            let frame = StateReplicator::signed_commit("test", &key, 2, &a);
            let uncertain = matches!(scenario, "sync" | "flush");
            if uncertain {
                e.writer.lock().unwrap().inject(scenario, u64::MAX);
            }
            let ack = StateReplicator::ingest_replicated_frame(&e, &frame);
            println!("CONTROL {scenario} pid={} A={ack:?}", std::process::id());
            let offset = if uncertain {
                assert!(
                    matches!(ack,Err(ReplicationError::Engine(EngineError::OutcomeUnknown{sequence_tick:2,execution_id,..})) if execution_id==a.execution_id)
                );
                before.log.len() as u64
            } else {
                let DurabilityAcknowledgement::DurableCommitted {
                    sequence_tick: 2,
                    file_offset,
                } = ack.unwrap()
                else {
                    panic!("missing normal acknowledgement")
                };
                file_offset
            };
            assert_eq!(offset, 446);
            fs::write(offset_file, offset.to_be_bytes()).unwrap();
            if scenario == "later" {
                let (b, _) = payload(
                    &image(&e),
                    "exe_B",
                    vec![StateMutation::put(b"other", b"B")],
                );
                let frame = StateReplicator::signed_commit("test", &key, 3, &b);
                let ack = StateReplicator::ingest_replicated_frame(&e, &frame).unwrap();
                assert_eq!(
                    ack,
                    DurabilityAcknowledgement::DurableCommitted {
                        sequence_tick: 3,
                        file_offset: 886
                    }
                );
                println!("CONTROL later B={ack:?}");
            }
            return;
        }
        let a =
            CommitRecordPayload::decode_canonical(fs::read(request).unwrap().as_slice()).unwrap();
        let offset = u64::from_be_bytes(fs::read(offset_file).unwrap().try_into().unwrap());
        let before = files(&dir);
        applied(&dir, 2, &a, offset);
        let e = StorageEngine::open(&dir, POLICY).unwrap();
        let state = image(&e);
        assert_eq!(state.tick, if scenario == "later" { 3 } else { 2 });
        assert_eq!(e.get_state_value(b"key"), Some(b"A".to_vec()));
        if scenario == "later" {
            assert_eq!(e.get_state_value(b"other"), Some(b"B".to_vec()));
        }
        applied(&dir, 2, &a, offset);
        assert_eq!(image(&e), state);
        assert_eq!(files(&dir), before);
        println!("RECOVERED {scenario} pid={} frontier={} A={} digest={} tick=2 offset={offset} unchanged=true",std::process::id(),state.tick,a.execution_id.as_str(),hex::encode(CommitLogFrame::compute_checksum(2,&a.encode_canonical())));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for phase in ["submit", "inspect"] {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
                "--test-threads=1",
            ])
            .env("OS4_RESULT_FIXTURE", dir.path())
            .env("OS4_RESULT_PHASE", phase)
            .env("SOVEREIGN_REPLICA_CLUSTER", "test")
            .env(
                "SOVEREIGN_PRIMARY_KEY",
                hex::encode(key.verifying_key().as_bytes()),
            )
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout
            .lines()
            .filter(|s| s.contains("MATCH ") || s.contains("CONTROL ") || s.contains("RECOVERED "))
        {
            println!("{line}");
        }
        assert!(
            out.status.success() && stdout.contains("1 passed;"),
            "{stdout}
{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
#[test]
fn recovered_original() {
    fresh_result("normal")
}
#[test]
fn recovered_after_later_commit() {
    fresh_result("later")
}
#[test]
fn recovered_sync_error() {
    fresh_result("sync")
}
#[test]
fn recovered_flush_error() {
    fresh_result("flush")
}
#[test]
fn damaged_suffix_withholds_match() {
    let (dir, e, p, _) = fixture();
    e.commit_record(2, p.clone()).unwrap();
    let mut log = accept(
        &e,
        "exe_003",
        vec![StateMutation::put(b"other", b"c")],
        POLICY,
    )
    .log;
    drop(e);
    let path = dir.path().join("commit.log");
    *log.last_mut().unwrap() ^= 1;
    fs::write(&path, &log).unwrap();
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
    fs::write(&path, &log[..log.len() - 1]).unwrap();
    check(dir.path(), 2, &p, Reconciliation::OutcomeUnknown);
}
#[test]
fn recovered_first_frame_at_zero() {
    let dir = tempfile::tempdir().unwrap();
    let e = StorageEngine::open(dir.path(), POLICY).unwrap();
    let (p, _) = payload(
        &image(&e),
        "exe_first",
        vec![StateMutation::put(b"k", b"v")],
    );
    e.commit_record(1, p.clone()).unwrap();
    drop(e);
    applied(dir.path(), 1, &p, 0);
}
