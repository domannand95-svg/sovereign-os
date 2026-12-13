use super::*;
use crate::network::{ReplicationError, StateReplicator};
use std::collections::BTreeMap;
use std::path::Path;

// The tests-only revision has no query API. Rust prefers the inherent method
// once implemented. The sentinel cannot satisfy any expected verdict.
#[allow(dead_code)]
trait MissingQuery {
    fn reconcile(_: &Path, _: u64, _: &CommitRecordPayload) -> &'static str {
        "missing API"
    }
}
impl MissingQuery for StorageEngine {}
fn check(dir: &Path, tick: u64, p: &CommitRecordPayload, want: &str) {
    let before = files(dir);
    let result = StorageEngine::reconcile(dir, tick, p);
    assert_eq!(files(dir), before, "reconciliation changed storage");
    assert_eq!(format!("{result:?}"), want);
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
    check(dir.path(), 2, &p, "Absent");
    let mut bad = p.clone();
    bad.post_revision += 1;
    check(dir.path(), 2, &bad, "OutcomeUnknown");
}
#[test]
fn a7_exact_once_in_verified_history() {
    let (dir, e, p, _) = fixture();
    e.commit_record(2, p.clone()).unwrap();
    e.create_snapshot().unwrap();
    accept(&e, "exe_003", vec![StateMutation::delete(b"k")], POLICY);
    drop(e);
    check(dir.path(), 2, &p, "Applied");
}
#[test]
fn a7_complete_sync_and_flush_failures() {
    for fault in ["sync", "flush"] {
        let (dir, mut e, p, a) = fixture();
        if fault == "flush" {
            drop(e);
            e = StorageEngine::open(dir.path(), SyncPolicy::FsyncPeriodic).unwrap();
        }
        e.writer.lock().unwrap().inject(fault, u64::MAX);
        assert!(matches!(
            e.commit_record(2, p.clone()),
            Err(EngineError::OutcomeUnknown { .. })
        ));
        drop(e);
        for _ in 0..2 {
            check(dir.path(), 2, &p, "Applied");
            let e = StorageEngine::open(dir.path(), POLICY).unwrap();
            assert_eq!(image(&e), a);
        }
    }
}
#[test]
fn a8_no_log_prefix_only_and_pruned_are_not_absence() {
    let (dir, e, p, _) = fixture();
    check(dir.path(), 2, &p, "OutcomeUnknown");
    e.commit_record(2, p.clone()).unwrap();
    e.compact().unwrap();
    drop(e);
    check(dir.path(), 2, &p, "OutcomeUnknown");
    fs::remove_file(dir.path().join("commit.log")).unwrap();
    check(dir.path(), 2, &p, "OutcomeUnknown");
}
#[test]
fn a8_mismatch_duplicate_corrupt_and_torn() {
    let (dir, e, p, a) = fixture();
    e.commit_record(2, p.clone()).unwrap();
    drop(e);
    let mut other = p.clone();
    other.package_digest = Sha256Digest::new("a".repeat(64)).unwrap();
    check(dir.path(), 2, &other, "OutcomeUnknown");
    check(dir.path(), 1, &p, "OutcomeUnknown");
    let (_, dup) = payload(&a, "exe_002", vec![StateMutation::put(b"k", b"c")]);
    let path = dir.path().join("commit.log");
    fs::write(&path, dup.log).unwrap();
    check(dir.path(), 2, &p, "OutcomeUnknown");
    let mut bytes = a.log;
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, &bytes).unwrap();
    check(dir.path(), 2, &p, "OutcomeUnknown");
    fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
    check(dir.path(), 2, &p, "OutcomeUnknown");
}
#[test]
fn a8_partial_open_must_not_truncate() {
    let (dir, p, _) = uncertain("partial");
    let before = files(dir.path());
    let opened = StorageEngine::open(dir.path(), POLICY);
    assert_eq!(files(dir.path()), before);
    assert!(opened.is_err());
    check(dir.path(), 2, &p, "OutcomeUnknown");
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
    check(dir.path(), 2, &p, "OutcomeUnknown");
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
    let before = files(dir.path());
    assert!(matches!(e.compact(), Err(EngineError::WriteFenced { .. })));
    assert!(matches!(
        e.create_snapshot(),
        Err(EngineError::WriteFenced { .. })
    ));
    assert_eq!(files(dir.path()), before);
    check(dir.path(), 2, &p, "Applied");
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
