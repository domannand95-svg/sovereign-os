//! ADAM-014-C / 014-D: One-Way Verified State Replication & Replay Shield
//!
//! Enables primary-to-replica state replication over SOVWIRE1 framing with
//! strict sequence tick monotonicity, lineage verification, and replay rejection.

use super::wire::{WireError, WireFrame, WireMessageType};
use super::SessionError;
use crate::storage::{CommitRecordPayload, EngineError, FrameError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplicationError {
    ReplayDetected {
        current_tick: u64,
        attempted_tick: u64,
    },
    SequenceGapDetected {
        expected_tick: u64,
        received_tick: u64,
    },
    InvalidMessageType(WireMessageType),
    Session(SessionError),
    Engine(EngineError),
    Frame(FrameError),
    Wire(WireError),
}

impl From<EngineError> for ReplicationError {
    fn from(err: EngineError) -> Self {
        Self::Engine(err)
    }
}

impl From<FrameError> for ReplicationError {
    fn from(err: FrameError) -> Self {
        Self::Frame(err)
    }
}

impl From<WireError> for ReplicationError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

impl std::fmt::Display for ReplicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReplayDetected {
                current_tick,
                attempted_tick,
            } => {
                write!(
                    f,
                    "Replay rejected: current sequence tick is {}, attempted tick was {}",
                    current_tick, attempted_tick
                )
            }
            Self::SequenceGapDetected {
                expected_tick,
                received_tick,
            } => {
                write!(
                    f,
                    "Sequence gap rejected: expected tick {}, received tick {}",
                    expected_tick, received_tick
                )
            }
            Self::InvalidMessageType(t) => {
                write!(f, "Invalid message type for state replication: {:?}", t)
            }
            Self::Session(e) => write!(f, "Replication session refused: {e:?}"),
            Self::Engine(e) => write!(f, "Replication storage engine error: {}", e),
            Self::Frame(e) => write!(f, "Replication frame error: {}", e),
            Self::Wire(e) => write!(f, "Replication wire error: {}", e),
        }
    }
}

impl std::error::Error for ReplicationError {}

pub struct StateReplicator;

impl StateReplicator {
    /// Encapsulates a committed transaction record into a canonical WireFrame for transmission.
    pub fn create_commit_wire_frame(
        sequence_tick: u64,
        payload: &CommitRecordPayload,
    ) -> WireFrame {
        let payload_bytes = payload.encode_canonical();
        WireFrame::new(WireMessageType::CommitFrame, sequence_tick, payload_bytes)
    }

    /// Sign only with the primary key held outside the replica.
    pub fn signed_commit(
        cluster: &str,
        key: &ed25519_dalek::SigningKey,
        tick: u64,
        payload: &CommitRecordPayload,
    ) -> WireFrame {
        use ed25519_dalek::Signer;
        let body = payload.encode_canonical();
        let mut message = b"replication-v1\0".to_vec();
        serde_json::to_writer(
            &mut message,
            &(cluster, tick, blake3::hash(&body).to_hex().as_str()),
        )
        .expect("serializing primitive values");
        let mut signed = key.sign(&message).to_bytes().to_vec();
        signed.extend_from_slice(&body);
        WireFrame::new(WireMessageType::CommitFrame, tick, signed)
    }
}
