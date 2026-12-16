//! OS #4 contract v0.1: failures of the commit.pending reservation and its cleanup.
use super::reconciliation::files;
use super::*;
use crate::storage::engine::reconciliation::test_pending_io::{delivered, inject, Fault};

const POLICY: SyncPolicy = SyncPolicy::FsyncOnCommit;
const PENDING: &str = "commit.pending";

fn fixture() -> (
    tempfile::TempDir,
    StorageEngine,
    Image,
    CommitRecordPayload,
    Image,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = StorageEngine::open(dir.path(), POLICY).unwrap();
    let b = accept(
        &e,
        "exe_001",
        vec![
            StateMutation::put(b"change", b"old"),
            StateMutation::put(b"remove", b"here"),
        ],
        POLICY,
    );
    let (p, a) = payload(
        &b,
        "exe_002",
        vec![
            StateMutation::put(b"change", b"updated"),
            StateMutation::delete(b"remove"),
            StateMutation::put(b"new", b"added"),
        ],
    );
    (dir, e, b, p, a)
}

/// A2, A3: the log is never reached, so this is a definite rejection.
#[test]
fn reservation_write_failure_is_definite_and_allows_a_follow_up() {
    let (dir, e, b, p, _) = fixture();
    let before = files(dir.path());
    inject(Fault::ReserveWrite);
    let err = e.commit_record(2, p).unwrap_err();
    assert!(delivered());
    println!(
        "RESERVE-WRITE result={err:?} image_unchanged={} files_unchanged={}",
        image(&e) == b,
        files(dir.path()) == before
    );
    assert!(
        matches!(err, EngineError::Frame(FrameError::IoError(ref m)) if m.contains("os4-pending-injected"))
    );
    assert_eq!(image(&e), b, "A2: full image");
    assert_eq!(files(dir.path()), before, "A2: no torn reservation remains");

    let next = accept(
        &e,
        "exe_003",
        vec![StateMutation::put(b"follow", b"valid")],
        POLICY,
    );
    drop(e);
    let e = StorageEngine::open(dir.path(), POLICY).unwrap();
    assert_eq!(image(&e), next);
    println!("RESERVE-WRITE follow-up committed on same engine and reopened");
}

/// A4, A5, A7, A9: bytes are in the log, so failed cleanup cannot mean rejection.
#[test]
fn cleanup_failure_after_confirmed_append_is_unknown_and_reconciles_once() {
    let (dir, e, b, p, a) = fixture();
    inject(Fault::Clear);
    let err = e.commit_record(2, p.clone()).unwrap_err();
    assert!(delivered());
    println!("CLEAR-AFTER-APPEND result={err:?}");
    assert!(matches!(
        err,
        EngineError::OutcomeUnknown { ref execution_id, sequence_tick: 2, cause: FrameError::IoError(ref m) }
            if *execution_id == p.execution_id && m.contains("os4-pending-injected")
    ));
    // Prior live state is kept while the complete synced frame is in the log.
    let mut expected = b.clone();
    expected.log = a.log.clone();
    assert_eq!(image(&e), expected);
    let uncertain = files(dir.path());
    assert!(uncertain.contains_key(std::ffi::OsStr::new(PENDING)));

    let (valid, _) = payload(&b, "exe_003", vec![StateMutation::put(b"follow", b"valid")]);
    let refused = |e: &StorageEngine, tick: u64| {
        for result in [
            e.create_snapshot().map(|_| ()),
            e.compact().map(|_| ()),
            e.commit_record(tick, valid.clone()).map(|_| ()),
            e.commit_record(tick, p.clone()).map(|_| ()),
        ] {
            assert!(
                matches!(result, Err(EngineError::WriteFenced { ref execution_id }) if *execution_id == p.execution_id),
                "A5: {result:?}"
            );
            assert_eq!(files(dir.path()), uncertain, "A5: storage changed");
        }
    };
    refused(&e, 2);
    assert_eq!(image(&e), expected);
    drop(e);

    let recovered = Reconciliation::Applied(RecoveredResult {
        execution_id: p.execution_id.clone(),
        digest: CommitLogFrame::compute_checksum(2, &p.encode_canonical()),
        sequence_tick: 2,
        file_offset: b.log.len() as u64,
    });
    for _ in 0..2 {
        assert_eq!(StorageEngine::reconcile(dir.path(), 2, &p), recovered, "A7");
        let e = StorageEngine::open(dir.path(), POLICY).unwrap();
        assert_eq!(image(&e), a, "A7: applied exactly once");
        refused(&e, 3);
    }
    println!("CLEAR-AFTER-APPEND fenced, applied once, fence kept across two reopens");
}

/// A2, A3: every point where no log byte was accepted but cleanup then fails.
/// Observations are printed before the A3 assertion so a failure stays legible.
#[test]
fn cleanup_failure_after_definite_rejection_still_allows_a_follow_up() {
    let mut blocked = Vec::new();
    for case in ["length", "seek", "write1"] {
        let (dir, e, b, p, _) = fixture();
        e.writer
            .lock()
            .unwrap()
            .inject(case, p.encode_canonical().len() as u64 - 1);
        inject(Fault::Clear);
        let err = e.commit_record(2, p.clone()).unwrap_err();
        assert!(delivered());
        let residue = files(dir.path()).contains_key(std::ffi::OsStr::new(PENDING));
        println!(
            "CLEAR-AFTER-REJECT {case} result={err:?} image_unchanged={} pending_left={residue}",
            image(&e) == b
        );
        assert!(
            matches!(err, EngineError::Frame(_)),
            "definite rejection: {err:?}"
        );
        assert_eq!(image(&e), b, "A2: full image");

        let (valid, after) = payload(&b, "exe_003", vec![StateMutation::put(b"follow", b"valid")]);
        let held = files(dir.path());
        let follow = e.commit_record(2, valid);
        println!(
            "CLEAR-AFTER-REJECT {case} follow_up={follow:?} files_unchanged={}",
            files(dir.path()) == held
        );
        if follow.is_ok() {
            assert_eq!(image(&e), after);
        } else {
            blocked.push(format!("{case}: {follow:?}"));
        }
        drop(e);
        let reconciled = StorageEngine::reconcile(dir.path(), 2, &p);
        let reopened = StorageEngine::open(dir.path(), POLICY).map(|_| "opened");
        println!("CLEAR-AFTER-REJECT {case} reconcile={reconciled:?} reopen={reopened:?}");
    }
    assert!(
        blocked.is_empty(),
        "A3: a legitimate follow-up succeeds on the same engine after definite rejection; blocked {blocked:?}"
    );
}
