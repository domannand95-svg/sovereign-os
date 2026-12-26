//! Negative Boundary Tests for ADAM-010-D
//!
//! Proves that the Execution Adapter Gate strictly enforces integrated governance
//! proofs and refuses bypassed, replayed, or scope-mismatched actions.

use beta001_harness::adapter::{AdapterIsolationError, ExecutionAdapterGate};
use beta001_harness::approval::{ApprovalLevel, ApprovalReceipt, ApprovalValidationError};
use beta001_harness::proposal::{GovernedActionProposal, ProposedOperation};
use beta001_harness::risk::{RiskEvaluationContext, RiskEvaluator, RiskLevel};
use beta001_harness::service_contract::{
    ApprovalReceiptId, ExecutionRequest, ProposalId, SchemaVersionV1, SessionId, UserId,
};
use sovereign_agent_runtime::clock::Stamp;

fn request_for(
    proposal: &GovernedActionProposal,
    receipt: &ApprovalReceipt,
    caller: &str,
) -> ExecutionRequest {
    let mut request = ExecutionRequest {
        schema_version: SchemaVersionV1,
        user_id: UserId::new(proposal.proposer_identity.clone()).unwrap(),
        session_id: SessionId::new("ses_adapter_1".to_string()).unwrap(),
        proposal_id: ProposalId::new(proposal.proposal_id.clone()).unwrap(),
        approval_receipt_id: ApprovalReceiptId::new(receipt.receipt_id.clone()).unwrap(),
        caller_identity: caller.to_string(),
        signature: String::new(),
        timestamp: Stamp::now(),
    };
    request.signature = support_scan::sign("execution-v1", &(&request, receipt, proposal));
    request
}

fn setup_fixtures(
    op: ProposedOperation,
    approval_level: ApprovalLevel,
) -> (
    GovernedActionProposal,
    RiskEvaluationContext,
    ApprovalReceipt,
    ExecutionRequest,
) {
    let prop = GovernedActionProposal {
        schema_version: "v1.0.0".to_string(),
        proposal_id: "prop_010_d_001".to_string(),
        proposer_identity: "usr_evaluated_source".to_string(),
        source_evidence_references: vec!["evidence-1".to_string()],
        intent: "Execute standard workload".to_string(),
        proposed_operation: op,
        risk_evaluation_reference: None,
        created_timestamp: "2026-08-24T01:00:00Z".to_string(),
        expiration_timestamp: "2099-12-31T23:59:59Z".to_string(),
        provenance_digest: "digest".to_string(),
    };

    let ctx = RiskEvaluator::evaluate_proposal(&prop);

    let receipt = ApprovalReceipt {
        receipt_id: "apr_receipt_001".to_string(),
        proposal_id: prop.proposal_id.clone(),
        risk_context_id: ctx.context_id.clone(),
        approver_identity: "governance-node".to_string(),
        intended_caller: "orchestrator_daemon".to_string(),
        approval_level,
        timestamp: "2026-08-24T01:05:00Z".to_string(),
        expiration_timestamp: "2099-12-31T23:59:59Z".to_string(),
        signature: "valid-signature".to_string(),
    };

    let mut receipt = receipt;
    receipt.signature.clear();
    receipt.signature = support_scan::sign("approval-v1", &receipt);
    let request = request_for(&prop, &receipt, "orchestrator_daemon");
    (prop, ctx, receipt, request)
}

#[test]
fn test_e010_d_001_missing_or_invalid_approval_rejected() {
    let (prop, ctx, mut receipt, request) =
        setup_fixtures(ProposedOperation::EmitNotification, ApprovalLevel::Peer);
    receipt.signature = "unsigned".to_string(); // Invalid signature

    let gate = ExecutionAdapterGate::new();
    assert_eq!(
        gate.verify_execution_readiness(&prop, &ctx, &receipt, &request),
        Err(AdapterIsolationError::MissingOrInvalidApproval(
            ApprovalValidationError::InvalidSignature
        ))
    );
}

#[test]
fn test_e010_d_002_wrong_scope_rejected() {
    // High risk (RequestStateMutation) structurally maps to System BlastRadius and requires Governance approval.
    // We attempt to bypass by providing Peer approval.
    let (prop, ctx, receipt, request) =
        setup_fixtures(ProposedOperation::RequestStateMutation, ApprovalLevel::Peer);

    let gate = ExecutionAdapterGate::new();
    assert_eq!(
        gate.verify_execution_readiness(&prop, &ctx, &receipt, &request),
        Err(AdapterIsolationError::MissingOrInvalidApproval(
            ApprovalValidationError::InsufficientApprovalScope
        ))
    );
}

#[test]
fn test_e010_d_003_replay_rejected() {
    let (prop, ctx, receipt, request) =
        setup_fixtures(ProposedOperation::RequestReview, ApprovalLevel::Operator);

    let gate = ExecutionAdapterGate::new();

    // First execution authorization attempt must succeed and burn the token
    assert_eq!(
        gate.verify_execution_readiness(&prop, &ctx, &receipt, &request),
        Ok(())
    );

    // Immediate replay of the identical evidence package must be rejected
    assert_eq!(
        gate.verify_execution_readiness(&prop, &ctx, &receipt, &request),
        Err(AdapterIsolationError::ReplayDetected)
    );
}

#[test]
fn test_e010_d_004_proposal_mismatch_rejected() {
    let (prop, ctx, mut receipt, request) =
        setup_fixtures(ProposedOperation::EmitNotification, ApprovalLevel::Peer);

    // Receipt points to an alternate proposal identifier
    receipt.proposal_id = "rogue-proposal-xyz".to_string();

    let gate = ExecutionAdapterGate::new();
    assert_eq!(
        gate.verify_execution_readiness(&prop, &ctx, &receipt, &request),
        Err(AdapterIsolationError::ProposalMismatch)
    );
}

#[test]
fn an_approval_needs_its_named_caller_and_the_derived_risk() {
    let (prop, ctx, receipt, request) =
        setup_fixtures(ProposedOperation::RequestStateMutation, ApprovalLevel::Peer);
    let gate = ExecutionAdapterGate::new();
    let mut lowered = ctx.clone();
    lowered.risk_level = RiskLevel::Low;
    assert_eq!(
        gate.verify_execution_readiness(&prop, &lowered, &receipt, &request),
        Err(AdapterIsolationError::RiskContextMismatch)
    );

    let (prop, ctx, receipt, request) =
        setup_fixtures(ProposedOperation::EmitNotification, ApprovalLevel::Peer);
    let other = request_for(&prop, &receipt, "someone_else");
    assert!(matches!(
        gate.verify_execution_readiness(&prop, &ctx, &receipt, &other),
        Err(AdapterIsolationError::ExecutionNotAuthorized(_))
    ));
    let mut unsigned = request.clone();
    unsigned.signature = "00".repeat(64);
    assert!(matches!(
        gate.verify_execution_readiness(&prop, &ctx, &receipt, &unsigned),
        Err(AdapterIsolationError::MissingOrInvalidApproval(_))
    ));
    assert_eq!(
        gate.verify_execution_readiness(&prop, &ctx, &receipt, &request),
        Ok(())
    );
}

mod support_scan;
