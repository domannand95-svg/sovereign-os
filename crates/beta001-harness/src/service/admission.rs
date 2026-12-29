//! ADAM-011-C: Governed Service Gateway Admission Boundary
//!
//! Connects untrusted transport requests to the deterministic governance kernel.
//! Enforces relational binding, deterministic risk mapping, anti-replay, and pre-dispatch claim state.
//! Invariant: Admission Gate != Execution Capability (Δ Authority = 0)

use sha2::digest::Digest;
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use crate::approval::{
    ApprovalLevel as CoreApprovalLevel, ApprovalReceipt, ApprovalValidationError,
};
use crate::proposal::{
    GovernedActionProposal, ProposalValidationError, ProposedOperation as CoreProposedOperation,
};
use crate::risk::{
    BlastRadius as CoreBlastRadius, RiskEvaluationContext, RiskEvaluator,
    RiskLevel as CoreRiskLevel,
};
use crate::service_contract::{
    AuthorityDeltaZero, BlastRadius, ClaimState, DispatchState, ExecutionId, ExecutionRequest,
    ExecutionResponse, LifecycleState, OutcomeState, ProposalId, ProposalRequest, ProposalResponse,
    ProposedOperation, RequiredApprovalLevel, RiskContext, RiskLevel, SchemaVersionV1, SessionId,
    Sha256Digest,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionError {
    ProposalValidationFailed(ProposalValidationError),
    ProposalNotFound,
    RelationalMismatch(String),
    InvalidApproval(ApprovalValidationError),
    RiskContextMismatch,
    InsufficientApprovalScope,
    ReplayDetected,
}

impl From<ProposalValidationError> for AdmissionError {
    fn from(err: ProposalValidationError) -> Self {
        AdmissionError::ProposalValidationFailed(err)
    }
}

impl From<ApprovalValidationError> for AdmissionError {
    fn from(err: ApprovalValidationError) -> Self {
        AdmissionError::InvalidApproval(err)
    }
}

/// Proposal Admission Gate: Ingests raw intent, computes risk, and admits proposal state.
pub struct ProposalAdmissionGate {
    admitted_proposals: Mutex<HashMap<String, AdmittedProposal>>,
    seen_proposal_digests: Mutex<HashSet<String>>,
}

impl Default for ProposalAdmissionGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ProposalAdmissionGate {
    pub fn new() -> Self {
        Self {
            admitted_proposals: Mutex::new(HashMap::new()),
            seen_proposal_digests: Mutex::new(HashSet::new()),
        }
    }

    /// Admits an untrusted proposal request into the deterministic governance kernel.
    pub fn admit_proposal(
        &self,
        req: &ProposalRequest,
    ) -> Result<ProposalResponse, AdmissionError> {
        // 1. Derive the proposal, its risk and its provenance from the request alone
        let (proposal, risk_context) = govern(req);
        let digest_hex = proposal.provenance_digest.clone();

        // 2. Check replay WITHOUT mutating state (anti-poisoning)
        {
            let seen = self.seen_proposal_digests.lock().unwrap();
            if seen.contains(&digest_hex) {
                return Err(AdmissionError::ReplayDetected);
            }
        }

        let proposal_id_str = proposal.proposal_id.clone();
        let proposal_id = ProposalId::new(proposal_id_str.clone())
            .map_err(|e| AdmissionError::RelationalMismatch(e.to_string()))?;

        // 3. Validate proposal semantics via Core Kernel
        proposal.validate()?;

        let required_approval_level = match risk_context.risk_level {
            CoreRiskLevel::Low => RequiredApprovalLevel::Peer,
            CoreRiskLevel::Medium => RequiredApprovalLevel::Operator,
            CoreRiskLevel::High | CoreRiskLevel::Critical => RequiredApprovalLevel::Governance,
        };

        let provenance_digest = Sha256Digest::new(digest_hex.clone())
            .map_err(|e| AdmissionError::RelationalMismatch(e.to_string()))?;

        let response = ProposalResponse {
            schema_version: SchemaVersionV1,
            proposal_id,
            session_id: req.session_id.clone(),
            lifecycle_state: LifecycleState::AwaitingApproval,
            risk_context: RiskContext {
                context_id: risk_context.context_id.clone(),
                risk_level: match risk_context.risk_level {
                    CoreRiskLevel::Low => RiskLevel::Low,
                    CoreRiskLevel::Medium => RiskLevel::Medium,
                    CoreRiskLevel::High => RiskLevel::High,
                    CoreRiskLevel::Critical => RiskLevel::Critical,
                },
                blast_radius: match risk_context.blast_radius {
                    CoreBlastRadius::Isolated => BlastRadius::Isolated,
                    CoreBlastRadius::Subsystem => BlastRadius::Subsystem,
                    CoreBlastRadius::System => BlastRadius::System,
                    CoreBlastRadius::External => BlastRadius::External,
                },
            },
            required_approval_level,
            authority_delta: AuthorityDeltaZero,
            provenance_digest,
            timestamp: req.timestamp,
        };

        // 4. Atomically record admitted state and replay digest
        {
            let mut seen = self.seen_proposal_digests.lock().unwrap();
            seen.insert(digest_hex);
        }
        {
            let mut store = self.admitted_proposals.lock().unwrap();
            store.insert(
                proposal_id_str,
                (proposal, risk_context, req.session_id.clone()),
            );
        }

        Ok(response)
    }

    /// Retrieve admitted proposal and risk context for downstream execution binding
    pub fn get_admitted(
        &self,
        proposal_id: &str,
    ) -> Option<(GovernedActionProposal, RiskEvaluationContext)> {
        self.lookup(proposal_id)
            .map(|(proposal, risk, _)| (proposal, risk))
    }

    fn lookup(&self, proposal_id: &str) -> Option<AdmittedProposal> {
        let store = self.admitted_proposals.lock().unwrap();
        store.get(proposal_id).cloned()
    }
}

type AdmittedProposal = (GovernedActionProposal, RiskEvaluationContext, SessionId);

/// Hashes each part with its length, so moving text between parts changes the result.
fn framed_digest<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Derives the governed proposal and its risk from a request. Admission and later evidence
/// checks both use this, so neither has to trust a stored or supplied copy.
pub(crate) fn govern(req: &ProposalRequest) -> (GovernedActionProposal, RiskEvaluationContext) {
    let operation = format!("{:?}", req.proposed_operation);
    let created = req.timestamp.to_rfc3339();
    let mut parts = vec![
        "SOVEREIGN_OS:PROPOSAL:v2",
        req.user_id.as_str(),
        req.session_id.as_str(),
        &req.intent,
        &operation,
        &created,
    ];
    let evidence = req.source_evidence_references.iter();
    parts.extend(evidence.map(|digest| digest.as_str()));
    let digest = framed_digest(parts);
    let proposal = GovernedActionProposal {
        schema_version: "v1.0.0".to_string(),
        // The approver signs this identifier, so it carries the whole digest.
        proposal_id: format!("prop_{digest}"),
        proposer_identity: req.user_id.as_str().to_string(),
        source_evidence_references: req
            .source_evidence_references
            .iter()
            .map(|e| e.as_str().to_string())
            .collect(),
        intent: req.intent.clone(),
        proposed_operation: match req.proposed_operation {
            ProposedOperation::EmitNotification => CoreProposedOperation::EmitNotification,
            ProposedOperation::RequestReview => CoreProposedOperation::RequestReview,
            ProposedOperation::RequestApproval => CoreProposedOperation::RequestApproval,
            ProposedOperation::RequestStateMutation => CoreProposedOperation::RequestStateMutation,
        },
        risk_evaluation_reference: None,
        created_timestamp: created,
        expiration_timestamp: "2099-12-31T23:59:59Z".to_string(),
        provenance_digest: digest,
    };
    let risk = RiskEvaluator::evaluate_proposal(&proposal);
    (proposal, risk)
}

/// The one authorization check for every path that leads to execution.
///
/// `proposal` and `risk` must be derived by the verifier, never taken from the caller. The
/// approver's and the caller's signatures must both hold and must name the same proposal,
/// caller, user and risk, at a sufficient approval level. Returns the only execution
/// identifier that this signed request can have.
pub(crate) fn authorize(
    req: &ExecutionRequest,
    proposal: &GovernedActionProposal,
    risk: &RiskEvaluationContext,
    receipt: &ApprovalReceipt,
) -> Result<ExecutionId, AdmissionError> {
    // Relational Matching: Request vs Proposal vs Receipt
    if req.proposal_id.as_str() != proposal.proposal_id {
        return Err(AdmissionError::RelationalMismatch(
            "ExecutionRequest.proposal_id does not match GovernedActionProposal.proposal_id"
                .to_string(),
        ));
    }

    if req.approval_receipt_id.as_str() != receipt.receipt_id {
        return Err(AdmissionError::RelationalMismatch(
            "ExecutionRequest.approval_receipt_id does not match ApprovalReceipt.receipt_id"
                .to_string(),
        ));
    }

    if receipt.proposal_id != proposal.proposal_id {
        return Err(AdmissionError::RelationalMismatch(
            "ApprovalReceipt.proposal_id does not match GovernedActionProposal.proposal_id"
                .to_string(),
        ));
    }

    // Receipt Integrity Validation
    receipt.validate_integrity()?;
    let mut unsigned = req.clone();
    unsigned.signature.clear();
    crate::approval::verify_signed(
        "SOVEREIGN_EXECUTION_KEY",
        b"execution-v1",
        &(&unsigned, receipt, proposal),
        &req.signature,
    )?;

    // Both signatures are verified, so these are the approver's and the caller's own words.
    if receipt.intended_caller.trim().is_empty() || receipt.intended_caller != req.caller_identity {
        return Err(AdmissionError::RelationalMismatch(
            "ApprovalReceipt.intended_caller does not match ExecutionRequest.caller_identity"
                .to_string(),
        ));
    }
    if req.user_id.as_str() != proposal.proposer_identity {
        return Err(AdmissionError::RelationalMismatch(
            "ExecutionRequest.user_id does not match the user who made the proposal".to_string(),
        ));
    }

    // Risk Context Binding Match
    if receipt.risk_context_id != risk.context_id {
        return Err(AdmissionError::RiskContextMismatch);
    }

    // Approval Scope & Hierarchy Check
    let required_level = match risk.risk_level {
        CoreRiskLevel::Low => CoreApprovalLevel::Peer,
        CoreRiskLevel::Medium => CoreApprovalLevel::Operator,
        CoreRiskLevel::High | CoreRiskLevel::Critical => CoreApprovalLevel::Governance,
    };
    receipt
        .verify_scope(required_level)
        .map_err(|_| AdmissionError::InsufficientApprovalScope)?;

    let issued = req.timestamp.to_rfc3339();
    let digest = framed_digest([
        "SOVEREIGN_OS:EXECUTION_ID:v2",
        &proposal.proposal_id,
        &receipt.receipt_id,
        &req.caller_identity,
        &issued,
    ]);
    ExecutionId::new(format!("exe_{}", &digest[..24]))
        .map_err(|e| AdmissionError::RelationalMismatch(e.to_string()))
}

/// Execution Admission Gate: Evaluates authorization binding and claims pre-dispatch execution tokens.
pub struct ExecutionAdmissionGate {
    consumed_authorizations: Mutex<HashSet<(String, String)>>,
}

impl Default for ExecutionAdmissionGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionAdmissionGate {
    pub fn new() -> Self {
        Self {
            consumed_authorizations: Mutex::new(HashSet::new()),
        }
    }

    /// Evaluates execution admission against admitted state, verifies cryptographic bindings,
    /// checks replay, and reserves an ExecutionId.
    pub fn admit_execution(
        &self,
        req: &ExecutionRequest,
        proposal_gate: &ProposalAdmissionGate,
        receipt: &ApprovalReceipt,
    ) -> Result<ExecutionResponse, AdmissionError> {
        // 1. Authoritative lookup from ProposalAdmissionGate
        let (proposal, risk_ctx, session_id) = proposal_gate
            .lookup(req.proposal_id.as_str())
            .ok_or(AdmissionError::ProposalNotFound)?;

        // 2. Signatures, relational bindings, risk and approval level
        let execution_id = authorize(req, &proposal, &risk_ctx, receipt)?;
        if req.session_id != session_id {
            return Err(AdmissionError::RelationalMismatch(
                "ExecutionRequest.session_id does not match the session that made the proposal"
                    .to_string(),
            ));
        }

        // 3. Anti-Replay: Consume (proposal_id, approval_receipt_id) tuple
        let auth_key = (proposal.proposal_id.clone(), receipt.receipt_id.clone());
        {
            let mut consumed = self.consumed_authorizations.lock().unwrap();
            if consumed.contains(&auth_key) {
                return Err(AdmissionError::ReplayDetected);
            }
            consumed.insert(auth_key);
        }

        let evidence_package_digest = Sha256Digest::new(proposal.provenance_digest.clone())
            .map_err(|e| AdmissionError::RelationalMismatch(e.to_string()))?;

        // 4. Emit Pre-Dispatch ExecutionResponse (NOT_DISPATCHED / PENDING)
        Ok(ExecutionResponse {
            schema_version: SchemaVersionV1,
            execution_id,
            proposal_id: req.proposal_id.clone(),
            approval_receipt_id: req.approval_receipt_id.clone(),
            claim_state: ClaimState::ExecutionClaimed,
            dispatch_state: DispatchState::NotDispatched,
            outcome_state: OutcomeState::Pending,
            authority_delta: AuthorityDeltaZero,
            evidence_package_digest,
            timestamp: req.timestamp,
        })
    }
}
