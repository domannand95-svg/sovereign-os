//! OS #4 A3: only the engine that observed a definite rejection may set aside
//! its own leftover reservation, and only with every proof intact.
use super::reconciliation::files;
use super::*;
use crate::storage::engine::reconciliation::test_pending_io::{delivered, inject, Fault};
use std::collections::BTreeMap;
use std::ffi::OsString;

const POLICY: SyncPolicy = SyncPolicy::FsyncOnCommit;
const PENDING: &str = "commit.pending";

type Files = BTreeMap<OsString, Vec<u8>>;

struct Rejected {
    dir: tempfile::TempDir,
    e: StorageEngine,
    before: Image,
    p: CommitRecordPayload,
    reservation: Vec<u8>,
}
fn base() -> (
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
        vec![StateMutation::put(b"change", b"old")],
        POLICY,
    );
    let (p, a) = payload(
        &b,
        "exe_002",
        vec![StateMutation::put(b"change", b"updated")],
    );
    (dir, e, b, p, a)
}
/// No log byte accepted, cleanup failed, complete reservation left behind.
fn rejected() -> Rejected {
    let (dir, e, before, p, after) = base();
    e.writer.lock().unwrap().inject("seek", u64::MAX);
    inject(Fault::Clear);
    let err = e.commit_record(2, p.clone()).unwrap_err();
    assert!(delivered());
    assert!(matches!(err, EngineError::Frame(_)), "{err:?}");
    assert_eq!(image(&e), before);
    let reservation = fs::read(dir.path().join(PENDING)).unwrap();
    assert_eq!(reservation, after.log[before.log.len()..]);
    Rejected {
        dir,
        e,
        before,
        p,
        reservation,
    }
}
fn follow(b: &Image) -> CommitRecordPayload {
    payload(b, "exe_003", vec![StateMutation::put(b"follow", b"valid")]).0
}
fn kept(all: &Files) -> Vec<(&OsString, &Vec<u8>)> {
    all.iter()
        .filter(|(n, _)| n.to_string_lossy().starts_with("commit.rejected-"))
        .collect()
}
/// The storage failure is reported once, then every write stays fenced.
fn stays_fenced(r: &Rejected, label: &str, held: &Files) {
    let first = r.e.commit_record(2, follow(&r.before));
    println!("CONTROL {label} first={first:?}");
    assert!(
        matches!(first, Err(EngineError::IoError(ref m)) if m.contains("exe_002") && m.contains("fenced")),
        "{label}: storage failure must be reported, got {first:?}"
    );
    assert_eq!(&files(r.dir.path()), held, "{label}: evidence changed");
    for result in [
        r.e.commit_record(2, follow(&r.before)).map(|_| ()),
        r.e.commit_record(2, r.p.clone()).map(|_| ()),
        r.e.create_snapshot().map(|_| ()),
        r.e.compact().map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(EngineError::WriteFenced { ref execution_id }) if *execution_id == r.p.execution_id),
            "{label}: {result:?}"
        );
        assert_eq!(&files(r.dir.path()), held, "{label}: evidence changed");
    }
}

#[test]
fn proven_rejection_preserves_the_reservation_and_continues() {
    let Rejected {
        dir,
        e,
        before,
        p,
        reservation,
    } = rejected();
    let next = accept(
        &e,
        "exe_003",
        vec![StateMutation::put(b"follow", b"valid")],
        POLICY,
    );
    let all = files(dir.path());
    assert!(!all.contains_key(std::ffi::OsStr::new(PENDING)));
    let evidence = kept(&all);
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0].1, &reservation, "exact reservation preserved");
    println!("PRESERVED {:?}", evidence[0].0);
    drop(e);
    // A different verified transaction now owns the slot. That is the proof of
    // absence, not the preserved file.
    assert_eq!(
        StorageEngine::reconcile(dir.path(), 2, &p),
        Reconciliation::Absent
    );
    let e = StorageEngine::open(dir.path(), POLICY).unwrap();
    assert_eq!(image(&e), next);
    assert_ne!(next, before);
}

#[test]
fn a_repeated_rejection_never_overwrites_earlier_evidence() {
    let r = rejected();
    // Identical operation, rejected the same way again on the same engine.
    r.e.writer.lock().unwrap().inject("seek", u64::MAX);
    let first = r.e.commit_record(2, r.p.clone());
    assert!(matches!(first, Err(EngineError::Frame(_))), "{first:?}");
    let one = files(r.dir.path());
    assert_eq!(kept(&one).len(), 1);
    r.e.writer.lock().unwrap().inject("seek", u64::MAX);
    inject(Fault::Clear);
    assert!(r.e.commit_record(2, r.p.clone()).is_err());
    assert!(delivered());
    accept(
        &r.e,
        "exe_003",
        vec![StateMutation::put(b"follow", b"valid")],
        POLICY,
    );
    let two = files(r.dir.path());
    let evidence = kept(&two);
    assert_eq!(evidence.len(), 2);
    assert!(evidence.iter().all(|(_, v)| **v == r.reservation));
    assert_eq!(two.get(kept(&one)[0].0), Some(kept(&one)[0].1));
}

#[test]
fn changed_reservation_stays_fenced() {
    for case in ["flipped", "truncated", "extended", "other", "missing"] {
        let r = rejected();
        let path = r.dir.path().join(PENDING);
        let mut bytes = r.reservation.clone();
        match case {
            "flipped" => *bytes.last_mut().unwrap() ^= 1,
            "truncated" => bytes.truncate(bytes.len() - 1),
            "extended" => bytes.push(0),
            // A complete, valid reservation, but not this engine's rejection.
            "other" => {
                let p = payload(&r.before, "exe_other", vec![StateMutation::put(b"k", b"v")]).0;
                bytes.clear();
                CommitLogFrame {
                    sequence_tick: 2,
                    checksum: CommitLogFrame::compute_checksum(2, &p.encode_canonical()),
                    payload: p,
                }
                .write_to(&mut bytes)
                .unwrap();
            }
            _ => {}
        }
        if case == "missing" {
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&path, &bytes).unwrap();
        }
        let held = files(r.dir.path());
        stays_fenced(&r, case, &held);
        assert_eq!(image(&r.e), r.before);
    }
}

#[test]
fn changed_log_stays_fenced() {
    for case in ["grown", "shrunk", "same-length"] {
        let r = rejected();
        let path = r.dir.path().join("commit.log");
        let mut bytes = r.before.log.clone();
        match case {
            "grown" => bytes.extend_from_slice(b"SOV"),
            "shrunk" => bytes.truncate(bytes.len() - 1),
            _ => *bytes.last_mut().unwrap() ^= 1,
        }
        fs::write(&path, &bytes).unwrap();
        let held = files(r.dir.path());
        stays_fenced(&r, case, &held);
        assert_eq!(fs::read(r.dir.path().join(PENDING)).unwrap(), r.reservation);
    }
}

#[test]
fn failed_preservation_stays_fenced_and_restart_does_not_infer_rejection() {
    for fault in [Fault::Preserve, Fault::Clear] {
        let r = rejected();
        let mut held = files(r.dir.path());
        inject(fault);
        let first = r.e.commit_record(2, follow(&r.before));
        println!("CONTROL preserve {fault:?} first={first:?}");
        assert!(delivered());
        assert!(
            matches!(first, Err(EngineError::IoError(ref m)) if m.contains("exe_002") && m.contains("os4-pending-injected")),
            "{first:?}"
        );
        let now = files(r.dir.path());
        if fault == Fault::Clear {
            // The evidence was linked, but the original could not be removed.
            assert_eq!(kept(&now).len(), 1);
            assert_eq!(kept(&now)[0].1, &r.reservation);
            held.insert(kept(&now)[0].0.clone(), r.reservation.clone());
        }
        assert_eq!(now, held);
        for _ in 0..2 {
            let again = r.e.commit_record(2, follow(&r.before));
            assert!(
                matches!(again, Err(EngineError::WriteFenced { .. })),
                "{again:?}"
            );
        }
        assert_eq!(image(&r.e), r.before);
        let Rejected { dir, e, p, .. } = r;
        drop(e);
        assert!(StorageEngine::open(dir.path(), POLICY).is_err());
        assert_eq!(
            StorageEngine::reconcile(dir.path(), 2, &p),
            Reconciliation::OutcomeUnknown
        );
        assert_eq!(files(dir.path()), held);
    }
}

#[test]
fn only_the_engine_that_observed_the_rejection_may_proceed() {
    // An already-open second handle and a restarted engine hold no proof.
    let r = rejected();
    let held = files(r.dir.path());
    drop(r.e);
    assert!(matches!(
        StorageEngine::open(r.dir.path(), POLICY),
        Err(EngineError::ReconciliationRequired)
    ));
    assert_eq!(
        StorageEngine::reconcile(r.dir.path(), 2, &r.p),
        Reconciliation::OutcomeUnknown
    );
    assert_eq!(files(r.dir.path()), held);

    let (dir, e, b, p, _) = base();
    let second = StorageEngine::open(dir.path(), POLICY).unwrap();
    e.writer.lock().unwrap().inject("seek", u64::MAX);
    inject(Fault::Clear);
    assert!(e.commit_record(2, p).is_err());
    let held = files(dir.path());
    assert!(matches!(
        second.commit_record(2, follow(&b)),
        Err(EngineError::WriteFenced { .. })
    ));
    assert_eq!(files(dir.path()), held);
}

#[test]
fn uncertain_append_gains_no_release_path() {
    // Bytes reached the log, so cleanup never runs and no proof may exist.
    for fault in ["partial", "write2", "sync"] {
        let (dir, e, b, p, _) = base();
        e.writer.lock().unwrap().inject(fault, u64::MAX);
        assert!(matches!(
            e.commit_record(2, p),
            Err(EngineError::OutcomeUnknown { .. })
        ));
        let held = files(dir.path());
        for _ in 0..2 {
            assert!(matches!(
                e.commit_record(2, follow(&b)),
                Err(EngineError::WriteFenced { .. })
            ));
        }
        assert_eq!(files(dir.path()), held);
        assert!(kept(&held).is_empty());
    }
}

/// Missing proof: three bytes are on disk but only two were reported written.
/// This records fail-closed behaviour only. It is NOT evidence for A3.
#[test]
fn torn_reservation_with_failed_cleanup_fails_closed() {
    let (dir, e, b, p, _) = base();
    inject(Fault::ReserveUnreportedThenClear);
    let err = e.commit_record(2, p.clone()).unwrap_err();
    assert!(delivered());
    assert_eq!(image(&e), b);
    let held = files(dir.path());
    let torn = held[std::ffi::OsStr::new(PENDING)].clone();
    let follow_up = e.commit_record(2, follow(&b));
    println!(
        "TORN result={err:?} pending_bytes={} follow_up={follow_up:?}",
        torn.len()
    );
    assert!(matches!(err, EngineError::Frame(_)));
    assert_eq!(torn.len(), 3);
    assert!(follow_up.is_err());
    assert_eq!(image(&e), b);
    assert_eq!(files(dir.path()), held, "torn evidence retained");
    drop(e);
    let reopened = StorageEngine::open(dir.path(), POLICY).map(|_| "opened");
    println!(
        "TORN reopen={reopened:?} reconcile={:?}",
        StorageEngine::reconcile(dir.path(), 2, &p)
    );
    assert!(reopened.is_err());
    assert_eq!(files(dir.path()), held);
}

#[test]
fn missing_or_wrong_log_baseline_is_not_proof() {
    use crate::storage::engine::reconciliation::Rejected as Proof;
    let r = rejected();
    let len = r.before.log.len() as u64;
    let held = files(r.dir.path());
    for (label, baseline) in [
        ("unreadable", Err(std::io::Error::other("no baseline"))),
        ("grew during append", Ok(len - 1)),
        ("shrank during append", Ok(len + 1)),
    ] {
        *r.e.rejected.lock().unwrap() = Some(Proof::new(&r.e.log_path, baseline, 2, &r.p));
        println!("BASELINE {label}");
        stays_fenced(&r, label, &held);
    }
}

/// Reservation failures before any append, each followed by failed removal.
const TORN: [Fault; 3] = [
    Fault::ReserveWriteThenClear,
    Fault::ReserveNothingThenClear,
    Fault::ReserveSyncThenClear,
];

fn complete(p: &CommitRecordPayload) -> Vec<u8> {
    let mut bytes = Vec::new();
    CommitLogFrame {
        sequence_tick: 2,
        checksum: CommitLogFrame::compute_checksum(2, &p.encode_canonical()),
        payload: p.clone(),
    }
    .write_to(&mut bytes)
    .unwrap();
    bytes
}
fn fail_reservation(e: &StorageEngine, p: &CommitRecordPayload, fault: Fault) {
    inject(fault);
    let err = e.commit_record(2, p.clone()).unwrap_err();
    assert!(delivered(), "{fault:?}");
    match fault {
        Fault::ReserveSyncThenClear => assert!(matches!(err, EngineError::IoError(_)), "{err:?}"),
        _ => assert!(matches!(err, EngineError::Frame(_)), "{err:?}"),
    }
}
fn torn(fault: Fault) -> Rejected {
    let (dir, e, before, p, _) = base();
    fail_reservation(&e, &p, fault);
    assert_eq!(image(&e), before, "{fault:?}: definite rejection");
    let reservation = fs::read(dir.path().join(PENDING)).unwrap();
    let whole = complete(&p);
    let expected = match fault {
        Fault::ReserveWriteThenClear => &whole[..3],
        Fault::ReserveNothingThenClear => &whole[..0],
        _ => &whole[..],
    };
    assert_eq!(reservation, expected, "{fault:?}");
    Rejected {
        dir,
        e,
        before,
        p,
        reservation,
    }
}

/// A3 for a reservation that failed before the append was ever attempted.
#[test]
fn failed_reservation_with_failed_cleanup_still_allows_a_follow_up() {
    let mut refused = Vec::new();
    for fault in TORN {
        let r = torn(fault);
        let follow_up = r.e.commit_record(2, follow(&r.before));
        println!(
            "A3-TORN {fault:?} bytes={} follow_up={follow_up:?}",
            r.reservation.len()
        );
        if follow_up.is_err() {
            refused.push(fault);
            continue;
        }
        let next = image(&r.e);
        let all = files(r.dir.path());
        assert!(!all.contains_key(std::ffi::OsStr::new(PENDING)));
        assert_eq!(kept(&all).len(), 1);
        assert_eq!(kept(&all)[0].1, &r.reservation, "exact bytes preserved");
        let Rejected { dir, e, p, .. } = r;
        drop(e);
        assert_eq!(
            StorageEngine::reconcile(dir.path(), 2, &p),
            Reconciliation::Absent
        );
        assert_eq!(
            image(&StorageEngine::open(dir.path(), POLICY).unwrap()),
            next
        );
    }
    assert!(
        refused.is_empty(),
        "A3: follow-up refused after {refused:?}"
    );
}

#[test]
fn a_repeated_failed_reservation_never_overwrites_earlier_evidence() {
    for fault in TORN {
        let r = torn(fault);
        fail_reservation(&r.e, &r.p, fault);
        let one = files(r.dir.path());
        assert_eq!(kept(&one).len(), 1, "{fault:?}");
        // The rejected operation itself may be the legitimate follow-up.
        r.e.commit_record(2, r.p.clone()).unwrap();
        let two = files(r.dir.path());
        assert_eq!(kept(&two).len(), 2, "{fault:?}");
        assert!(kept(&two).iter().all(|(_, v)| **v == r.reservation));
        assert_eq!(two.get(kept(&one)[0].0), Some(kept(&one)[0].1));
    }
}

#[test]
fn failed_reservation_with_contradictory_evidence_stays_fenced() {
    for fault in TORN {
        for case in ["extended", "replaced", "removed", "log-same-length"] {
            let r = torn(fault);
            let path = r.dir.path().join(PENDING);
            match case {
                "extended" => fs::write(&path, [&r.reservation[..], b"x"].concat()).unwrap(),
                // Complete and valid, but not what this engine wrote.
                "replaced" => fs::write(&path, complete(&follow(&r.before))).unwrap(),
                // External removal must not lift the engine's own fence.
                "removed" => fs::remove_file(&path).unwrap(),
                _ => {
                    let mut log = r.before.log.clone();
                    *log.last_mut().unwrap() ^= 1;
                    fs::write(r.dir.path().join("commit.log"), log).unwrap();
                }
            }
            let held = files(r.dir.path());
            stays_fenced(&r, &format!("{fault:?} {case}"), &held);
        }
    }
}

#[test]
fn unreported_bytes_or_log_growth_during_reservation_is_not_proof() {
    for fault in [
        Fault::ReserveUnreportedThenClear,
        Fault::ReserveLogGrownThenClear,
    ] {
        let (dir, e, before, p, _) = base();
        fail_reservation(&e, &p, fault);
        let held = files(dir.path());
        assert_eq!(held[std::ffi::OsStr::new(PENDING)].len(), 3);
        let r = Rejected {
            dir,
            e,
            before,
            p,
            reservation: Vec::new(),
        };
        stays_fenced(&r, &format!("{fault:?}"), &held);
        // Removing the suspect file afterwards changes nothing either.
        fs::remove_file(r.dir.path().join(PENDING)).unwrap();
        let held = files(r.dir.path());
        assert!(matches!(
            r.e.commit_record(2, follow(&r.before)),
            Err(EngineError::WriteFenced { .. })
        ));
        assert_eq!(files(r.dir.path()), held);
    }
}

#[test]
fn failed_preservation_of_a_failed_reservation_stays_fenced() {
    for fault in TORN {
        for preserve in [Fault::Preserve, Fault::Clear] {
            let r = torn(fault);
            let mut held = files(r.dir.path());
            inject(preserve);
            let first = r.e.commit_record(2, follow(&r.before));
            assert!(delivered());
            assert!(
                matches!(first, Err(EngineError::IoError(ref m)) if m.contains("exe_002") && m.contains("os4-pending-injected")),
                "{fault:?} {preserve:?}: {first:?}"
            );
            let now = files(r.dir.path());
            if preserve == Fault::Clear {
                assert_eq!(kept(&now).len(), 1);
                held.insert(kept(&now)[0].0.clone(), r.reservation.clone());
            }
            assert_eq!(now, held);
            assert!(matches!(
                r.e.commit_record(2, follow(&r.before)),
                Err(EngineError::WriteFenced { .. })
            ));
            assert_eq!(image(&r.e), r.before);
        }
    }
}

#[test]
fn restart_or_another_handle_gains_no_proof_from_a_failed_reservation() {
    for fault in TORN {
        let (dir, e, b, p, _) = base();
        let second = StorageEngine::open(dir.path(), POLICY).unwrap();
        fail_reservation(&e, &p, fault);
        let held = files(dir.path());
        assert!(second.commit_record(2, follow(&b)).is_err());
        assert_eq!(files(dir.path()), held);
        drop((e, second));
        assert!(matches!(
            StorageEngine::open(dir.path(), POLICY),
            Err(EngineError::ReconciliationRequired)
        ));
        assert_eq!(
            StorageEngine::reconcile(dir.path(), 2, &p),
            Reconciliation::OutcomeUnknown
        );
        assert_eq!(files(dir.path()), held);
    }
}

#[test]
fn a_matching_reservation_this_engine_did_not_create_is_never_proof() {
    for appears in [false, true] {
        let (dir, e, b, p, _) = base();
        let name = if appears { "planted" } else { PENDING };
        fs::write(dir.path().join(name), complete(&p)).unwrap();
        if appears {
            // Arrives after the idle check, so exclusive creation refuses it.
            inject(Fault::Appears);
        }
        let first = e.commit_record(2, p.clone());
        assert!(delivered());
        println!("FOREIGN appears={appears} first={first:?}");
        assert!(first.is_err());
        let held = files(dir.path());
        assert_eq!(held[std::ffi::OsStr::new(PENDING)], complete(&p));
        for next in [p.clone(), follow(&b)] {
            let result = e.commit_record(2, next);
            assert!(
                matches!(result, Err(EngineError::WriteFenced { .. })),
                "{result:?}"
            );
            assert_eq!(files(dir.path()), held, "foreign evidence untouched");
        }
        assert_eq!(image(&e), b);
        // Observation, not a requirement: this refusal rests on the file.
        fs::remove_file(dir.path().join(PENDING)).unwrap();
        println!(
            "FOREIGN appears={appears} after_external_removal={:?}",
            e.commit_record(2, follow(&b))
        );
    }
}

#[test]
fn sync_failure_with_successful_cleanup_needs_no_preservation() {
    let (dir, e, b, p, _) = base();
    inject(Fault::ReserveSync);
    assert!(matches!(
        e.commit_record(2, p),
        Err(EngineError::IoError(_))
    ));
    assert!(delivered());
    assert_eq!(image(&e), b);
    e.commit_record(2, follow(&b)).unwrap();
    assert!(kept(&files(dir.path())).is_empty());
}
