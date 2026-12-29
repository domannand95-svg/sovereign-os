use super::*;
use crate::service_contract::{ExecutionId, Sha256Digest};
use crate::state::{compute_delta_digest, compute_transition_root, StateMutation};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Image {
    tree: StateTree,
    root: String,
    rev: u64,
    tick: u64,
    transition: String,
    log: Vec<u8>,
}
fn image(e: &StorageEngine) -> Image {
    let tree = e.tree.lock().unwrap().clone();
    let root = e.current_state_root();
    let rev = e.current_revision();
    assert_eq!(tree.compute_state_root(), root);
    assert_eq!(tree.revision(), rev);
    Image {
        tree,
        root,
        rev,
        tick: e.current_sequence_tick(),
        transition: e.current_transition_root(),
        log: std::fs::read(&e.log_path).unwrap(),
    }
}
fn payload(b: &Image, id: &str, mutations: Vec<StateMutation>) -> (CommitRecordPayload, Image) {
    let mut a = b.clone();
    a.tree.apply_raw_mutations(&mutations);
    a.rev = a.tree.revision();
    a.root = a.tree.compute_state_root();
    a.tick += 1;
    let pkg = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    a.transition = compute_transition_root(
        &b.transition,
        &b.root,
        &a.root,
        pkg,
        id,
        &compute_delta_digest(&mutations),
    );
    let p = CommitRecordPayload {
        execution_id: ExecutionId::new(id.to_string()).unwrap(),
        package_digest: Sha256Digest::new(pkg.to_string()).unwrap(),
        pre_revision: b.rev,
        post_revision: a.rev,
        pre_state_root: b.root.clone(),
        post_state_root: a.root.clone(),
        prior_transition_root: b.transition.clone(),
        transition_root: a.transition.clone(),
        mutations,
    };
    let frame = CommitLogFrame {
        sequence_tick: a.tick,
        payload: p.clone(),
        checksum: CommitLogFrame::compute_checksum(a.tick, &p.encode_canonical()),
    };
    frame.write_to(&mut a.log).unwrap();
    (p, a)
}
fn accept(e: &StorageEngine, id: &str, ms: Vec<StateMutation>, policy: SyncPolicy) -> Image {
    let b = image(e);
    let (p, a) = payload(&b, id, ms);
    let ack = e.commit_record(a.tick, p).unwrap();
    let offset = b.log.len() as u64;
    match policy {
        SyncPolicy::FsyncPeriodic => assert_eq!(
            ack,
            DurabilityAcknowledgement::CommittedInMemory {
                sequence_tick: a.tick,
                file_offset: offset
            }
        ),
        _ => assert_eq!(
            ack,
            DurabilityAcknowledgement::DurableCommitted {
                sequence_tick: a.tick,
                file_offset: offset
            }
        ),
    }
    assert_eq!(image(e), a);
    a
}
fn run(case: &str, policy: SyncPolicy) {
    let d = tempfile::tempdir().unwrap();
    let e = StorageEngine::open(d.path(), policy).unwrap();
    let b = accept(
        &e,
        "exe_001",
        vec![
            StateMutation::put(b"keep", b"stable"),
            StateMutation::put(b"change", b"old"),
            StateMutation::put(b"remove", b"here"),
        ],
        policy,
    );
    let (mut p, a) = payload(
        &b,
        "exe_002",
        vec![
            StateMutation::put(b"change", b"updated"),
            StateMutation::delete(b"remove"),
            StateMutation::put(b"new", b"added"),
        ],
    );
    let mut tick = a.tick;
    match case {
        "sequence" => tick += 1,
        "pre" => p.pre_state_root = "bad".into(),
        "prior" => p.prior_transition_root = "bad".into(),
        "post" => p.post_state_root = "bad".into(),
        _ => e.writer.lock().unwrap().inject(
            if case == "always_sync" { "sync" } else { case },
            p.encode_canonical().len() as u64 - 1,
        ),
    }
    let err = e.commit_record(tick, p).unwrap_err();
    let after = image(&e);
    assert_eq!(after.tree, b.tree);
    assert_eq!(after.root, b.root);
    assert_eq!(after.rev, b.rev);
    assert_eq!(after.tick, b.tick);
    assert_eq!(after.transition, b.transition);
    println!(
        "CASE {case} {policy:?} before={} after={} result={err:?}",
        b.log.len(),
        after.log.len()
    );
    match case {
        "sequence" => assert!(matches!(
            err,
            EngineError::SequenceRegression {
                expected: 2,
                attempted: 3
            }
        )),
        "pre" | "prior" | "post" => {
            let prefix = match case {
                "pre" => "Pre-state root mismatch",
                "prior" => "Prior transition root mismatch",
                _ => "Post-state root mismatch",
            };
            assert!(matches!(err,EngineError::StateDivergence(ref msg) if msg.starts_with(prefix)));
        }
        "length" => assert!(matches!(
            err,
            EngineError::Frame(FrameError::PayloadLengthExceeded { .. })
        )),
        "seek" | "write1" => assert!(
            matches!(err,EngineError::Frame(FrameError::IoError(ref m)) if m.contains("os4-injected"))
        ),
        _ => {
            assert!(after.log.len() > b.log.len());
            assert!(a.log.starts_with(&after.log));
            if matches!(case, "sync" | "always_sync" | "flush") {
                assert_eq!(after.log, a.log)
            } else {
                assert!(after.log.len() < a.log.len())
            }
            // Check the public error and all write paths independently of recovery.
            let (valid, _) = payload(&b, "exe_003", vec![StateMutation::put(b"follow", b"valid")]);
            let fenced_files = reconciliation::files(d.path());
            let mut blocked = Vec::new();
            for op in ["snapshot", "compact", "commit", "commit"] {
                let result = match op {
                    "snapshot" => e.create_snapshot().map(|_| ()),
                    "compact" => e.compact().map(|_| ()),
                    _ => e.commit_record(a.tick, valid.clone()).map(|_| ()),
                };
                let same = image(&e) == after
                    && e.latest_snapshot.lock().unwrap().is_none()
                    && reconciliation::files(d.path()) == fenced_files;
                println!("FENCE {case} {op} result={result:?} unchanged={same}");
                blocked.push(same && result.is_err_and(|x| x.to_string().contains("write fenced")));
            }
            let message = err.to_string();
            assert!(
                message.contains("outcome unknown")
                    && message.contains("exe_002")
                    && message.contains("os4-injected"),
                "{message}"
            );
            assert!(blocked.into_iter().all(|x| x));
            return;
        }
    }
    assert_eq!(after, b);
    accept(
        &e,
        "exe_003",
        vec![StateMutation::put(b"follow", b"valid")],
        policy,
    );
    println!("FOLLOW {case} valid commit on same engine");
}
macro_rules! check {
    ($name:ident,$policy:ident) => {
        #[test]
        fn $name() {
            run(stringify!($name), SyncPolicy::$policy)
        }
    };
}
check!(sequence, FsyncOnCommit);
check!(pre, FsyncOnCommit);
check!(prior, FsyncOnCommit);
check!(post, FsyncOnCommit);
check!(length, FsyncOnCommit);
check!(seek, FsyncOnCommit);
check!(write1, FsyncOnCommit);
check!(partial, FsyncOnCommit);
check!(write2, FsyncOnCommit);
check!(write3, FsyncOnCommit);
check!(write4, FsyncOnCommit);
check!(write5, FsyncOnCommit);
check!(write6, FsyncOnCommit);
check!(sync, FsyncOnCommit);
check!(always_sync, FsyncAlways);
check!(flush, FsyncPeriodic);
#[test]
fn successful_writes_keep_acknowledgements_and_allow_maintenance() {
    for policy in [
        SyncPolicy::FsyncOnCommit,
        SyncPolicy::FsyncAlways,
        SyncPolicy::FsyncPeriodic,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let e = StorageEngine::open(dir.path(), policy).unwrap();
        for (id, value) in [("exe_001", b"one"), ("exe_002", b"two")] {
            accept(&e, id, vec![StateMutation::put(b"k", value)], policy);
        }
        assert_eq!(e.create_snapshot().unwrap().sequence_tick, 2);
        assert_eq!(e.compact().unwrap().pruned_records_count, 2);
    }
}

#[path = "os4_reconcile_tests.rs"]
mod reconciliation;

#[path = "os9_session.rs"]
mod os9_session;

#[path = "os4_pending_fault_tests.rs"]
mod pending_faults;

#[path = "os4_rejected_reservation_tests.rs"]
mod rejected_reservation;
