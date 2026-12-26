//! OS #8: only a signed approval, used by the caller it names, reaches execution.
use beta001_harness::approval::{ApprovalLevel, ApprovalReceipt};
use beta001_harness::service::admission::{
    AdmissionError, ExecutionAdmissionGate, ProposalAdmissionGate,
};
use beta001_harness::service_contract::{
    ApprovalReceiptId, ExecutionRequest, ProposalRequest, ProposedOperation, SchemaVersionV1,
    SessionId, Sha256Digest, UserId,
};
use ed25519_dalek::{Signer, SigningKey};
use sovereign_agent_runtime::clock::Stamp;

mod support_scan;

struct Case {
    proposals: ProposalAdmissionGate,
    gate: ExecutionAdmissionGate,
    receipt: ApprovalReceipt,
    request: ExecutionRequest,
}

impl Case {
    fn new() -> Self {
        let proposals = ProposalAdmissionGate::new();
        let user_id = UserId::new("usr_alice_001".to_string()).unwrap();
        let session_id = SessionId::new("ses_portal_123".to_string()).unwrap();
        let proposal = proposals
            .admit_proposal(&ProposalRequest {
                schema_version: SchemaVersionV1,
                user_id: user_id.clone(),
                session_id: session_id.clone(),
                intent: "Change governed state".to_string(),
                proposed_operation: ProposedOperation::RequestStateMutation,
                source_evidence_references: vec![Sha256Digest::new("e".repeat(64)).unwrap()],
                timestamp: Stamp::now(),
            })
            .unwrap();
        let receipt = ApprovalReceipt {
            receipt_id: "apr_binding_1".to_string(),
            proposal_id: proposal.proposal_id.as_str().to_string(),
            risk_context_id: proposal.risk_context.context_id.clone(),
            approver_identity: "governance_peer_1".to_string(),
            intended_caller: "agent_alpha".to_string(),
            approval_level: ApprovalLevel::Governance,
            timestamp: "2026-08-24T02:05:00Z".to_string(),
            expiration_timestamp: "2099-12-31T23:59:59Z".to_string(),
            signature: String::new(),
        };
        let request = ExecutionRequest {
            schema_version: SchemaVersionV1,
            user_id,
            session_id,
            proposal_id: proposal.proposal_id,
            approval_receipt_id: ApprovalReceiptId::new("apr_binding_1".to_string()).unwrap(),
            caller_identity: "agent_alpha".to_string(),
            signature: String::new(),
            timestamp: Stamp::now(),
        };
        let mut case = Self {
            proposals,
            gate: ExecutionAdmissionGate::new(),
            receipt,
            request,
        };
        case.approve();
        case.sign_request();
        case
    }

    fn approve(&mut self) {
        self.receipt.signature.clear();
        self.receipt.signature = support_scan::sign("approval-v1", &self.receipt);
    }

    fn sign_request(&mut self) {
        let id = self.request.proposal_id.as_str();
        let (proposal, _) = self.proposals.get_admitted(id).unwrap();
        self.request.signature.clear();
        self.request.signature =
            support_scan::sign("execution-v1", &(&self.request, &self.receipt, &proposal));
    }

    fn admit(&self) -> Result<(), AdmissionError> {
        self.gate
            .admit_execution(&self.request, &self.proposals, &self.receipt)
            .map(|_| ())
    }

    /// Refused, and the untouched approval is still unused afterwards.
    fn refused(change: impl FnOnce(&mut Self)) -> AdmissionError {
        let mut case = Self::new();
        let (receipt, request) = (case.receipt.clone(), case.request.clone());
        change(&mut case);
        let error = case.admit().unwrap_err();
        (case.receipt, case.request) = (receipt, request);
        assert_eq!(
            case.admit(),
            Ok(()),
            "a refusal must not use up the approval"
        );
        assert_eq!(case.admit(), Err(AdmissionError::ReplayDetected));
        error
    }
}

#[test]
fn an_approval_works_only_for_the_caller_it_names() {
    // Both signatures are valid here; only the names differ.
    let error = Case::refused(|case| {
        case.request.caller_identity = "agent_beta".to_string();
        case.sign_request();
    });
    assert!(matches!(error, AdmissionError::RelationalMismatch(text) if text.contains("caller")));
    let error = Case::refused(|case| {
        case.receipt.intended_caller = " ".to_string();
        case.request.caller_identity = " ".to_string();
        case.approve();
        case.sign_request();
    });
    assert!(matches!(error, AdmissionError::RelationalMismatch(text) if text.contains("caller")));
}

#[test]
fn an_approval_cannot_be_used_for_another_user() {
    let error = Case::refused(|case| {
        case.request.user_id = UserId::new("usr_mallory_1".to_string()).unwrap();
        case.sign_request();
    });
    assert!(matches!(error, AdmissionError::RelationalMismatch(text) if text.contains("user")));
}

#[test]
fn an_approval_cannot_be_used_from_another_session() {
    let error = Case::refused(|case| {
        case.request.session_id = SessionId::new("ses_portal_999".to_string()).unwrap();
        case.sign_request();
    });
    assert!(matches!(error, AdmissionError::RelationalMismatch(text) if text.contains("session")));
}

#[test]
fn text_moved_between_fields_is_a_different_proposal() {
    let id = |session: &str, intent: &str| {
        let request = ProposalRequest {
            schema_version: SchemaVersionV1,
            user_id: UserId::new("usr_alice_001".to_string()).unwrap(),
            session_id: SessionId::new(session.to_string()).unwrap(),
            intent: intent.to_string(),
            proposed_operation: ProposedOperation::RequestReview,
            source_evidence_references: vec![Sha256Digest::new("e".repeat(64)).unwrap()],
            timestamp: Stamp::parse_from_rfc3339("2026-08-24T02:05:00Z").unwrap(),
        };
        let gate = ProposalAdmissionGate::new();
        gate.admit_proposal(&request).unwrap().proposal_id
    };
    assert_ne!(
        id("ses_1", "Do not delete X"),
        id("ses_1Do not ", "delete X")
    );
}

#[test]
fn every_approval_field_is_covered_by_the_approver() {
    type Change = fn(&mut ApprovalReceipt);
    let changes: [(&str, Change); 6] = [
        ("risk", |r| r.risk_context_id.push('x')),
        ("approver", |r| r.approver_identity.push('x')),
        ("caller", |r| r.intended_caller = "agent_beta".into()),
        ("level", |r| r.approval_level = ApprovalLevel::Operator),
        ("issued", |r| r.timestamp = "2026-08-25T00:00:00Z".into()),
        ("expiry", |r| {
            r.expiration_timestamp = "2098-12-31T23:59:59Z".into()
        }),
    ];
    for (name, change) in changes {
        // The caller signs whatever it was given, so only the approver's signature can object.
        let error = Case::refused(|case| {
            change(&mut case.receipt);
            case.request.caller_identity = case.receipt.intended_caller.clone();
            case.sign_request();
        });
        assert!(
            matches!(error, AdmissionError::InvalidApproval(_)),
            "{name}: {error:?}"
        );
    }
}

#[test]
fn made_up_and_unknown_signatures_are_refused() {
    let stranger = SigningKey::from_bytes(&[99; 32]);
    let foreign = |domain: &str, value: &dyn Fn(&mut Vec<u8>)| {
        let mut message = domain.as_bytes().to_vec();
        message.push(0);
        value(&mut message);
        hex::encode(stranger.sign(&message).to_bytes())
    };
    for text in ["", "approved", "unsigned", &"ab".repeat(64)] {
        let approval = Case::refused(|case| {
            case.receipt.signature = text.to_string();
            case.sign_request();
        });
        assert!(matches!(approval, AdmissionError::InvalidApproval(_)));
        let request = Case::refused(|case| case.request.signature = text.to_string());
        assert!(matches!(request, AdmissionError::InvalidApproval(_)));
    }
    let unknown = Case::refused(|case| {
        case.receipt.signature.clear();
        let receipt = case.receipt.clone();
        case.receipt.signature = foreign("approval-v1", &|out| {
            serde_json::to_writer(out, &receipt).unwrap()
        });
        case.sign_request();
    });
    assert!(matches!(unknown, AdmissionError::InvalidApproval(_)));
}

#[test]
fn a_receipt_without_a_named_caller_is_not_readable() {
    let mut value = serde_json::to_value(Case::new().receipt).unwrap();
    assert!(serde_json::from_value::<ApprovalReceipt>(value.clone()).is_ok());
    value.as_object_mut().unwrap().remove("intended_caller");
    assert!(serde_json::from_value::<ApprovalReceipt>(value).is_err());
}
