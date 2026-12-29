//! Synthetic peers use the production session and frame-verification path.
use beta001_harness::network::{ReplicationError, ReplicationReceiver, WireFrame};
use beta001_harness::storage::{DurabilityAcknowledgement, StorageEngine};
use ed25519_dalek::{Signer, SigningKey};
use std::time::Duration;

pub fn ingest(
    engine: &StorageEngine,
    frame: &WireFrame,
) -> Result<DurabilityAcknowledgement, ReplicationError> {
    let peer = SigningKey::from_bytes(&[44; 32]);
    let receiver =
        ReplicationReceiver::new(engine, "replica", Some(Duration::from_secs(60))).unwrap();
    receiver
        .set_peer("sender", peer.verifying_key(), true)
        .unwrap();
    let connection = receiver.connect();
    let challenge = connection.challenge(peer.verifying_key()).unwrap();
    let session = connection
        .authenticate(&peer.sign(&challenge.handshake_bytes()))
        .unwrap();
    let mut bytes = Vec::new();
    frame.write_to(&mut bytes).unwrap();
    connection.ingest(
        Some(&session),
        &bytes,
        Some(&peer.sign(&challenge.frame_bytes(&bytes))),
    )
}
