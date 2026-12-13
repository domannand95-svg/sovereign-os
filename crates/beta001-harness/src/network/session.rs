//! Receiver-owned replication sessions. One receiver per local replica.
//! The transport owns a connection for its lifetime and drops it on disconnect.
use super::{ReplicationError, WireFrame, WireMessageType, HANDSHAKE_PROTOCOL_VERSION_V1};
use crate::storage::{CommitRecordPayload, DurabilityAcknowledgement, FrameError, StorageEngine};
use ed25519_dalek::{Signature, VerifyingKey};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionError {
    Configuration,
    Untrusted,
    Handshake,
    Missing,
    Inactive,
    Expired,
    Forbidden,
    PeerProof,
    Primary,
    Envelope,
}
impl From<SessionError> for ReplicationError {
    fn from(value: SessionError) -> Self {
        Self::Session(value)
    }
}
use SessionError::*;

/// Public challenge context. The authoritative copy stays with the receiver.
#[derive(Clone, Debug)]
pub struct PeerChallenge {
    pub protocol: u16,
    pub cluster: String,
    pub replica: String,
    pub peer: String,
    pub fingerprint: [u8; 32],
    pub connection: u64,
    pub epoch: [u8; 32],
}
impl PeerChallenge {
    // Fixed-width integers are big endian. Each UTF-8 string is prefixed by
    // its u64 byte length. Both digests and the epoch are fixed 32-byte fields.
    fn context(&self, domain: &[u8]) -> Vec<u8> {
        let mut out = domain.to_vec();
        out.extend(self.protocol.to_be_bytes());
        for field in [&self.cluster, &self.replica, &self.peer] {
            out.extend((field.len() as u64).to_be_bytes());
            out.extend(field.as_bytes());
        }
        out.extend(self.fingerprint);
        out.extend(self.connection.to_be_bytes());
        out.extend(self.epoch);
        out
    }
    pub fn handshake_bytes(&self) -> Vec<u8> {
        self.context(b"replication-handshake-v1\0")
    }
    pub fn frame_bytes(&self, wire: &[u8]) -> Vec<u8> {
        let mut out = self.context(b"replication-peer-frame-v1\0");
        out.extend(blake3::hash(wire).as_bytes());
        out
    }
}

/// Opaque handle, never a stand-alone grant.
#[derive(Debug)]
pub struct VerifiedSession([u8; 32]);
struct Policy {
    peer: String,
    replicate: bool,
}
struct Binding {
    key: VerifyingKey,
    challenge: PeerChallenge,
    deadline: Option<Instant>,
}
#[derive(Default)]
struct Registry {
    next: u64,
    connections: HashMap<u64, Option<Binding>>,
    peers: HashMap<[u8; 32], Policy>,
}
impl Registry {
    fn invalidate(&mut self, key: &VerifyingKey, peer: Option<&str>) {
        self.peers
            .retain(|k, v| k != key.as_bytes() && Some(v.peer.as_str()) != peer);
        for slot in self.connections.values_mut() {
            if slot
                .as_ref()
                .is_some_and(|b| b.key == *key || Some(b.challenge.peer.as_str()) == peer)
            {
                *slot = None
            }
        }
    }
    fn current(
        &self,
        id: u64,
        session: &VerifiedSession,
        now: Instant,
    ) -> Result<&Binding, SessionError> {
        let b = self
            .connections
            .get(&id)
            .and_then(Option::as_ref)
            .ok_or(Inactive)?;
        if b.challenge.epoch != session.0 {
            return Err(Inactive);
        }
        if now >= b.deadline.ok_or(Inactive)? {
            return Err(Expired);
        }
        let rule = self.peers.get(b.key.as_bytes()).ok_or(Forbidden)?;
        if rule.peer != b.challenge.peer || !rule.replicate {
            return Err(Forbidden);
        }
        Ok(b)
    }
}

pub struct ReplicationReceiver<'a> {
    engine: &'a StorageEngine,
    cluster: String,
    replica: String,
    primary: VerifyingKey,
    lifetime: Duration,
    registry: Mutex<Registry>,
    #[cfg(test)]
    pub(crate) probe: super::probe::Probe,
}

impl<'a> ReplicationReceiver<'a> {
    /// Local pins are immutable for this receiver. Replace it when repinning.
    pub fn new(
        engine: &'a StorageEngine,
        replica: &str,
        lifetime: Option<Duration>,
    ) -> Result<Self, SessionError> {
        let cluster = std::env::var("SOVEREIGN_REPLICA_CLUSTER").map_err(|_| Configuration)?;
        let pin = std::env::var("SOVEREIGN_PRIMARY_KEY").map_err(|_| Configuration)?;
        let mut bytes = [0; 32];
        hex::decode_to_slice(pin, &mut bytes).map_err(|_| Configuration)?;
        Self::configured(
            engine,
            &cluster,
            replica,
            VerifyingKey::from_bytes(&bytes).map_err(|_| Configuration)?,
            lifetime,
        )
    }
    pub(crate) fn configured(
        engine: &'a StorageEngine,
        cluster: &str,
        replica: &str,
        primary: VerifyingKey,
        lifetime: Option<Duration>,
    ) -> Result<Self, SessionError> {
        let lifetime = lifetime.ok_or(Configuration)?;
        if cluster.trim().is_empty()
            || replica.trim().is_empty()
            || primary.is_weak()
            || lifetime.is_zero()
            || Instant::now().checked_add(lifetime).is_none()
        {
            return Err(Configuration);
        }
        Ok(Self {
            engine,
            cluster: cluster.into(),
            replica: replica.into(),
            primary,
            lifetime,
            registry: Mutex::default(),
            #[cfg(test)]
            probe: Default::default(),
        })
    }
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = *self.probe.time.lock().unwrap() {
            return now;
        }
        Instant::now()
    }
    /// Local administration only. Any change also invalidates pending handshakes.
    pub fn set_peer(
        &self,
        peer: &str,
        key: VerifyingKey,
        replicate: bool,
    ) -> Result<(), SessionError> {
        if peer.trim().is_empty() || key == self.primary || key.is_weak() {
            return Err(Configuration);
        }
        let mut state = self.registry.lock().unwrap();
        state.invalidate(&key, Some(peer));
        state.peers.insert(
            key.to_bytes(),
            Policy {
                peer: peer.into(),
                replicate,
            },
        );
        Ok(())
    }
    pub fn revoke(&self, key: VerifyingKey) {
        let mut state = self.registry.lock().unwrap();
        state.invalidate(&key, None);
        #[cfg(test)]
        self.probe.record("revoke");
    }
    pub fn connect(&self) -> ReplicationConnection<'_> {
        let mut state = self.registry.lock().unwrap();
        state.next = state
            .next
            .checked_add(1)
            .expect("connection ID space exhausted");
        let id = state.next;
        state.connections.insert(id, None);
        ReplicationConnection { receiver: self, id }
    }
}

pub struct ReplicationConnection<'a> {
    receiver: &'a ReplicationReceiver<'a>,
    id: u64,
}
impl Drop for ReplicationConnection<'_> {
    fn drop(&mut self) {
        self.disconnect();
    }
}

// Created only at the admission point. Private and consumed once.
struct Admitted(WireFrame);

impl ReplicationConnection<'_> {
    pub fn disconnect(&self) {
        self.receiver
            .registry
            .lock()
            .unwrap()
            .connections
            .remove(&self.id);
    }
    pub fn challenge(&self, key: VerifyingKey) -> Result<PeerChallenge, SessionError> {
        let r = self.receiver;
        let mut state = r.registry.lock().unwrap();
        *state.connections.get_mut(&self.id).ok_or(Inactive)? = None;
        let peer = state
            .peers
            .get(key.as_bytes())
            .ok_or(Untrusted)?
            .peer
            .clone();
        let mut epoch = [0; 32];
        getrandom::fill(&mut epoch).map_err(|_| Configuration)?;
        let challenge = PeerChallenge {
            protocol: HANDSHAKE_PROTOCOL_VERSION_V1,
            cluster: r.cluster.clone(),
            replica: r.replica.clone(),
            peer,
            fingerprint: *blake3::hash(key.as_bytes()).as_bytes(),
            connection: self.id,
            epoch,
        };
        state.connections.insert(
            self.id,
            Some(Binding {
                key,
                challenge: challenge.clone(),
                deadline: None,
            }),
        );
        Ok(challenge)
    }
    pub fn authenticate(&self, signature: &Signature) -> Result<VerifiedSession, SessionError> {
        let r = self.receiver;
        let mut state = r.registry.lock().unwrap();
        let slot = state.connections.get_mut(&self.id).ok_or(Inactive)?;
        if slot.as_ref().is_some_and(|b| b.deadline.is_some()) {
            return Err(Inactive);
        }
        let mut b = slot.take().ok_or(Inactive)?;
        b.key
            .verify_strict(&b.challenge.handshake_bytes(), signature)
            .map_err(|_| Handshake)?;
        b.deadline = Some(r.now().checked_add(r.lifetime).ok_or(Configuration)?);
        let session = VerifiedSession(b.challenge.epoch);
        *slot = Some(b);
        Ok(session)
    }
    /// The transport supplies this live connection and exactly one encoded frame.
    pub fn ingest(
        &self,
        session: Option<&VerifiedSession>,
        wire: &[u8],
        proof: Option<&Signature>,
    ) -> Result<DurabilityAcknowledgement, ReplicationError> {
        let r = self.receiver;
        let session = session.ok_or(Missing)?;
        let (key, challenge) = {
            let state = r.registry.lock().unwrap();
            let b = state.current(self.id, session, r.now())?;
            (b.key, b.challenge.clone())
        };
        let mut bytes = wire;
        let frame = WireFrame::read_from(&mut bytes, 16 * 1024 * 1024).map_err(|_| Envelope)?;
        if !bytes.is_empty() {
            return Err(Envelope.into());
        }
        if frame.msg_type != WireMessageType::CommitFrame {
            return Err(ReplicationError::InvalidMessageType(frame.msg_type));
        }
        key.verify_strict(&challenge.frame_bytes(wire), proof.ok_or(PeerProof)?)
            .map_err(|_| PeerProof)?;
        if frame.payload.len() < 64 {
            return Err(Primary.into());
        }
        let (signature, body) = frame.payload.split_at(64);
        crate::approval::verify_with_key(
            &hex::encode(r.primary.as_bytes()),
            b"replication-v1",
            &(
                &r.cluster,
                frame.sequence_tick,
                blake3::hash(body).to_hex().as_str(),
            ),
            &hex::encode(signature),
        )
        .map_err(|_| Primary)?;
        #[cfg(test)]
        {
            r.probe.record("checked");
            r.probe.boundary("before");
        }
        let admitted = {
            // This lock orders the single-frame admission against every invalidation.
            // A later revocation cannot cancel the storage operation already admitted.
            let state = r.registry.lock().unwrap();
            state.current(self.id, session, r.now())?;
            #[cfg(test)]
            r.probe.record("admit");
            Admitted(frame)
        };
        #[cfg(test)]
        r.probe.boundary("after");
        self.process(admitted)
    }

    fn process(
        &self,
        Admitted(frame): Admitted,
    ) -> Result<DurabilityAcknowledgement, ReplicationError> {
        let r = self.receiver;
        #[cfg(test)]
        r.probe.record("decode");
        let body = &frame.payload[64..];
        let payload = CommitRecordPayload::decode_canonical(body)?;
        if payload.encode_canonical() != body {
            return Err(FrameError::MalformedPayload("Noncanonical commit".into()).into());
        }
        let current_tick = r.engine.current_sequence_tick();
        if frame.sequence_tick <= current_tick {
            return Err(ReplicationError::ReplayDetected {
                current_tick,
                attempted_tick: frame.sequence_tick,
            });
        }
        if frame.sequence_tick != current_tick + 1 {
            return Err(ReplicationError::SequenceGapDetected {
                expected_tick: current_tick + 1,
                received_tick: frame.sequence_tick,
            });
        }
        #[cfg(test)]
        r.probe.record("storage");
        Ok(r.engine.commit_record(frame.sequence_tick, payload)?)
    }
}
