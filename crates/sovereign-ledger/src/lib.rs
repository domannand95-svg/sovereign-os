//! The `sovereign-ledger` crate implements the absolute chronological sequence
//! substrate for Sovereign OS.

pub mod append;
pub mod checksum;
pub mod config;
pub mod domain_integration;
pub mod error;
pub mod lsn;
pub mod record;
pub mod replay;
pub mod segment;
pub mod snapshot;

pub use append::{AppendCommitStage, LedgerAppendEngine};
pub use checksum::crc32c;
pub use config::LedgerConfig;
pub use error::LedgerError;
pub use lsn::Lsn;
pub use record::{
    EventRecord, EventType, EVENT_TYPE_OFFSET, LSN_OFFSET, PAYLOAD_LEN_OFFSET, PAYLOAD_OFFSET,
    RECORD_CHECKSUM_LEN, RECORD_HEADER_LEN,
};
pub use replay::ReplayIterator;
pub use segment::LedgerSegment;

pub use snapshot::{
    snapshot_candidates_descending, write_snapshot_with_root, LedgerSnapshotManager,
    SnapshotCandidate, SnapshotDiscovery, SnapshotHeader, LEGACY_SNAPSHOT_FORMAT_VERSION,
    LEGACY_SNAPSHOT_HEADER_LEN, SNAPSHOT_CHECKSUM_LEN, SNAPSHOT_FORMAT_VERSION,
    SNAPSHOT_HEADER_LEN, SNAPSHOT_MAGIC,
};

pub use error::{
    FallbackReason, RejectedSnapshot, RejectionReason, RestorationError, RestorationResult,
};

pub mod state_root;

pub use state_root::{compute_state_root, compute_state_root_from_encoded, DOMAIN_SEPARATOR};
mod reconcile;
mod restore;
mod scan;
mod segment_buffer;
mod tail;
mod witness;
pub use reconcile::set_aside_unacknowledged_record;
pub use restore::{
    initialize_from_snapshot_or_replay, RestorationDiagnostics, RestorationOutcome,
    RestorationSource, SnapshotValidationCounters,
};
pub use tail::{discover_ledger_tail, TailDiscovery};
