//! OS1 regression: one signed evaluation is admitted at most once per registry,
//! whatever issuance time the caller supplies. Synthetic keys and data only.

use sovereign_agent_runtime::capability::{
    derive_grant_id, derive_request_id, CapabilityRequest, CapabilityScope, CapabilityType,
    EvaluationResult, GrantId, GrantStatus, PolicyAuthority, RequestId, RequestStatus,
    SignedEvaluation,
};
use sovereign_agent_runtime::execution::{
    derive_attempt_id, AttemptId, CapabilityRegistry, ExecutionAttempt,
    ExecutionAuthorizationError, FixedClock,
};
use sovereign_agent_runtime::identity::{
    derive_identity_id, AgentClass, AgentIdentity, AgentIdentityStatus, Digest, PolicyId,
    ReplayTimestamp, SchemaVersion,
};
use sovereign_audit::RecordId;

const POLICY: &str = "policy_engine_v1";
const FIRST_ISSUE: &str = "2026-08-20T10:00:00Z";
const SECOND_ISSUE: &str = "2026-08-20T10:05:00Z";
const ATTEMPT_AT: &str = "2026-08-20T10:15:00Z";

fn identity() -> AgentIdentity {
    let key = Digest("11".repeat(32));
    let policy = PolicyId(POLICY.into());
    let class = AgentClass::LocalModel;
    AgentIdentity {
        schema_version: SchemaVersion("AGENT_IDENTITY-v1".into()),
        identity_id: derive_identity_id(&key, &class, &policy),
        public_key_digest: key,
        agent_class: class,
        created_at: ReplayTimestamp("2026-08-20T09:00:00Z".into()),
        governing_policy: policy,
        status: AgentIdentityStatus::Active,
    }
}

fn request(target: &str) -> CapabilityRequest {
    let mut request = CapabilityRequest {
        schema_version: "CAPABILITY_REQUEST-v1".into(),
        request_id: RequestId(String::new()),
        requester_identity: identity().identity_id,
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

fn approve(request: &CapabilityRequest, evaluated_at: &str) -> SignedEvaluation {
    authority().evaluate(
        request,
        EvaluationResult::Approved {
            scope: request.requested_scope.clone(),
            expires_at: "2026-08-20T11:00:00Z".into(),
        },
        evaluated_at,
    )
}

fn registry() -> CapabilityRegistry {
    let mut registry = CapabilityRegistry::new(POLICY, authority().verifying_key());
    registry.register_identity(identity()).unwrap();
    registry
}

fn attempt(grant_id: &GrantId, target: &str) -> ExecutionAttempt {
    let mut attempt = ExecutionAttempt {
        schema_version: "EXECUTION_ATTEMPT-v1".into(),
        attempt_id: AttemptId(String::new()),
        grant_reference: grant_id.clone(),
        executor_identity: identity().identity_id,
        operation_type: "write".into(),
        target_resource: target.into(),
        target_reference: RecordId::from_bytes([1u8; 32]),
        created_at: ATTEMPT_AT.into(),
    };
    attempt.attempt_id = derive_attempt_id(
        &attempt.grant_reference,
        &attempt.executor_identity,
        &attempt.operation_type,
        &attempt.target_resource,
        &attempt.target_reference,
        &attempt.created_at,
    );
    attempt
}

fn execute(registry: &mut CapabilityRegistry, grant_id: &GrantId, target: &str) -> bool {
    registry
        .authorize_and_consume(&attempt(grant_id, target), &FixedClock(ATTEMPT_AT.into()))
        .is_ok()
}

#[test]
fn one_evaluation_cannot_authorize_a_second_execution_with_a_new_issue_time() {
    let target = "repo/src/lib.rs";
    let request = request(target);
    let evaluation = approve(&request, "2026-08-20T09:59:00Z");
    let mut registry = registry();

    let first = registry.admit(&request, &evaluation, FIRST_ISSUE).unwrap();
    assert!(registry.admit(&request, &evaluation, SECOND_ISSUE).is_err());

    // The refused admission created no grant and left the legitimate one usable once.
    let second = derive_grant_id(&request, &evaluation, SECOND_ISSUE);
    assert_ne!(first, second);
    assert!(registry.grant(&second).is_none());
    assert!(!execute(&mut registry, &second, target));
    assert!(execute(&mut registry, &first, target));
    assert!(!execute(&mut registry, &first, target));
}

#[test]
fn readmission_at_the_same_issue_time_cannot_reactivate_a_revoked_grant() {
    let target = "repo/src/lib.rs";
    let request = request(target);
    let evaluation = approve(&request, "2026-08-20T09:59:00Z");
    let mut registry = registry();

    let grant = registry.admit(&request, &evaluation, FIRST_ISSUE).unwrap();
    registry.revoke(&grant).unwrap();
    assert!(registry.admit(&request, &evaluation, FIRST_ISSUE).is_err());
    assert_eq!(registry.grant(&grant).unwrap().status, GrantStatus::Revoked);
    assert_eq!(
        registry.authorize_and_consume(&attempt(&grant, target), &FixedClock(ATTEMPT_AT.into())),
        Err(ExecutionAuthorizationError::InactiveGrant)
    );
}

#[test]
fn rejected_admissions_do_not_use_up_the_evaluation() {
    let target = "repo/src/lib.rs";
    let request = request(target);
    let evaluation = approve(&request, "2026-08-20T09:59:00Z");

    // Unregistered requester, then an issue time outside the approved lifetime.
    let mut registry = CapabilityRegistry::new(POLICY, authority().verifying_key());
    assert_eq!(
        registry.admit(&request, &evaluation, FIRST_ISSUE),
        Err(ExecutionAuthorizationError::IdentityInactive)
    );
    registry.register_identity(identity()).unwrap();
    assert!(registry
        .admit(&request, &evaluation, "2026-08-20T11:30:00Z")
        .is_err());
    assert!(registry
        .grant(&derive_grant_id(
            &request,
            &evaluation,
            "2026-08-20T11:30:00Z"
        ))
        .is_none());

    let grant = registry.admit(&request, &evaluation, FIRST_ISSUE).unwrap();
    assert!(execute(&mut registry, &grant, target));
}

#[test]
fn distinct_legitimate_evaluations_each_admit_once() {
    let target = "repo/src/lib.rs";
    let other_target = "repo/src/main.rs";
    let other_request = request(other_target);
    let request = request(target);
    let earlier = approve(&request, "2026-08-20T09:58:00Z");
    let later = approve(&request, "2026-08-20T09:59:00Z");
    let other = approve(&other_request, "2026-08-20T09:59:00Z");
    let mut registry = registry();

    let grants = [
        registry.admit(&request, &earlier, FIRST_ISSUE).unwrap(),
        registry.admit(&request, &later, FIRST_ISSUE).unwrap(),
        registry.admit(&other_request, &other, FIRST_ISSUE).unwrap(),
    ];
    assert_ne!(grants[0], grants[1]);
    assert!(execute(&mut registry, &grants[0], target));
    assert!(execute(&mut registry, &grants[1], target));
    assert!(execute(&mut registry, &grants[2], other_target));
    for (grant, target) in grants.iter().zip([target, target, other_target]) {
        assert!(!execute(&mut registry, grant, target));
    }
}

#[test]
fn second_admission_reports_the_evaluation_as_already_admitted() {
    let request = request("repo/src/lib.rs");
    let evaluation = approve(&request, "2026-08-20T09:59:00Z");
    let mut registry = registry();
    registry.admit(&request, &evaluation, FIRST_ISSUE).unwrap();
    for issued_at in [FIRST_ISSUE, SECOND_ISSUE] {
        assert_eq!(
            registry.admit(&request, &evaluation, issued_at),
            Err(ExecutionAuthorizationError::EvaluationAlreadyAdmitted)
        );
    }
}
