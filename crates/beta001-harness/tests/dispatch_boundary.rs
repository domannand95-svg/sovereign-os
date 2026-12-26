//! Boundary Tests for ADAM-012-B
//!
//! Validates acceptance criteria B012-001 through B012-007.

use sovereign_agent_runtime::clock::Stamp;

use beta001_harness::approval::{ApprovalLevel, ApprovalReceipt};
use beta001_harness::dispatch::{
    DeterministicDispatcher, DeterministicExecutionContext, DeterministicWorker, DispatchError,
    ExecutionReservationStore, WorkerError,
};
use beta001_harness::service::admission::{ExecutionAdmissionGate, ProposalAdmissionGate};
use beta001_harness::service::client::{AuthenticatedClientContext, ClientSanitizer};
use beta001_harness::service::evidence::ServiceEvidencePackage;
use beta001_harness::service::inference::{InferenceGatewayAdapter, RecordedTransportOutcome};
use beta001_harness::service_contract::{
    ApprovalReceiptId, DispatchState, ExecutionId, ExecutionRequest, ProposalRequest,
    ProposedOperation, SchemaVersionV1, SessionId, Sha256Digest, UserId,
};
use beta001_harness::state::{StateMutation, StateTree};

fn create_valid_evidence_package() -> ServiceEvidencePackage {
    let now = Stamp::now();
    let auth_ctx = AuthenticatedClientContext {
        authenticated_user_id: UserId::new("usr_dispatch_test".to_string()).unwrap(),
        authenticated_session_id: SessionId::new("ses_dispatch_100".to_string()).unwrap(),
    };

    let raw_req = ProposalRequest {
        schema_version: SchemaVersionV1,
        user_id: auth_ctx.authenticated_user_id.clone(),
        session_id: auth_ctx.authenticated_session_id.clone(),
        intent: "Governed state transaction request".to_string(),
        proposed_operation: ProposedOperation::RequestReview,
        source_evidence_references: vec![Sha256Digest::new(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
        )
        .unwrap()],
        timestamp: now,
    };

    let sanitized =
        ClientSanitizer::sanitize_proposal_request(raw_req.clone(), &auth_ctx, now).unwrap();
    let prop_gate = ProposalAdmissionGate::new();
    let prop_res = prop_gate.admit_proposal(&raw_req).unwrap();
    let (_, risk_ctx) = prop_gate
        .get_admitted(prop_res.proposal_id.as_str())
        .unwrap();

    let receipt = ApprovalReceipt {
        receipt_id: "apr_gov_dispatch_1".to_string(),
        proposal_id: prop_res.proposal_id.as_str().to_string(),
        risk_context_id: risk_ctx.context_id.clone(),
        approver_identity: "governance_peer_1".to_string(),
        intended_caller: "agent_runner_1".to_string(),
        approval_level: ApprovalLevel::Peer,
        timestamp: "2026-08-24T02:05:00Z".to_string(),
        expiration_timestamp: "2099-12-31T23:59:59Z".to_string(),
        signature: "crypto_sig_dispatch".to_string(),
    };

    let exec_gate = ExecutionAdmissionGate::new();
    let exec_req = ExecutionRequest {
        schema_version: SchemaVersionV1,
        user_id: auth_ctx.authenticated_user_id.clone(),
        session_id: auth_ctx.authenticated_session_id.clone(),
        proposal_id: prop_res.proposal_id.clone(),
        approval_receipt_id: ApprovalReceiptId::new(receipt.receipt_id.clone()).unwrap(),
        caller_identity: "agent_runner_1".to_string(),
        signature: "caller_sig_xyz".to_string(),
        timestamp: now,
    };
    let mut receipt_to_sign = receipt;
    receipt_to_sign.signature.clear();
    receipt_to_sign.signature = support_scan::sign("approval-v1", &receipt_to_sign);
    let receipt = receipt_to_sign;
    let mut exec_req = exec_req;
    exec_req.signature.clear();
    let (signed_proposal, _) = prop_gate
        .get_admitted(exec_req.proposal_id.as_str())
        .unwrap();
    exec_req.signature =
        support_scan::sign("execution-v1", &(&exec_req, &receipt, &signed_proposal));
    let exec_res = exec_gate
        .admit_execution(&exec_req, &prop_gate, &receipt)
        .unwrap();

    let inf = InferenceGatewayAdapter::record_transport(
        auth_ctx.authenticated_session_id.clone(),
        "gemini-2.5-pro",
        "adapter_v1",
        "Evaluate dispatch precondition",
        RecordedTransportOutcome::Success {
            raw_model_output: "Ready".to_string(),
        },
        now,
    )
    .unwrap();

    ServiceEvidencePackage::build(
        sanitized,
        prop_res,
        risk_ctx,
        receipt,
        exec_req,
        exec_res,
        vec![inf],
        now,
    )
    .unwrap()
}

struct MockSuccessWorker;
impl DeterministicWorker for MockSuccessWorker {
    fn execute(
        &self,
        ctx: &DeterministicExecutionContext,
        _snapshot: &StateTree,
    ) -> Result<Vec<StateMutation>, WorkerError> {
        let key = format!("state:{}", ctx.execution_id.as_str()).into_bytes();
        Ok(vec![StateMutation::put(key, b"completed")])
    }
}

struct MockPanicWorker;
impl DeterministicWorker for MockPanicWorker {
    fn execute(
        &self,
        _ctx: &DeterministicExecutionContext,
        _snapshot: &StateTree,
    ) -> Result<Vec<StateMutation>, WorkerError> {
        panic!("Fatal worker invariant breached");
    }
}

#[test]
fn test_b012_001_invalid_evidence_package_rejected() {
    let mut package = create_valid_evidence_package();
    package.proposal_response.provenance_digest = Sha256Digest::new(
        "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
    )
    .unwrap();

    let store = ExecutionReservationStore::new();
    let tree = StateTree::new();

    let res = DeterministicDispatcher::prepare_dispatch(&package, &store, &tree, 1);
    assert!(matches!(
        res,
        Err(DispatchError::EvidenceVerificationFailed(_))
    ));
}

#[test]
fn test_b012_002_invalid_pre_dispatch_triad_rejected() {
    let mut package = create_valid_evidence_package();
    package.execution_response.dispatch_state = DispatchState::Dispatched; // Invalid pre-dispatch

    // Reseal package with modified execution response
    let resealed = ServiceEvidencePackage::build(
        package.sanitized_ingress,
        package.proposal_response,
        package.risk_context,
        package.approval_receipt,
        package.execution_request,
        package.execution_response,
        package.inference_records,
        package.closed_timestamp,
    )
    .unwrap();

    let store = ExecutionReservationStore::new();
    let tree = StateTree::new();

    let res = DeterministicDispatcher::prepare_dispatch(&resealed, &store, &tree, 1);
    assert!(matches!(
        res,
        Err(DispatchError::InvalidPreDispatchState(_))
    ));
}

#[test]
fn test_b012_003_state_root_mismatch_rejected() {
    let package = create_valid_evidence_package();
    let store = ExecutionReservationStore::new();
    let tree = StateTree::new();

    let ctx = DeterministicDispatcher::prepare_dispatch(&package, &store, &tree, 1).unwrap();

    // Mutate state tree after preparation to simulate drift
    let mut drifted_tree = tree.clone();
    drifted_tree.apply_raw_mutations(&[StateMutation::put(b"drift_key", b"drift_val")]);

    let worker = MockSuccessWorker;
    let res = DeterministicDispatcher::dispatch_sandboxed(&worker, &ctx, &drifted_tree);
    assert!(matches!(res, Err(DispatchError::StateRootMismatch { .. })));
}

#[test]
fn test_b012_004_atomic_reservation_cas_and_duplicate_rejection() {
    let package = create_valid_evidence_package();
    let store = ExecutionReservationStore::new();
    let tree = StateTree::new();

    let res1 = DeterministicDispatcher::prepare_dispatch(&package, &store, &tree, 1);
    assert!(res1.is_ok());

    // Second reservation attempt with same execution_id must fail
    let res2 = DeterministicDispatcher::prepare_dispatch(&package, &store, &tree, 2);
    assert!(matches!(
        res2,
        Err(DispatchError::DispatchAlreadyReserved(_))
    ));
}

#[test]
fn test_b012_005_deterministic_context_and_seed_derivation() {
    let package = create_valid_evidence_package();
    let store = ExecutionReservationStore::new();
    let tree = StateTree::new();

    let ctx = DeterministicDispatcher::prepare_dispatch(&package, &store, &tree, 1).unwrap();

    assert_eq!(ctx.expected_revision, 0);
    assert_eq!(ctx.expected_state_root, tree.compute_state_root());
    assert_eq!(ctx.granted_scope, ProposedOperation::RequestReview);

    let expected_seed = DeterministicExecutionContext::derive_seed(
        &package.package_digest,
        &package.execution_response.execution_id,
        0,
    );
    assert_eq!(ctx.deterministic_seed, expected_seed);
}

#[test]
fn test_b012_006_worker_panic_contained_without_leak() {
    let package = create_valid_evidence_package();
    let store = ExecutionReservationStore::new();
    let tree = StateTree::new();

    let ctx = DeterministicDispatcher::prepare_dispatch(&package, &store, &tree, 1).unwrap();
    let panic_worker = MockPanicWorker;

    let res = DeterministicDispatcher::dispatch_sandboxed(&panic_worker, &ctx, &tree);
    assert!(
        matches!(res, Err(DispatchError::WorkerFailed(WorkerError::ExecutionFailure(msg))) if msg.contains("PANIC_CONTAINED"))
    );

    // Tree remains completely unchanged
    assert_eq!(tree.revision(), 0);
}

#[test]
fn test_b012_007_worker_execution_purity() {
    let package = create_valid_evidence_package();
    let store = ExecutionReservationStore::new();
    let tree = StateTree::new();

    let ctx = DeterministicDispatcher::prepare_dispatch(&package, &store, &tree, 1).unwrap();
    let worker = MockSuccessWorker;

    let mutations = DeterministicDispatcher::dispatch_sandboxed(&worker, &ctx, &tree).unwrap();
    assert_eq!(mutations.len(), 1);
    assert_eq!(
        mutations[0].key(),
        format!("state:{}", ctx.execution_id.as_str()).as_bytes()
    );

    // Ensure snapshot was strictly read-only and no mutation escaped to tree
    assert_eq!(tree.len(), 0);
    assert_eq!(tree.revision(), 0);
}

fn sign_request(package: &mut ServiceEvidencePackage) {
    let gate = ProposalAdmissionGate::new();
    let ingress = &package.sanitized_ingress.original_request;
    let id = gate.admit_proposal(ingress).unwrap().proposal_id;
    let (proposal, _) = gate.get_admitted(id.as_str()).unwrap();
    package.execution_request.signature.clear();
    package.execution_request.signature = support_scan::sign(
        "execution-v1",
        &(
            &package.execution_request,
            &package.approval_receipt,
            &proposal,
        ),
    );
}

/// Seals the package again, as anyone can, so that only the authorization can object.
fn reseal(package: &mut ServiceEvidencePackage) {
    package.package_digest = ServiceEvidencePackage::derive_package_digest(
        &package.sanitized_ingress,
        &package.proposal_response,
        &package.risk_context,
        &package.approval_receipt,
        &package.execution_request,
        &package.execution_response,
        &package.inference_records,
        &package.closed_timestamp,
    )
    .unwrap();
}

#[test]
fn a_made_up_execution_claim_is_not_dispatched() {
    type Change = fn(&mut ServiceEvidencePackage);
    let changes: [(&str, Change); 7] = [
        ("new execution id", |p| {
            p.execution_response.execution_id =
                ExecutionId::new("exe_made_up_00000000000000".to_string()).unwrap()
        }),
        ("unsigned request", |p| {
            p.execution_request.signature = "00".repeat(64)
        }),
        ("other caller, unsigned", |p| {
            p.execution_request.caller_identity = "someone_else".to_string()
        }),
        ("other caller, signed", |p| {
            p.execution_request.caller_identity = "someone_else".to_string();
            sign_request(p);
        }),
        ("other session, signed", |p| {
            p.execution_request.session_id = SessionId::new("ses_other_1".to_string()).unwrap();
            sign_request(p);
        }),
        ("other risk", |p| {
            p.risk_context.risk_level = beta001_harness::risk::RiskLevel::Medium
        }),
        ("other time", |p| {
            p.execution_response.timestamp =
                Stamp::parse_from_rfc3339("2026-08-24T02:05:00Z").unwrap()
        }),
    ];
    for (name, change) in changes {
        let mut package = create_valid_evidence_package();
        change(&mut package);
        reseal(&mut package);
        let store = ExecutionReservationStore::new();
        let result =
            DeterministicDispatcher::prepare_dispatch(&package, &store, &StateTree::new(), 1);
        assert!(
            matches!(result, Err(DispatchError::EvidenceVerificationFailed(_))),
            "{name}: {result:?}"
        );
    }
}

#[test]
fn a_low_level_approval_does_not_dispatch_a_state_change() {
    let mut package = create_valid_evidence_package();
    let gate = ProposalAdmissionGate::new();
    let ingress = &mut package.sanitized_ingress.original_request;
    ingress.proposed_operation = ProposedOperation::RequestStateMutation;
    let proposal = gate.admit_proposal(ingress).unwrap();
    let (_, risk) = gate.get_admitted(proposal.proposal_id.as_str()).unwrap();
    package.approval_receipt.proposal_id = proposal.proposal_id.as_str().to_string();
    package.approval_receipt.risk_context_id = risk.context_id.clone();
    package.approval_receipt.signature.clear();
    package.approval_receipt.signature =
        support_scan::sign("approval-v1", &package.approval_receipt);
    package.execution_request.proposal_id = proposal.proposal_id.clone();
    package.execution_response.proposal_id = proposal.proposal_id.clone();
    package.execution_response.evidence_package_digest = proposal.provenance_digest.clone();
    package.risk_context = risk;
    package.proposal_response = proposal;
    sign_request(&mut package);
    reseal(&mut package);
    let store = ExecutionReservationStore::new();
    let result = DeterministicDispatcher::prepare_dispatch(&package, &store, &StateTree::new(), 1);
    assert!(
        matches!(&result, Err(DispatchError::EvidenceVerificationFailed(text)) if text.contains("InsufficientApprovalScope")),
        "{result:?}"
    );
}

#[test]
fn one_approval_dispatches_once_even_if_the_caller_signs_again() {
    let first = create_valid_evidence_package();
    let mut second = first.clone();
    // A later request by the same caller, properly signed and admitted by another gate.
    second.execution_request.timestamp = Stamp::parse_from_rfc3339("2026-08-24T02:06:00Z").unwrap();
    sign_request(&mut second);
    let proposals = ProposalAdmissionGate::new();
    proposals
        .admit_proposal(&second.sanitized_ingress.original_request)
        .unwrap();
    second.execution_response = ExecutionAdmissionGate::new()
        .admit_execution(
            &second.execution_request,
            &proposals,
            &second.approval_receipt,
        )
        .unwrap();
    reseal(&mut second);
    assert_eq!(second.verify_chain(), Ok(()));
    let store = ExecutionReservationStore::new();
    let tree = StateTree::new();
    assert!(DeterministicDispatcher::prepare_dispatch(&first, &store, &tree, 1).is_ok());
    assert!(matches!(
        DeterministicDispatcher::prepare_dispatch(&second, &store, &tree, 2),
        Err(DispatchError::DispatchAlreadyReserved(_))
    ));
}

mod support_scan;
