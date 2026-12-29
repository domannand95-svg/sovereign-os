//! Canonical governed-evidence records for Sovereign OS.
//!
//! This crate implements the canonical governed-evidence envelope plus the
//! read-only cross-record admission boundary defined by `SPEC-EV-001`.
//! Evidence admission does not grant capability or execution authority.

use sovereign_registry::IdentityId;
use std::collections::HashSet;
use std::fmt;

pub mod authorization_receipt;
pub mod execution_projection;
pub mod execution_receipt;
pub mod governance_admission;
pub mod governance_projection;

mod admission;
mod chain;
mod claim;
mod disposition;
mod dispute;
mod failed_attempt;
mod identity;
mod ledger;
mod method;
mod objective;
mod reconstruction;
mod reviewer_finding;
mod source;
mod uncertainty;

pub use admission::{
    evaluate_admission, AdmittedRecordEquivalence, AuthoritativeA05ReferenceActivation,
    AuthoritativeCanonicalIdentity, AuthoritativeDisputeResolution, AuthoritativeIndependence,
    AuthoritativeRelationshipCycle, AuthoritativeRetryOrdering, DispositionEvidenceRequirements,
    EvidenceAdmissionAuthority, EvidenceAdmissionAuthorityError, EvidenceAdmissionError,
    EvidenceAdmissionResult, EvidenceAdmissionStateRef, EvidenceRelationshipKind,
    ExternalIdentityKind, RecordKindRequirement, ReviewerIndependenceRequirement,
};
pub use claim::{ClaimError, ClaimKind, ClaimPayload, Substantiation};

pub use disposition::{DispositionDecision, DispositionError, DispositionPayload};

pub use dispute::{DisputeError, DisputePayload, DisputeStatus};

pub use failed_attempt::{FailedAttemptError, FailedAttemptPayload, FailureKind};

pub use identity::*;

pub use ledger::{AuditEventType, AuditLedgerEntry, AuditLedgerError};

pub use chain::{AuditLedgerChain, AuditLedgerChainError};

pub use execution_projection::{ExecutionProjectionAdapter, ExecutionProjectionError};

pub use method::{MethodError, MethodPayload};
pub use objective::{ObjectiveError, ObjectivePayload, MAX_LIST_ITEMS, MAX_TEXT_FIELD_LEN};

pub use reconstruction::{AuditReconstructionReport, ReconstructionAnomaly, ReconstructionStatus};

pub use reviewer_finding::{
    FindingKind, FindingSeverity, IndependenceResult, ReviewerFindingError, ReviewerFindingPayload,
};

pub use source::{DigestAlgorithm, SourceError, SourcePayload};

pub use uncertainty::{UncertaintyError, UncertaintyKind, UncertaintyPayload};

pub const EVIDENCE_SCHEMA_VERSION: u16 = 1;
pub const MAX_EVIDENCE_PARENTS: usize = 64;
pub const MAX_EVIDENCE_PAYLOAD_LEN: usize = 1024 * 1024;

const EVIDENCE_DOMAIN_SEPARATOR: &[u8] = b"SOVEREIGN_EVIDENCE_V1";
const ID_LEN: usize = 32;
const FIXED_ENVELOPE_LEN: usize = 2 + 1 + (3 * ID_LEN) + 2 + 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum RecordKind {
    Objective = 0x01,
    Claim = 0x02,
    Source = 0x03,
    Method = 0x04,
    Uncertainty = 0x05,
    FailedAttempt = 0x06,
    ReviewerFinding = 0x07,
    Dispute = 0x08,
    Disposition = 0x09,
}

impl RecordKind {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    fn from_u8(value: u8) -> Result<Self, EvidenceError> {
        match value {
            0x01 => Ok(Self::Objective),
            0x02 => Ok(Self::Claim),
            0x03 => Ok(Self::Source),
            0x04 => Ok(Self::Method),
            0x05 => Ok(Self::Uncertainty),
            0x06 => Ok(Self::FailedAttempt),
            0x07 => Ok(Self::ReviewerFinding),
            0x08 => Ok(Self::Dispute),
            0x09 => Ok(Self::Disposition),
            _ => Err(EvidenceError::UnknownRecordKind(value)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordId([u8; ID_LEN]);

impl RecordId {
    pub const fn from_bytes(bytes: [u8; ID_LEN]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; ID_LEN] {
        &self.0
    }

    pub fn is_zero(&self) -> bool {
        self.0.iter().all(|byte| *byte == 0)
    }
}

impl fmt::Display for RecordId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceRecord {
    kind: RecordKind,
    issuer_id: IdentityId,
    subject_id: IdentityId,
    policy_id: IdentityId,
    parent_ids: Vec<RecordId>,
    payload: Vec<u8>,
    id: RecordId,
}

impl EvidenceRecord {
    pub fn new_disposition(
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: DispositionPayload,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            RecordKind::Disposition,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload.encode(),
        )
    }

    pub fn new_dispute(
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: DisputePayload,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            RecordKind::Dispute,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload.encode(),
        )
    }
    pub fn new_reviewer_finding(
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: ReviewerFindingPayload,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            RecordKind::ReviewerFinding,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload.encode(),
        )
    }

    pub fn new_failed_attempt(
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: FailedAttemptPayload,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            RecordKind::FailedAttempt,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload.encode(),
        )
    }

    pub fn new_uncertainty(
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: UncertaintyPayload,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            RecordKind::Uncertainty,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload.encode(),
        )
    }

    pub fn new_method(
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: MethodPayload,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            RecordKind::Method,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload.encode(),
        )
    }

    pub fn new_source(
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: SourcePayload,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            RecordKind::Source,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload.encode(),
        )
    }

    pub fn new_claim(
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: ClaimPayload,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            RecordKind::Claim,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload.encode(),
        )
    }

    pub fn new_objective(
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: ObjectivePayload,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            RecordKind::Objective,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload.encode(),
        )
    }

    pub fn new(
        kind: RecordKind,
        issuer_id: IdentityId,
        subject_id: IdentityId,
        policy_id: IdentityId,
        parent_ids: Vec<RecordId>,
        payload: Vec<u8>,
    ) -> Result<Self, EvidenceError> {
        validate_parts(issuer_id, subject_id, policy_id, &parent_ids, &payload)?;
        // Validate the supplied bytes before deriving the ID. Never re-encode
        // the typed payload or silently normalize a noncanonical input.
        let valid = match kind {
            RecordKind::Objective => ObjectivePayload::decode(&payload).is_ok(),
            RecordKind::Claim => ClaimPayload::decode(&payload).is_ok(),
            RecordKind::Source => SourcePayload::decode(&payload).is_ok(),
            RecordKind::Method => MethodPayload::decode(&payload).is_ok(),
            RecordKind::Uncertainty => UncertaintyPayload::decode(&payload).is_ok(),
            RecordKind::FailedAttempt => FailedAttemptPayload::decode(&payload).is_ok(),
            RecordKind::ReviewerFinding => ReviewerFindingPayload::decode(&payload).is_ok(),
            RecordKind::Dispute => DisputePayload::decode(&payload).is_ok(),
            RecordKind::Disposition => DispositionPayload::decode(&payload).is_ok(),
        };
        if !valid {
            return Err(EvidenceError::MalformedPayload);
        }
        let encoded = encode_parts(
            kind,
            issuer_id,
            subject_id,
            policy_id,
            &parent_ids,
            &payload,
        );
        let id = derive_record_id(&encoded);

        Ok(Self {
            kind,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            payload,
            id,
        })
    }

    pub const fn kind(&self) -> RecordKind {
        self.kind
    }

    pub const fn issuer_id(&self) -> IdentityId {
        self.issuer_id
    }

    pub const fn subject_id(&self) -> IdentityId {
        self.subject_id
    }

    pub const fn policy_id(&self) -> IdentityId {
        self.policy_id
    }

    pub fn parent_ids(&self) -> &[RecordId] {
        &self.parent_ids
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    pub const fn id(&self) -> RecordId {
        self.id
    }

    pub fn decode_objective_payload(&self) -> Result<ObjectivePayload, EvidencePayloadError> {
        if self.kind != RecordKind::Objective {
            return Err(EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Objective,
                actual: self.kind,
            });
        }
        ObjectivePayload::decode(&self.payload).map_err(EvidencePayloadError::Objective)
    }

    pub fn decode_claim_payload(&self) -> Result<ClaimPayload, EvidencePayloadError> {
        if self.kind != RecordKind::Claim {
            return Err(EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Claim,
                actual: self.kind,
            });
        }
        ClaimPayload::decode(&self.payload).map_err(EvidencePayloadError::Claim)
    }

    pub fn decode_source_payload(&self) -> Result<SourcePayload, EvidencePayloadError> {
        if self.kind != RecordKind::Source {
            return Err(EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Source,
                actual: self.kind,
            });
        }
        SourcePayload::decode(&self.payload).map_err(EvidencePayloadError::Source)
    }

    pub fn decode_method_payload(&self) -> Result<MethodPayload, EvidencePayloadError> {
        if self.kind != RecordKind::Method {
            return Err(EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Method,
                actual: self.kind,
            });
        }
        MethodPayload::decode(&self.payload).map_err(EvidencePayloadError::Method)
    }

    pub fn decode_uncertainty_payload(&self) -> Result<UncertaintyPayload, EvidencePayloadError> {
        if self.kind != RecordKind::Uncertainty {
            return Err(EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Uncertainty,
                actual: self.kind,
            });
        }
        UncertaintyPayload::decode(&self.payload).map_err(EvidencePayloadError::Uncertainty)
    }

    pub fn decode_failed_attempt_payload(
        &self,
    ) -> Result<FailedAttemptPayload, EvidencePayloadError> {
        if self.kind != RecordKind::FailedAttempt {
            return Err(EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::FailedAttempt,
                actual: self.kind,
            });
        }
        FailedAttemptPayload::decode(&self.payload).map_err(EvidencePayloadError::FailedAttempt)
    }

    pub fn decode_reviewer_finding_payload(
        &self,
    ) -> Result<ReviewerFindingPayload, EvidencePayloadError> {
        if self.kind != RecordKind::ReviewerFinding {
            return Err(EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::ReviewerFinding,
                actual: self.kind,
            });
        }
        ReviewerFindingPayload::decode(&self.payload).map_err(EvidencePayloadError::ReviewerFinding)
    }

    pub fn decode_disposition_payload(&self) -> Result<DispositionPayload, EvidencePayloadError> {
        if self.kind != RecordKind::Disposition {
            return Err(EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Disposition,
                actual: self.kind,
            });
        }

        DispositionPayload::decode(&self.payload).map_err(EvidencePayloadError::Disposition)
    }

    pub fn decode_dispute_payload(&self) -> Result<DisputePayload, EvidencePayloadError> {
        if self.kind != RecordKind::Dispute {
            return Err(EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Dispute,
                actual: self.kind,
            });
        }
        DisputePayload::decode(&self.payload).map_err(EvidencePayloadError::Dispute)
    }
    pub fn encode(&self) -> Vec<u8> {
        encode_parts(
            self.kind,
            self.issuer_id,
            self.subject_id,
            self.policy_id,
            &self.parent_ids,
            &self.payload,
        )
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, EvidenceError> {
        if bytes.len() < FIXED_ENVELOPE_LEN {
            return Err(EvidenceError::TruncatedEncoding);
        }

        let version = u16::from_be_bytes([bytes[0], bytes[1]]);
        if version != EVIDENCE_SCHEMA_VERSION {
            return Err(EvidenceError::UnsupportedVersion(version));
        }
        let kind = RecordKind::from_u8(bytes[2])?;
        let issuer_id = read_identity(bytes, 3);
        let subject_id = read_identity(bytes, 3 + ID_LEN);
        let policy_id = read_identity(bytes, 3 + (2 * ID_LEN));

        let parent_count_offset = 3 + (3 * ID_LEN);
        let parent_count =
            u16::from_be_bytes([bytes[parent_count_offset], bytes[parent_count_offset + 1]])
                as usize;
        if parent_count > MAX_EVIDENCE_PARENTS {
            return Err(EvidenceError::TooManyParents);
        }

        let parents_len = parent_count
            .checked_mul(ID_LEN)
            .ok_or(EvidenceError::TooManyParents)?;
        let payload_len_offset = parent_count_offset
            .checked_add(2)
            .and_then(|offset| offset.checked_add(parents_len))
            .ok_or(EvidenceError::TruncatedEncoding)?;
        let payload_header_end = payload_len_offset
            .checked_add(4)
            .ok_or(EvidenceError::TruncatedEncoding)?;
        if bytes.len() < payload_header_end {
            return Err(EvidenceError::TruncatedEncoding);
        }

        let payload_len = u32::from_be_bytes([
            bytes[payload_len_offset],
            bytes[payload_len_offset + 1],
            bytes[payload_len_offset + 2],
            bytes[payload_len_offset + 3],
        ]) as usize;
        if payload_len > MAX_EVIDENCE_PAYLOAD_LEN {
            return Err(EvidenceError::PayloadTooLarge);
        }
        let expected_len = payload_header_end
            .checked_add(payload_len)
            .ok_or(EvidenceError::PayloadTooLarge)?;
        if bytes.len() < expected_len {
            return Err(EvidenceError::TruncatedEncoding);
        }
        if bytes.len() > expected_len {
            return Err(EvidenceError::TrailingBytes);
        }

        let mut parent_ids = Vec::with_capacity(parent_count);
        let mut cursor = parent_count_offset + 2;
        for _ in 0..parent_count {
            let mut id = [0_u8; ID_LEN];
            id.copy_from_slice(&bytes[cursor..cursor + ID_LEN]);
            parent_ids.push(RecordId::from_bytes(id));
            cursor += ID_LEN;
        }

        Self::new(
            kind,
            issuer_id,
            subject_id,
            policy_id,
            parent_ids,
            bytes[payload_header_end..expected_len].to_vec(),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvidenceError {
    UnsupportedVersion(u16),
    UnknownRecordKind(u8),
    ZeroIdentity,
    ZeroParent,
    DuplicateParent,
    TooManyParents,
    EmptyPayload,
    PayloadTooLarge,
    TruncatedEncoding,
    TrailingBytes,
    /// The payload failed canonical decoding for the declared record kind.
    MalformedPayload,
}

impl fmt::Display for EvidenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for EvidenceError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvidencePayloadError {
    WrongRecordKind {
        expected: RecordKind,
        actual: RecordKind,
    },
    Objective(ObjectiveError),
    Claim(ClaimError),
    Source(SourceError),
    Method(MethodError),
    Uncertainty(UncertaintyError),
    FailedAttempt(FailedAttemptError),
    ReviewerFinding(ReviewerFindingError),
    Dispute(DisputeError),
    Disposition(DispositionError),
}

impl fmt::Display for EvidencePayloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for EvidencePayloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::WrongRecordKind { .. } => None,
            Self::Objective(error) => Some(error),
            Self::Claim(error) => Some(error),
            Self::Source(error) => Some(error),
            Self::Method(error) => Some(error),
            Self::Uncertainty(error) => Some(error),
            Self::FailedAttempt(error) => Some(error),
            Self::ReviewerFinding(error) => Some(error),
            Self::Dispute(error) => Some(error),
            Self::Disposition(error) => Some(error),
        }
    }
}

fn validate_parts(
    issuer_id: IdentityId,
    subject_id: IdentityId,
    policy_id: IdentityId,
    parent_ids: &[RecordId],
    payload: &[u8],
) -> Result<(), EvidenceError> {
    if issuer_id.is_zero() || subject_id.is_zero() || policy_id.is_zero() {
        return Err(EvidenceError::ZeroIdentity);
    }
    if parent_ids.len() > MAX_EVIDENCE_PARENTS {
        return Err(EvidenceError::TooManyParents);
    }
    let mut seen = HashSet::with_capacity(parent_ids.len());
    for parent in parent_ids {
        if parent.is_zero() {
            return Err(EvidenceError::ZeroParent);
        }
        if !seen.insert(*parent) {
            return Err(EvidenceError::DuplicateParent);
        }
    }
    if payload.is_empty() {
        return Err(EvidenceError::EmptyPayload);
    }
    if payload.len() > MAX_EVIDENCE_PAYLOAD_LEN {
        return Err(EvidenceError::PayloadTooLarge);
    }
    Ok(())
}

fn read_identity(bytes: &[u8], offset: usize) -> IdentityId {
    let mut id = [0_u8; ID_LEN];
    id.copy_from_slice(&bytes[offset..offset + ID_LEN]);
    IdentityId::from_bytes(id)
}

fn encode_parts(
    kind: RecordKind,
    issuer_id: IdentityId,
    subject_id: IdentityId,
    policy_id: IdentityId,
    parent_ids: &[RecordId],
    payload: &[u8],
) -> Vec<u8> {
    let mut encoded =
        Vec::with_capacity(FIXED_ENVELOPE_LEN + parent_ids.len() * ID_LEN + payload.len());
    encoded.extend_from_slice(&EVIDENCE_SCHEMA_VERSION.to_be_bytes());
    encoded.push(kind.as_u8());
    encoded.extend_from_slice(issuer_id.as_bytes());
    encoded.extend_from_slice(subject_id.as_bytes());
    encoded.extend_from_slice(policy_id.as_bytes());
    encoded.extend_from_slice(&(parent_ids.len() as u16).to_be_bytes());
    for parent in parent_ids {
        encoded.extend_from_slice(parent.as_bytes());
    }
    encoded.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    encoded.extend_from_slice(payload);
    encoded
}

fn derive_record_id(encoded: &[u8]) -> RecordId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(EVIDENCE_DOMAIN_SEPARATOR);
    hasher.update(encoded);
    RecordId::from_bytes(*hasher.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(value: u8) -> IdentityId {
        IdentityId::from_bytes([value; ID_LEN])
    }

    fn disposition_payload() -> DispositionPayload {
        DispositionPayload::new(
            RecordId::from_bytes([1; ID_LEN]),
            DispositionDecision::AcceptForReview,
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            vec![RecordId::from_bytes([5; ID_LEN])],
            "reason".to_owned(),
            None,
        )
        .unwrap()
    }

    // Exhaustive by design: adding a record kind requires a typed fixture.
    pub(super) fn valid_payload(kind: RecordKind) -> Vec<u8> {
        match kind {
            RecordKind::Objective => objective_payload().encode(),
            RecordKind::Claim => claim_payload().encode(),
            RecordKind::Source => source_payload().encode(),
            RecordKind::Method => method_payload().encode(),
            RecordKind::Uncertainty => uncertainty_payload().encode(),
            RecordKind::FailedAttempt => failed_attempt_payload().encode(),
            RecordKind::ReviewerFinding => reviewer_finding_payload().encode(),
            RecordKind::Dispute => dispute_payload().encode(),
            RecordKind::Disposition => disposition_payload().encode(),
        }
    }

    // Exercise admission independently of the constructor. Keep a consistent
    // envelope and ID even for deliberately invalid typed bytes.
    pub(super) fn unchecked_record(kind: RecordKind, payload: Vec<u8>) -> EvidenceRecord {
        let mut candidate = record(kind);
        candidate.parent_ids.clear();
        candidate.payload = payload;
        candidate.id = derive_record_id(&candidate.encode());
        candidate
    }

    pub(super) fn invalid_payloads(kind: RecordKind) -> Vec<Vec<u8>> {
        let valid = valid_payload(kind);
        let mut semantic = valid.clone();
        match kind {
            // Invalid tags with the envelope and all field lengths intact.
            RecordKind::Source => semantic[4 + source_payload().locator().len()] = 0xff,
            RecordKind::Objective => semantic[valid.len() - 9] = 0xff,
            // The other seven schemas require a nonzero leading record ID.
            RecordKind::Claim
            | RecordKind::Method
            | RecordKind::Uncertainty
            | RecordKind::FailedAttempt
            | RecordKind::ReviewerFinding
            | RecordKind::Dispute
            | RecordKind::Disposition => semantic[..ID_LEN].fill(0),
        }
        let mut trailing = valid.clone();
        trailing.push(0);
        vec![
            semantic,
            trailing,
            valid[..valid.len() - 1].to_vec(),
            vec![0x69, 0xc3, 0x14, 0x8f, 0xa7],
        ]
    }

    pub(super) const KINDS: [RecordKind; 9] = [
        RecordKind::Objective,
        RecordKind::Claim,
        RecordKind::Source,
        RecordKind::Method,
        RecordKind::Uncertainty,
        RecordKind::FailedAttempt,
        RecordKind::ReviewerFinding,
        RecordKind::Dispute,
        RecordKind::Disposition,
    ];

    #[test]
    fn os10_constructor_and_wire_reject_invalid_typed_content() {
        let mut failures = Vec::new();
        for kind in KINDS {
            for (case, bytes) in invalid_payloads(kind).into_iter().enumerate() {
                let raw = unchecked_record(kind, bytes.clone());
                let direct = EvidenceRecord::new(
                    kind,
                    raw.issuer_id,
                    raw.subject_id,
                    raw.policy_id,
                    vec![],
                    bytes,
                );
                let wire = EvidenceRecord::decode(&raw.encode());
                for (path, result) in [("new", direct), ("decode", wire)] {
                    // Match the error name so the test also builds on the pre-variant base.
                    if result.err().map(|e| e.to_string()).as_deref() != Some("MalformedPayload") {
                        failures.push((kind, case, path));
                    }
                }
            }
            println!("construction {kind:?}: semantic, trailing, truncated, nonempty bytes checked directly and on wire");
        }
        assert!(
            failures.is_empty(),
            "wrong constructor outcomes: {failures:?}"
        );
    }

    fn record(kind: RecordKind) -> EvidenceRecord {
        EvidenceRecord::new(
            kind,
            identity(1),
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            valid_payload(kind),
        )
        .unwrap()
    }

    fn objective_payload() -> ObjectivePayload {
        ObjectivePayload::new(
            "Bound the research question".to_owned(),
            "Canonical payload implementation only".to_owned(),
            vec!["Round-trip bytes remain stable".to_owned()],
            vec!["No admission authority".to_owned()],
            Some(1_786_406_400),
        )
        .unwrap()
    }

    fn claim_payload() -> ClaimPayload {
        ClaimPayload::new(
            RecordId::from_bytes([9; ID_LEN]),
            "The encoding is deterministic".to_owned(),
            ClaimKind::Observation,
            Substantiation::EvidenceCited,
            vec![RecordId::from_bytes([10; ID_LEN])],
            vec![],
            vec![],
        )
        .unwrap()
    }

    fn source_payload() -> SourcePayload {
        SourcePayload::new(
            "https://example.invalid/source".to_owned(),
            DigestAlgorithm::Sha256,
            [11; ID_LEN],
            1_786_406_400,
            "application/pdf".to_owned(),
            Some("Published 1890".to_owned()),
        )
        .unwrap()
    }

    fn method_payload() -> MethodPayload {
        MethodPayload::new(
            RecordId::from_bytes([9; ID_LEN]),
            "Run the declared procedure".to_owned(),
            vec![RecordId::from_bytes([10; ID_LEN])],
            vec![identity(11)],
            identity(12),
            DigestAlgorithm::Blake3,
            [13; ID_LEN],
            Some(RecordId::from_bytes([14; ID_LEN])),
        )
        .unwrap()
    }

    fn uncertainty_payload() -> UncertaintyPayload {
        UncertaintyPayload::new(
            RecordId::from_bytes([9; ID_LEN]),
            UncertaintyKind::Sampling,
            "Sampling interval".to_owned(),
            Some("0.01".to_owned()),
            Some("0.25".to_owned()),
            "Declared sampling procedure".to_owned(),
        )
        .unwrap()
    }

    fn failed_attempt_payload() -> FailedAttemptPayload {
        FailedAttemptPayload::new(
            RecordId::from_bytes([9; ID_LEN]),
            RecordId::from_bytes([10; ID_LEN]),
            FailureKind::Inconclusive,
            "The attempt did not establish the claim".to_owned(),
            vec![RecordId::from_bytes([11; ID_LEN])],
            None,
        )
        .unwrap()
    }

    fn reviewer_finding_payload() -> ReviewerFindingPayload {
        ReviewerFindingPayload::new(
            RecordId::from_bytes([9; ID_LEN]),
            identity(10),
            FindingKind::ProvenanceGap,
            FindingSeverity::High,
            "The cited bytes are not bound to the asserted source".to_owned(),
            vec![RecordId::from_bytes([11; ID_LEN])],
            "NONE_DECLARED".to_owned(),
            IndependenceResult::Established,
        )
        .unwrap()
    }

    fn dispute_payload() -> DisputePayload {
        DisputePayload::new(
            RecordId::from_bytes([9; ID_LEN]),
            vec![
                RecordId::from_bytes([10; ID_LEN]),
                RecordId::from_bytes([11; ID_LEN]),
            ],
            identity(12),
            DisputeStatus::UnderReview,
            None,
        )
        .unwrap()
    }
    #[test]
    fn typed_objective_record_round_trips_without_kind_confusion() {
        let payload = objective_payload();
        let record = EvidenceRecord::new_objective(
            identity(1),
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            payload.clone(),
        )
        .unwrap();

        assert_eq!(record.kind(), RecordKind::Objective);
        assert_eq!(
            record.id().to_string(),
            "07f6521b9f6105551b1c356ebd92629d1f532298c180d2615b006bbff2264ade"
        );
        assert_eq!(record.decode_objective_payload().unwrap(), payload);
        let decoded_record = EvidenceRecord::decode(&record.encode()).unwrap();
        assert_eq!(decoded_record.decode_objective_payload().unwrap(), payload);
    }

    #[test]
    fn objective_decoder_rejects_record_kind_confusion() {
        let claim = record(RecordKind::Claim);

        assert_eq!(
            claim.decode_objective_payload().unwrap_err(),
            EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Objective,
                actual: RecordKind::Claim,
            }
        );
    }

    #[test]
    fn typed_claim_record_round_trips_without_kind_confusion() {
        let payload = claim_payload();
        let record = EvidenceRecord::new_claim(
            identity(1),
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            payload.clone(),
        )
        .unwrap();

        assert_eq!(record.kind(), RecordKind::Claim);
        assert_eq!(record.decode_claim_payload().unwrap(), payload);
        let decoded = EvidenceRecord::decode(&record.encode()).unwrap();
        assert_eq!(decoded.decode_claim_payload().unwrap(), payload);
    }

    #[test]
    fn claim_decoder_rejects_record_kind_confusion() {
        let objective = record(RecordKind::Objective);
        assert_eq!(
            objective.decode_claim_payload().unwrap_err(),
            EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Claim,
                actual: RecordKind::Objective,
            }
        );
    }

    #[test]
    fn typed_source_record_round_trips_without_kind_confusion() {
        let payload = source_payload();
        let record = EvidenceRecord::new_source(
            identity(1),
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            payload.clone(),
        )
        .unwrap();

        assert_eq!(record.kind(), RecordKind::Source);
        assert_eq!(
            record.id().to_string(),
            "da049df7f223861cf14810b46c557c60ce6b7bf4e1991874bdde0319734e33da"
        );
        assert_eq!(record.decode_source_payload().unwrap(), payload);
        let decoded = EvidenceRecord::decode(&record.encode()).unwrap();
        assert_eq!(decoded.decode_source_payload().unwrap(), payload);
    }

    #[test]
    fn source_decoder_rejects_record_kind_confusion() {
        let claim = record(RecordKind::Claim);
        assert_eq!(
            claim.decode_source_payload().unwrap_err(),
            EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Source,
                actual: RecordKind::Claim,
            }
        );
    }

    #[test]
    fn typed_method_record_round_trips_without_kind_confusion() {
        let payload = method_payload();
        let record = EvidenceRecord::new_method(
            identity(1),
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            payload.clone(),
        )
        .unwrap();

        assert_eq!(record.kind(), RecordKind::Method);
        assert_eq!(record.decode_method_payload().unwrap(), payload);
        let decoded = EvidenceRecord::decode(&record.encode()).unwrap();
        assert_eq!(decoded.decode_method_payload().unwrap(), payload);
    }

    #[test]
    fn method_decoder_rejects_record_kind_confusion() {
        let source = record(RecordKind::Source);
        assert_eq!(
            source.decode_method_payload().unwrap_err(),
            EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Method,
                actual: RecordKind::Source,
            }
        );
    }

    #[test]
    fn typed_uncertainty_record_round_trips_without_kind_confusion() {
        let payload = uncertainty_payload();
        let record = EvidenceRecord::new_uncertainty(
            identity(1),
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            payload.clone(),
        )
        .unwrap();

        assert_eq!(record.kind(), RecordKind::Uncertainty);
        assert_eq!(record.decode_uncertainty_payload().unwrap(), payload);
        let decoded = EvidenceRecord::decode(&record.encode()).unwrap();
        assert_eq!(decoded.decode_uncertainty_payload().unwrap(), payload);
    }

    #[test]
    fn uncertainty_decoder_rejects_record_kind_confusion() {
        let method = record(RecordKind::Method);
        assert_eq!(
            method.decode_uncertainty_payload().unwrap_err(),
            EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Uncertainty,
                actual: RecordKind::Method,
            }
        );
    }

    #[test]
    fn typed_failed_attempt_record_round_trips_without_kind_confusion() {
        let payload = failed_attempt_payload();
        let record = EvidenceRecord::new_failed_attempt(
            identity(1),
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            payload.clone(),
        )
        .unwrap();
        assert_eq!(record.kind(), RecordKind::FailedAttempt);
        assert_eq!(record.decode_failed_attempt_payload().unwrap(), payload);
        assert_eq!(
            EvidenceRecord::decode(&record.encode())
                .unwrap()
                .decode_failed_attempt_payload()
                .unwrap(),
            payload
        );
    }

    #[test]
    fn failed_attempt_decoder_rejects_record_kind_confusion() {
        let uncertainty = record(RecordKind::Uncertainty);
        assert_eq!(
            uncertainty.decode_failed_attempt_payload().unwrap_err(),
            EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::FailedAttempt,
                actual: RecordKind::Uncertainty,
            }
        );
    }

    #[test]
    fn typed_reviewer_finding_record_round_trips_without_kind_confusion() {
        let payload = reviewer_finding_payload();
        let record = EvidenceRecord::new_reviewer_finding(
            identity(1),
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            payload.clone(),
        )
        .unwrap();
        assert_eq!(record.kind(), RecordKind::ReviewerFinding);
        assert_eq!(record.decode_reviewer_finding_payload().unwrap(), payload);
        assert_eq!(
            EvidenceRecord::decode(&record.encode())
                .unwrap()
                .decode_reviewer_finding_payload()
                .unwrap(),
            payload
        );
    }

    #[test]
    fn reviewer_finding_decoder_rejects_record_kind_confusion() {
        let failed_attempt = record(RecordKind::FailedAttempt);
        assert_eq!(
            failed_attempt
                .decode_reviewer_finding_payload()
                .unwrap_err(),
            EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::ReviewerFinding,
                actual: RecordKind::FailedAttempt,
            }
        );
    }

    #[test]
    fn typed_dispute_record_round_trips_without_kind_confusion() {
        let payload = dispute_payload();
        let record = EvidenceRecord::new_dispute(
            identity(1),
            identity(2),
            identity(3),
            vec![RecordId::from_bytes([4; ID_LEN])],
            payload.clone(),
        )
        .unwrap();

        assert_eq!(record.kind(), RecordKind::Dispute);
        assert_eq!(record.decode_dispute_payload().unwrap(), payload);

        let decoded = EvidenceRecord::decode(&record.encode()).unwrap();
        assert_eq!(decoded.decode_dispute_payload().unwrap(), payload);
    }

    #[test]
    fn dispute_decoder_rejects_record_kind_confusion() {
        let reviewer_finding = record(RecordKind::ReviewerFinding);

        assert_eq!(
            reviewer_finding.decode_dispute_payload().unwrap_err(),
            EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Dispute,
                actual: RecordKind::ReviewerFinding,
            }
        );
    }
    #[test]
    fn typed_disposition_record_round_trips_without_kind_confusion() {
        let payload = disposition_payload();

        let record = EvidenceRecord::new_disposition(
            identity(6),
            identity(7),
            identity(8),
            vec![RecordId::from_bytes([9; ID_LEN])],
            payload.clone(),
        )
        .unwrap();

        assert_eq!(record.decode_disposition_payload().unwrap(), payload);

        let decoded = EvidenceRecord::decode(&record.encode()).unwrap();
        assert_eq!(decoded.decode_disposition_payload().unwrap(), payload);
    }

    #[test]
    fn disposition_decoder_rejects_record_kind_confusion() {
        let dispute = record(RecordKind::Dispute);

        assert_eq!(
            dispute.decode_disposition_payload().unwrap_err(),
            EvidencePayloadError::WrongRecordKind {
                expected: RecordKind::Disposition,
                actual: RecordKind::Dispute,
            }
        );
    }

    #[test]
    fn every_kind_round_trips_canonically() {
        for kind in [
            RecordKind::Objective,
            RecordKind::Claim,
            RecordKind::Source,
            RecordKind::Method,
            RecordKind::Uncertainty,
            RecordKind::FailedAttempt,
            RecordKind::ReviewerFinding,
            RecordKind::Dispute,
            RecordKind::Disposition,
        ] {
            let original = record(kind);
            let encoded = original.encode();
            let decoded = EvidenceRecord::decode(&encoded).unwrap();
            assert_eq!(decoded, original);
            assert_eq!(decoded.encode(), encoded);
        }
    }

    #[test]
    fn parent_order_changes_record_id() {
        let first = RecordId::from_bytes([4; ID_LEN]);
        let second = RecordId::from_bytes([5; ID_LEN]);
        let make = |parents| {
            EvidenceRecord::new(
                RecordKind::Claim,
                identity(1),
                identity(2),
                identity(3),
                parents,
                claim_payload().encode(),
            )
            .unwrap()
        };
        assert_ne!(
            make(vec![first, second]).id(),
            make(vec![second, first]).id()
        );
    }

    #[test]
    fn duplicate_parent_is_rejected() {
        let parent = RecordId::from_bytes([4; ID_LEN]);
        assert_eq!(
            EvidenceRecord::new(
                RecordKind::Claim,
                identity(1),
                identity(2),
                identity(3),
                vec![parent, parent],
                claim_payload().encode()
            )
            .unwrap_err(),
            EvidenceError::DuplicateParent
        );
    }

    #[test]
    fn zero_identity_is_rejected() {
        assert_eq!(
            EvidenceRecord::new(
                RecordKind::Claim,
                identity(0),
                identity(2),
                identity(3),
                vec![],
                claim_payload().encode()
            )
            .unwrap_err(),
            EvidenceError::ZeroIdentity
        );
    }

    #[test]
    fn zero_parent_is_rejected() {
        assert_eq!(
            EvidenceRecord::new(
                RecordKind::Claim,
                identity(1),
                identity(2),
                identity(3),
                vec![RecordId::from_bytes([0; ID_LEN])],
                claim_payload().encode()
            )
            .unwrap_err(),
            EvidenceError::ZeroParent
        );
    }

    #[test]
    fn empty_and_oversize_payloads_are_rejected() {
        assert_eq!(
            EvidenceRecord::new(
                RecordKind::Claim,
                identity(1),
                identity(2),
                identity(3),
                vec![],
                vec![]
            )
            .unwrap_err(),
            EvidenceError::EmptyPayload
        );
        assert_eq!(
            EvidenceRecord::new(
                RecordKind::Claim,
                identity(1),
                identity(2),
                identity(3),
                vec![],
                vec![0; MAX_EVIDENCE_PAYLOAD_LEN + 1]
            )
            .unwrap_err(),
            EvidenceError::PayloadTooLarge
        );
    }

    #[test]
    fn unsupported_version_is_rejected() {
        let mut encoded = record(RecordKind::Objective).encode();
        encoded[..2].copy_from_slice(&2_u16.to_be_bytes());
        assert_eq!(
            EvidenceRecord::decode(&encoded).unwrap_err(),
            EvidenceError::UnsupportedVersion(2)
        );
    }

    #[test]
    fn unknown_kind_is_rejected() {
        let mut encoded = record(RecordKind::Objective).encode();
        encoded[2] = 0xff;
        assert_eq!(
            EvidenceRecord::decode(&encoded).unwrap_err(),
            EvidenceError::UnknownRecordKind(0xff)
        );
    }

    #[test]
    fn truncation_at_every_byte_is_rejected() {
        let encoded = record(RecordKind::Source).encode();
        for end in 0..encoded.len() {
            assert_eq!(
                EvidenceRecord::decode(&encoded[..end]).unwrap_err(),
                EvidenceError::TruncatedEncoding
            );
        }
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut encoded = record(RecordKind::Method).encode();
        encoded.push(0);
        assert_eq!(
            EvidenceRecord::decode(&encoded).unwrap_err(),
            EvidenceError::TrailingBytes
        );
    }

    #[test]
    fn declared_parent_overflow_is_rejected_before_allocation() {
        let mut encoded = record(RecordKind::Claim).encode();
        let offset = 3 + (3 * ID_LEN);
        encoded[offset..offset + 2].copy_from_slice(&u16::MAX.to_be_bytes());
        assert_eq!(
            EvidenceRecord::decode(&encoded).unwrap_err(),
            EvidenceError::TooManyParents
        );
    }

    #[test]
    fn declared_payload_overflow_is_rejected_before_allocation() {
        let mut encoded = record(RecordKind::Claim).encode();
        let offset = 3 + (3 * ID_LEN) + 2 + ID_LEN;
        encoded[offset..offset + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            EvidenceRecord::decode(&encoded).unwrap_err(),
            EvidenceError::PayloadTooLarge
        );
    }
}

#[cfg(feature = "governance-evidence-chain")]
pub mod replay;
