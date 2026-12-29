use super::reconciliation::files;
use super::*;
use crate::network::{
    HandshakeController, HandshakePayload, PeerChallenge, ReplicationConnection as Conn,
    ReplicationError as Error, ReplicationReceiver as Receiver, SessionError as Denial,
    StateReplicator, VerifiedSession, WireFrame,
};
use ed25519_dalek::{Signature, Signer, SigningKey};
use std::time::{Duration, Instant};
const TTL: Duration = Duration::from_secs(20);
fn primary() -> SigningKey {
    SigningKey::from_bytes(&[32; 32])
}
fn peer() -> SigningKey {
    SigningKey::from_bytes(&[44; 32])
}
fn receiver(e: &StorageEngine, allowed: bool) -> Receiver<'_> {
    let r =
        Receiver::configured(e, "test", "replica", primary().verifying_key(), Some(TTL)).unwrap();
    r.set_peer("sender", peer().verifying_key(), allowed)
        .unwrap();
    r
}
fn authorize(c: &Conn<'_>) -> (PeerChallenge, VerifiedSession) {
    let challenge = c.challenge(peer().verifying_key()).unwrap();
    let s = c
        .authenticate(&peer().sign(&challenge.handshake_bytes()))
        .unwrap();
    (challenge, s)
}
fn encode(f: &WireFrame) -> Vec<u8> {
    let mut raw = vec![];
    f.write_to(&mut raw).unwrap();
    raw
}
fn signed(tick: u64, p: &CommitRecordPayload) -> Vec<u8> {
    encode(&StateReplicator::signed_commit("test", &primary(), tick, p))
}
fn proof(ctx: &PeerChallenge, body: &[u8]) -> Signature {
    peer().sign(&ctx.frame_bytes(body))
}
pub(super) fn ingest(e: &StorageEngine, f: &WireFrame) -> Result<DurabilityAcknowledgement, Error> {
    let r = receiver(e, true);
    let c = r.connect();
    let (ctx, s) = authorize(&c);
    let raw = encode(f);
    c.ingest(Some(&s), &raw, Some(&proof(&ctx, &raw)))
}
struct Fixture {
    _dir: tempfile::TempDir,
    e: StorageEngine,
    p: CommitRecordPayload,
    after: Image,
    raw: Vec<u8>,
}
impl Fixture {
    fn new() -> Self {
        let d = tempfile::tempdir().unwrap();
        let e = StorageEngine::open(d.path(), SyncPolicy::FsyncOnCommit).unwrap();
        let seed = accept(
            &e,
            "exe_seed",
            vec![StateMutation::put(b"key", b"seed")],
            SyncPolicy::FsyncOnCommit,
        );
        e.create_snapshot().unwrap();
        let (p, after) = payload(&seed, "exe_A", vec![StateMutation::put(b"key", b"A")]);
        let raw = signed(2, &p);
        Self {
            _dir: d,
            e,
            p,
            after,
            raw,
        }
    }
    fn denied(
        &self,
        r: &Receiver<'_>,
        expected: Denial,
        run: impl FnOnce() -> Result<DurabilityAcknowledgement, Error>,
    ) {
        let b = image(&self.e);
        let saved = files(&self.e.storage_dir);
        r.probe.events.lock().unwrap().clear();
        assert_eq!(run(), Err(Error::Session(expected)));
        let events = r.probe.events.lock().unwrap().clone();
        assert!(!events
            .iter()
            .any(|event| matches!(*event, "admit" | "decode" | "storage")));
        assert_eq!(b, image(&self.e));
        assert_eq!(saved, files(&self.e.storage_dir));
        let copy = tempfile::tempdir().unwrap();
        for (name, data) in saved {
            fs::write(copy.path().join(name), data).unwrap();
        }
        let recovered = StorageEngine::open(copy.path(), SyncPolicy::FsyncOnCommit).unwrap();
        assert_eq!(b, image(&recovered));
        println!("refusal={expected:?} events={events:?} unchanged=true copy=true");
    }
}
#[test]
fn s1_missing_session_even_after_metadata() {
    let f = Fixture::new();
    let r = receiver(&f.e, true);
    let c = r.connect();
    let metadata = HandshakeController::verify_incoming(
        "test",
        &HandshakePayload {
            node_id: "sender".into(),
            cluster_id: "test".into(),
            protocol_version: 1,
            sequence_tick: 1,
            state_root: f.e.current_state_root(),
            transition_root: f.e.current_transition_root(),
        },
    )
    .unwrap();
    assert_eq!(metadata.peer_node_id, "sender");
    let ctx = c.challenge(peer().verifying_key()).unwrap();
    f.denied(&r, Denial::Missing, || {
        c.ingest(None, &f.raw, Some(&proof(&ctx, &f.raw)))
    });
}
#[test]
fn s2_trusted_without_permission() {
    let f = Fixture::new();
    let r = receiver(&f.e, false);
    let c = r.connect();
    let (ctx, s) = authorize(&c);
    let sig = proof(&ctx, &f.raw);
    peer()
        .verifying_key()
        .verify_strict(&ctx.frame_bytes(&f.raw), &sig)
        .unwrap();
    let frame = WireFrame::read_from(f.raw.as_slice(), 16 * 1024 * 1024).unwrap();
    let body = f.p.encode_canonical();
    let mut msg = b"replication-v1\0".to_vec();
    serde_json::to_writer(
        &mut msg,
        &("test", 2, blake3::hash(&body).to_hex().as_str()),
    )
    .unwrap();
    primary()
        .verifying_key()
        .verify_strict(&msg, &Signature::from_slice(&frame.payload[..64]).unwrap())
        .unwrap();
    f.denied(&r, Denial::Forbidden, || {
        c.ingest(Some(&s), &f.raw, Some(&sig))
    });
}
#[test]
fn s3_authorized_once() {
    let f = Fixture::new();
    let r = receiver(&f.e, true);
    let c = r.connect();
    let (ctx, s) = authorize(&c);
    let offset = image(&f.e).log.len() as u64;
    let invoke = || c.ingest(Some(&s), &f.raw, Some(&proof(&ctx, &f.raw)));
    assert_eq!(
        invoke(),
        Ok(DurabilityAcknowledgement::DurableCommitted {
            sequence_tick: 2,
            file_offset: offset
        })
    );
    assert_eq!(image(&f.e), f.after);
    let saved = files(&f.e.storage_dir);
    assert!(matches!(
        invoke(),
        Err(Error::ReplayDetected {
            current_tick: 2,
            attempted_tick: 2
        })
    ));
    assert_eq!(files(&f.e.storage_dir), saved);
    assert_eq!(image(&f.e), f.after);
    assert_eq!(
        r.probe
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|x| **x == "storage")
            .count(),
        1
    );
}
#[test]
fn s4_primary_and_peer_independent() {
    let f = Fixture::new();
    let r = receiver(&f.e, true);
    let c = r.connect();
    assert_eq!(
        c.challenge(primary().verifying_key()).unwrap_err(),
        Denial::Untrusted
    );
    let h = c.challenge(peer().verifying_key()).unwrap();
    assert_eq!(
        c.authenticate(&primary().sign(&h.handshake_bytes()))
            .unwrap_err(),
        Denial::Handshake
    );
    let (ctx, s) = authorize(&c);
    f.denied(&r, Denial::PeerProof, || c.ingest(Some(&s), &f.raw, None));
    f.denied(&r, Denial::PeerProof, || {
        c.ingest(
            Some(&s),
            &f.raw,
            Some(&primary().sign(&ctx.frame_bytes(&f.raw))),
        )
    });
    for frame in [
        StateReplicator::signed_commit("test", &peer(), 2, &f.p),
        StateReplicator::create_commit_wire_frame(2, &f.p),
    ] {
        let raw = encode(&frame);
        f.denied(&r, Denial::Primary, || {
            c.ingest(Some(&s), &raw, Some(&proof(&ctx, &raw)))
        });
    }
}
#[test]
fn s5_context_and_exact_bytes() {
    let f = Fixture::new();
    let r = receiver(&f.e, true);
    let c = r.connect();
    let (ctx, s) = authorize(&c);
    let original = proof(&ctx, &f.raw);
    for field in 0..7 {
        let mut other = ctx.clone();
        match field {
            0 => other.cluster.push('x'),
            1 => other.replica.push('x'),
            2 => other.peer.push('x'),
            3 => other.epoch[0] ^= 1,
            4 => other.connection += 1,
            5 => other.fingerprint[0] ^= 1,
            _ => other.protocol += 1,
        }
        f.denied(&r, Denial::PeerProof, || {
            c.ingest(Some(&s), &f.raw, Some(&proof(&other, &f.raw)))
        });
    }
    let d = r.connect();
    let _ = authorize(&d);
    f.denied(&r, Denial::Inactive, || {
        d.ingest(Some(&s), &f.raw, Some(&original))
    });
    let (changed, _) = payload(
        &image(&f.e),
        "exe_other",
        vec![StateMutation::put(b"other", b"v")],
    );
    let raw = signed(2, &changed);
    f.denied(&r, Denial::PeerProof, || {
        c.ingest(Some(&s), &raw, Some(&original))
    });
    let mut extra = f.raw.clone();
    extra.push(0);
    f.denied(&r, Denial::Envelope, || {
        c.ingest(Some(&s), &extra, Some(&proof(&ctx, &extra)))
    });
    let mut broken = f.raw.clone();
    *broken.last_mut().unwrap() ^= 1;
    f.denied(&r, Denial::Envelope, || {
        c.ingest(Some(&s), &broken, Some(&proof(&ctx, &broken)))
    });
    let mut body = f.p.encode_canonical();
    body.push(0);
    let mut msg = b"replication-v1\0".to_vec();
    serde_json::to_writer(
        &mut msg,
        &("test", 2, blake3::hash(&body).to_hex().as_str()),
    )
    .unwrap();
    let mut buf = primary().sign(&msg).to_bytes().to_vec();
    buf.extend(body);
    let noncanonical = encode(&WireFrame::new(
        crate::network::WireMessageType::CommitFrame,
        2,
        buf,
    ));
    let before = files(&f.e.storage_dir);
    let b = image(&f.e);
    assert!(matches!(
        c.ingest(Some(&s), &noncanonical, Some(&proof(&ctx, &noncanonical))),
        Err(Error::Frame(_))
    ));
    assert_eq!(b, image(&f.e));
    assert_eq!(before, files(&f.e.storage_dir));
}

#[test]
fn s6_deadline_and_configuration() {
    let f = Fixture::new();
    for ttl in [None, Some(Duration::ZERO), Some(Duration::MAX)] {
        assert!(matches!(
            Receiver::configured(&f.e, "test", "replica", primary().verifying_key(), ttl),
            Err(Denial::Configuration)
        ));
    }
    let r = receiver(&f.e, true);
    let now = Instant::now();
    *r.probe.time.lock().unwrap() = Some(now);
    let c = r.connect();
    let (ctx, s) = authorize(&c);
    *r.probe.time.lock().unwrap() = Some(now + TTL - Duration::from_nanos(1));
    c.ingest(Some(&s), &f.raw, Some(&proof(&ctx, &f.raw)))
        .unwrap();
    *r.probe.time.lock().unwrap() = Some(now + TTL);
    let (p, _) = payload(&f.after, "exe_B", vec![StateMutation::put(b"later", b"b")]);
    let raw = signed(3, &p);
    f.denied(&r, Denial::Expired, || {
        c.ingest(Some(&s), &raw, Some(&proof(&ctx, &raw)))
    });
}
#[test]
fn s6_replacement_and_permission_restoration() {
    let f = Fixture::new();
    let r = receiver(&f.e, true);
    let c = r.connect();
    let (old, s) = authorize(&c);
    let old_proof = proof(&old, &f.raw);
    let next = c.challenge(peer().verifying_key()).unwrap();
    assert_ne!(old.epoch, next.epoch);
    f.denied(&r, Denial::Inactive, || {
        c.ingest(Some(&s), &f.raw, Some(&old_proof))
    });
    assert_eq!(
        c.authenticate(&peer().sign(&old.handshake_bytes()))
            .unwrap_err(),
        Denial::Handshake
    );
    let (ctx, fresh) = authorize(&c);
    assert_eq!(
        c.authenticate(&peer().sign(&ctx.handshake_bytes()))
            .unwrap_err(),
        Denial::Inactive
    );
    f.denied(&r, Denial::PeerProof, || {
        c.ingest(Some(&fresh), &f.raw, Some(&old_proof))
    });
    r.set_peer("sender", peer().verifying_key(), false).unwrap();
    let (denied, restricted) = authorize(&c);
    f.denied(&r, Denial::Forbidden, || {
        c.ingest(Some(&restricted), &f.raw, Some(&proof(&denied, &f.raw)))
    });
    r.set_peer("sender", peer().verifying_key(), true).unwrap();
    for (ch, session) in [(&ctx, &fresh), (&denied, &restricted)] {
        f.denied(&r, Denial::Inactive, || {
            c.ingest(Some(session), &f.raw, Some(&proof(ch, &f.raw)))
        });
    }
    let (ctx, auth) = authorize(&c);
    c.ingest(Some(&auth), &f.raw, Some(&proof(&ctx, &f.raw)))
        .unwrap();
    assert_eq!(image(&f.e), f.after);
}
#[test]
fn s6_disconnect_restart_and_revoked_key() {
    let f = Fixture::new();
    let r = receiver(&f.e, true);
    let c = r.connect();
    let (ctx, s) = authorize(&c);
    let sig = proof(&ctx, &f.raw);
    c.disconnect();
    f.denied(&r, Denial::Inactive, || {
        c.ingest(Some(&s), &f.raw, Some(&sig))
    });
    let d = r.connect();
    let (new, live) = authorize(&d);
    f.denied(&r, Denial::PeerProof, || {
        d.ingest(Some(&live), &f.raw, Some(&sig))
    });
    r.revoke(peer().verifying_key());
    f.denied(&r, Denial::Inactive, || {
        d.ingest(Some(&live), &f.raw, Some(&proof(&new, &f.raw)))
    });
    assert_eq!(
        d.challenge(peer().verifying_key()).unwrap_err(),
        Denial::Untrusted
    );
    drop(d);
    drop(c);
    drop(r);
    let other = receiver(&f.e, true);
    let c = other.connect();
    let (ch, fresh) = authorize(&c);
    assert_ne!(ctx.epoch, ch.epoch);
    f.denied(&other, Denial::Inactive, || {
        c.ingest(Some(&s), &f.raw, Some(&sig))
    });
    f.denied(&other, Denial::PeerProof, || {
        c.ingest(Some(&fresh), &f.raw, Some(&sig))
    });
}
fn ordered(first: &str, fault: &str) {
    let f = Fixture::new();
    let r = receiver(&f.e, true);
    let c = r.connect();
    let (ctx, s) = authorize(&c);
    let initial = image(&f.e);
    let before = files(&f.e.storage_dir);
    let now = Instant::now();
    *r.probe.time.lock().unwrap() = Some(now);
    let pause = if first == "admit" { "after" } else { "before" };
    let (reached, resume) = r.probe.stop_at(pause);
    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            if fault != "none" {
                f.e.writer.lock().unwrap().inject(fault, u64::MAX);
            }
            c.ingest(Some(&s), &f.raw, Some(&proof(&ctx, &f.raw)))
        });
        // Watchdog only. Rendezvous channels, never the timeout, establish the order.
        reached.recv_timeout(Duration::from_secs(30)).unwrap();
        if first == "expiry" {
            *r.probe.time.lock().unwrap() = Some(now + TTL);
        } else {
            r.revoke(peer().verifying_key());
        }
        resume.send(()).unwrap();
        worker.join().unwrap()
    });
    let events = r.probe.events.lock().unwrap().clone();
    println!("ORDER first={first} fault={fault} events={events:?} result={result:?}");
    if first != "admit" {
        if first == "expiry" {
            assert_eq!(events, ["checked"]);
            assert_eq!(result, Err(Error::Session(Denial::Expired)));
        } else {
            assert_eq!(events, ["checked", "revoke"]);
            assert_eq!(result, Err(Error::Session(Denial::Inactive)));
        }
        assert_eq!(before, files(&f.e.storage_dir));
        assert_eq!(initial, image(&f.e));
        let copy = tempfile::tempdir().unwrap();
        for (name, data) in before {
            fs::write(copy.path().join(name), data).unwrap();
        }
        let e = StorageEngine::open(copy.path(), SyncPolicy::FsyncOnCommit).unwrap();
        assert_eq!(initial, image(&e));
        return;
    }
    assert_eq!(events, ["checked", "admit", "revoke", "decode", "storage"]);
    if fault == "write1" {
        assert!(
            matches!(result,Err(Error::Engine(EngineError::Frame(FrameError::IoError(ref why)))) if why.contains("os4-injected"))
        );
        assert_eq!(image(&f.e), initial);
        assert_eq!(files(&f.e.storage_dir), before);
    } else if fault == "sync" {
        assert!(
            matches!(result,Err(Error::Engine(EngineError::OutcomeUnknown{sequence_tick:2,execution_id,..})) if execution_id==f.p.execution_id)
        );
        assert!(f.e.storage_dir.join("commit.pending").exists());
        assert_eq!(image(&f.e).log, f.after.log);
        assert_eq!(image(&f.e).tree, initial.tree);
    } else {
        assert_eq!(
            result,
            Ok(DurabilityAcknowledgement::DurableCommitted {
                sequence_tick: 2,
                file_offset: initial.log.len() as u64
            })
        );
        assert_eq!(image(&f.e), f.after);
    }
    let state = image(&f.e);
    let saved = files(&f.e.storage_dir);
    let (p, _) = payload(&state, "exe_next", vec![StateMutation::put(b"next", b"z")]);
    let raw = signed(state.tick + 1, &p);
    assert_eq!(
        c.ingest(Some(&s), &raw, Some(&proof(&ctx, &raw))),
        Err(Error::Session(Denial::Inactive))
    );
    assert_eq!(*r.probe.events.lock().unwrap(), events);
    assert_eq!(state, image(&f.e));
    assert_eq!(saved, files(&f.e.storage_dir));
    let copy = tempfile::tempdir().unwrap();
    for (name, data) in saved {
        fs::write(copy.path().join(name), data).unwrap();
    }
    let reopened = StorageEngine::open(copy.path(), SyncPolicy::FsyncOnCommit).unwrap();
    assert_eq!(
        image(&reopened),
        if fault == "write1" { initial } else { f.after }
    );
}
#[test]
fn s6_revocation_first() {
    ordered("revoke", "none")
}
#[test]
fn s6_admission_first() {
    ordered("admit", "none")
}
#[test]
fn s6_admission_first_unknown() {
    ordered("admit", "sync")
}
#[test]
fn s6_expiry_while_waiting() {
    ordered("expiry", "none")
}

#[test]
fn s6_admission_first_definite_rejection() {
    ordered("admit", "write1")
}
