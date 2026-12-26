//! ADAM-010-D: Execution Adapter Isolation
//!
//! The final boundary before external capability invocation.
//! Invariant: Adapter Capability != Authority (Δ Authority = 0)

use crate::approval::{ApprovalReceipt, ApprovalValidationError};
use crate::proposal::GovernedActionProposal;
use crate::risk::{RiskEvaluationContext, RiskEvaluator};
use crate::service::admission::{authorize, AdmissionError};
use crate::service_contract::ExecutionRequest;
use std::collections::HashSet;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterIsolationError {
    MissingOrInvalidApproval(ApprovalValidationError),
    ProposalMismatch,
    RiskContextMismatch,
    ExecutionNotAuthorized(String),
    ReplayDetected,
}

/// The absolute gatekeeper enforcing the integration of all prior governance boundaries.
pub struct ExecutionAdapterGate {
    /// Tracks executed proposal nonces to enforce anti-replay invariants.
    executed_proposals: Mutex<HashSet<String>>,
}

impl Default for ExecutionAdapterGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionAdapterGate {
    pub fn new() -> Self {
        Self {
            executed_proposals: Mutex::new(HashSet::new()),
        }
    }

    /// Evaluates the complete authorization package before yielding to an external capability.
    ///
    /// The caller must supply the proposal that was admitted. This gate cannot check its text
    /// against the approved identifier, or its session. The dispatcher checks both.
    pub fn verify_execution_readiness(
        &self,
        proposal: &GovernedActionProposal,
        risk_context: &RiskEvaluationContext,
        receipt: &ApprovalReceipt,
        request: &ExecutionRequest,
    ) -> Result<(), AdapterIsolationError> {
        // Risk is derived here. A caller cannot supply a lower one.
        if *risk_context != RiskEvaluator::evaluate_proposal(proposal) {
            return Err(AdapterIsolationError::RiskContextMismatch);
        }
        if receipt.proposal_id != proposal.proposal_id {
            return Err(AdapterIsolationError::ProposalMismatch);
        }
        authorize(request, proposal, risk_context, receipt).map_err(|error| match error {
            AdmissionError::InvalidApproval(reason) => {
                AdapterIsolationError::MissingOrInvalidApproval(reason)
            }
            AdmissionError::InsufficientApprovalScope => {
                AdapterIsolationError::MissingOrInvalidApproval(
                    ApprovalValidationError::InsufficientApprovalScope,
                )
            }
            AdmissionError::RiskContextMismatch => AdapterIsolationError::RiskContextMismatch,
            other => AdapterIsolationError::ExecutionNotAuthorized(format!("{other:?}")),
        })?;

        // Enforce Anti-Replay Nonce Constraint
        let mut cache = self.executed_proposals.lock().unwrap();
        if cache.contains(&proposal.proposal_id) {
            return Err(AdapterIsolationError::ReplayDetected);
        }

        // Lock the execution nonce to immediately burn the approval token
        cache.insert(proposal.proposal_id.clone());

        Ok(())
    }
}
