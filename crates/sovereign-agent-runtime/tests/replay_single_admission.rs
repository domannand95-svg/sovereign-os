//! P2 regression: replaying a runtime event log applies the same single-admission
//! rule as the live registry. One signed evaluation yields at most one admitted
//! grant, whatever issuance time each grant records. Synthetic keys and data only.

use sovereign_agent_runtime::capability::{
    derive_request_id, issue_grant, CapabilityGrant, CapabilityRequest, CapabilityScope,
    CapabilityType, EvaluationResult, GrantId, GrantStatus, PolicyAuthority, RequestId,
    RequestStatus, SignedEvaluation,
};
use sovereign_agent_runtime::execution::{derive_attempt_id, AttemptId, ExecutionAttempt};
use sovereign_agent_runtime::identity::{derive_identity_id, AgentClass, Digest, PolicyId};
use sovereign_agent_runtime::replay::{replay, ReplayError, RuntimeEvent};
use sovereign_audit::RecordId;

const POLICY: &str = "policy_engine_v1";
const EXECUTION_KEY: [u8; 32] = [3u8; 32];

fn requester() -> sovereign_agent_runtime::identity::AgentIdentityId {
    derive_identity_id(
        &Digest("11".repeat(32)),
        &AgentClass::LocalModel,
        &PolicyId(POLICY.into()),
    )
}

fn request(target: &str) -> CapabilityRequest {
    let mut request = CapabilityRequest {
        schema_version: "CAPABILITY_REQUEST-v1".into(),
        request_id: RequestId(String::new()),
        requester_identity: requester(),
        proposal_reference: RecordId::from_bytes([9u8; 32]),
        capability_type: CapabilityType::Write,
        requested_scope: CapabilityScope {
            target_resource: target.into(),
            target_reference: RecordId::from_bytes([1u8; 32]),
            permissions: vec!["write".into()],
        },
        created_at: "2026-08-20T09:55:00Z".into(),
        status: RequestStatus::Pending,
    };
    request.request_id = derive_request_id(
        &request.requester_identity,
        &request.proposal_reference,
        &request.capability_type,
        &request.requested_scope,
        &request.created_at,
    );
    request
}

fn authority() -> PolicyAuthority {
    PolicyAuthority::from_seed(POLICY, [7u8; 32])
}

fn approve(request: &CapabilityRequest) -> SignedEvaluation {
    authority().evaluate(
        request,
        EvaluationResult::Approved {
            scope: request.requested_scope.clone(),
            expires_at: "2026-08-20T11:00:00Z".into(),
        },
        "2026-08-20T09:59:00Z",
    )
}

fn grant(request: &CapabilityRequest, evaluation: &SignedEvaluation, at: &str) -> CapabilityGrant {
    issue_grant(request, evaluation, &authority().verifying_key(), at).unwrap()
}

fn admitted(grant: &CapabilityGrant, at: &str) -> RuntimeEvent {
    RuntimeEvent::GrantAdmitted {
        grant: grant.clone(),
        recorded_at: at.into(),
    }
}

fn executed(grant_id: &GrantId, target: &str, at: &str) -> RuntimeEvent {
    let mut attempt = ExecutionAttempt {
        schema_version: "EXECUTION_ATTEMPT-v1".into(),
        attempt_id: AttemptId(String::new()),
        grant_reference: grant_id.clone(),
        executor_identity: requester(),
        operation_type: "write".into(),
        target_resource: target.into(),
        target_reference: RecordId::from_bytes([1u8; 32]),
        created_at: at.into(),
    };
    attempt.attempt_id = derive_attempt_id(
        &attempt.grant_reference,
        &attempt.executor_identity,
        &attempt.operation_type,
        &attempt.target_resource,
        &attempt.target_reference,
        &attempt.created_at,
    );
    RuntimeEvent::ExecutionAuthorized {
        attempt,
        recorded_at: at.into(),
    }
}

#[test]
fn log_with_two_grants_from_one_evaluation_is_refused() {
    let target = "repo/src/lib.rs";
    let request = request(target);
    let evaluation = approve(&request);
    let first = grant(&request, &evaluation, "2026-08-20T10:00:00Z");
    let second = grant(&request, &evaluation, "2026-08-20T10:05:00Z");
    assert_ne!(first.grant_id, second.grant_id);
    assert_eq!(first.evaluation_digest, second.evaluation_digest);

    let events = [
        admitted(&first, "2026-08-20T10:00:00Z"),
        executed(&first.grant_id, target, "2026-08-20T10:01:00Z"),
        admitted(&second, "2026-08-20T10:05:00Z"),
        executed(&second.grant_id, target, "2026-08-20T10:06:00Z"),
    ];
    assert_eq!(
        replay(&events, &EXECUTION_KEY),
        Err(ReplayError::DuplicateEvaluation)
    );
}

#[test]
fn revoked_grant_cannot_be_replaced_from_the_same_evaluation() {
    let target = "repo/src/lib.rs";
    let request = request(target);
    let evaluation = approve(&request);
    let first = grant(&request, &evaluation, "2026-08-20T10:00:00Z");
    let second = grant(&request, &evaluation, "2026-08-20T10:05:00Z");

    let events = [
        admitted(&first, "2026-08-20T10:00:00Z"),
        RuntimeEvent::GrantRevoked {
            grant_id: first.grant_id.clone(),
            recorded_at: "2026-08-20T10:02:00Z".into(),
        },
        admitted(&second, "2026-08-20T10:05:00Z"),
    ];
    assert_eq!(
        replay(&events, &EXECUTION_KEY),
        Err(ReplayError::DuplicateEvaluation)
    );
}

#[test]
fn distinct_evaluations_each_replay_once() {
    let first_request = request("repo/src/lib.rs");
    let second_request = request("repo/src/main.rs");
    let first = grant(
        &first_request,
        &approve(&first_request),
        "2026-08-20T10:00:00Z",
    );
    let second = grant(
        &second_request,
        &approve(&second_request),
        "2026-08-20T10:00:00Z",
    );
    assert_ne!(first.evaluation_digest, second.evaluation_digest);

    let events = [
        admitted(&first, "2026-08-20T10:00:00Z"),
        admitted(&second, "2026-08-20T10:00:00Z"),
        executed(&first.grant_id, "repo/src/lib.rs", "2026-08-20T10:01:00Z"),
        executed(&second.grant_id, "repo/src/main.rs", "2026-08-20T10:01:00Z"),
    ];
    let state = replay(&events, &EXECUTION_KEY).unwrap();
    assert_eq!(state.grants.len(), 2);
    assert_eq!(state.consumed_grants.len(), 2);
    assert!(state
        .grants
        .values()
        .all(|status| *status == GrantStatus::Active));
}

#[test]
fn duplicate_grant_and_duplicate_execution_are_still_refused() {
    let target = "repo/src/lib.rs";
    let request = request(target);
    let first = grant(&request, &approve(&request), "2026-08-20T10:00:00Z");

    let duplicate_grant = [
        admitted(&first, "2026-08-20T10:00:00Z"),
        admitted(&first, "2026-08-20T10:01:00Z"),
    ];
    assert_eq!(
        replay(&duplicate_grant, &EXECUTION_KEY),
        Err(ReplayError::DuplicateGrant)
    );

    let duplicate_execution = [
        admitted(&first, "2026-08-20T10:00:00Z"),
        executed(&first.grant_id, target, "2026-08-20T10:01:00Z"),
        executed(&first.grant_id, target, "2026-08-20T10:02:00Z"),
    ];
    assert_eq!(
        replay(&duplicate_execution, &EXECUTION_KEY),
        Err(ReplayError::DuplicateExecution)
    );
}
