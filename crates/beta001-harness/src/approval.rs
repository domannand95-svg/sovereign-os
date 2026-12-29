//! ADAM-010-C: Approval Receipt Boundary
//!
//! Cryptographically bound evidence of an authorized proposal.
//! Invariant: Approval Evidence != Capability Creation (Δ Authority = 0)

use serde::{Deserialize, Serialize};
use sovereign_agent_runtime::clock::Stamp;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum ApprovalLevel {
    Peer,
    Operator,
    Governance,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalReceipt {
    pub receipt_id: String,
    pub proposal_id: String,
    pub risk_context_id: String,
    pub approver_identity: String,
    /// The only caller that may use this approval. Compared with the signed execution request.
    pub intended_caller: String,
    pub approval_level: ApprovalLevel,
    pub timestamp: String,
    pub expiration_timestamp: String,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalValidationError {
    ExpiredReceipt,
    InvalidSignature,
    InsufficientApprovalScope,
}

impl ApprovalReceipt {
    /// Validates the inherent cryptographic and temporal integrity of the receipt.
    pub fn validate_integrity(&self) -> Result<(), ApprovalValidationError> {
        let issue = Stamp::parse_from_rfc3339(&self.timestamp)
            .map_err(|_| ApprovalValidationError::ExpiredReceipt)?;
        let end = Stamp::parse_from_rfc3339(&self.expiration_timestamp)
            .map_err(|_| ApprovalValidationError::ExpiredReceipt)?;
        let now = Stamp::now();
        if issue > now || now >= end {
            return Err(ApprovalValidationError::ExpiredReceipt);
        }
        let mut unsigned = self.clone();
        unsigned.signature.clear();
        verify_signed(
            "SOVEREIGN_APPROVAL_KEY",
            b"approval-v1",
            &unsigned,
            &self.signature,
        )
    }

    /// Verifies that the approver possessed the requisite scope for the given risk level.
    pub fn verify_scope(
        &self,
        required_level: ApprovalLevel,
    ) -> Result<(), ApprovalValidationError> {
        // Enforce rigid hierarchical validation: Peer < Operator < Governance
        if self.approval_level < required_level {
            return Err(ApprovalValidationError::InsufficientApprovalScope);
        }
        Ok(())
    }
}

/// Each role has a separate, operator-pinned public key. No implicit demo keys.
pub(crate) fn verify_signed<T: Serialize>(
    pin: &str,
    domain: &[u8],
    value: &T,
    signature: &str,
) -> Result<(), ApprovalValidationError> {
    let key = std::env::var(pin).map_err(|_| ApprovalValidationError::InvalidSignature)?;
    verify_with_key(&key, domain, value, signature)
}

pub(crate) fn verify_with_key<T: Serialize>(
    key: &str,
    domain: &[u8],
    value: &T,
    signature: &str,
) -> Result<(), ApprovalValidationError> {
    use ed25519_dalek::{Signature, VerifyingKey};
    let invalid = |_| ApprovalValidationError::InvalidSignature;
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(key, &mut bytes).map_err(invalid)?;
    let key =
        VerifyingKey::from_bytes(&bytes).map_err(|_| ApprovalValidationError::InvalidSignature)?;
    let mut sig = [0u8; 64];
    hex::decode_to_slice(signature, &mut sig).map_err(invalid)?;
    let mut message = domain.to_vec();
    message.push(0);
    serde_json::to_writer(&mut message, value)
        .map_err(|_| ApprovalValidationError::InvalidSignature)?;
    key.verify_strict(&message, &Signature::from_bytes(&sig))
        .map_err(|_| ApprovalValidationError::InvalidSignature)
}

#[test]
fn signed_fields_and_role_must_match() {
    use ed25519_dalek::{Signer, SigningKey};
    let key = SigningKey::from_bytes(&[13; 32]);
    let public = hex::encode(key.verifying_key().as_bytes());
    let sig = hex::encode(key.sign(b"approval-v1\0\"test\"").to_bytes());
    assert!(verify_with_key(&public, b"approval-v1", &"test", &sig).is_ok());
    assert!(verify_with_key(&public, b"approval-v1", &"changed", &sig).is_err());
    assert!(verify_with_key(&public, b"execution-v1", &"test", &sig).is_err());
}
