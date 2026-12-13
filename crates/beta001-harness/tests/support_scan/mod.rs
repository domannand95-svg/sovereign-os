use ed25519_dalek::{Signer, SigningKey};

pub fn sign<T: serde::Serialize>(domain: &str, value: &T) -> String {
    static INIT: std::sync::Once = std::sync::Once::new();
    let approval = SigningKey::from_bytes(&[7; 32]);
    let execution = SigningKey::from_bytes(&[8; 32]);
    INIT.call_once(|| {
        std::env::set_var(
            "SOVEREIGN_APPROVAL_KEY",
            hex::encode(approval.verifying_key().as_bytes()),
        );
        std::env::set_var(
            "SOVEREIGN_EXECUTION_KEY",
            hex::encode(execution.verifying_key().as_bytes()),
        );
    });
    let key = if domain == "approval-v1" {
        approval
    } else {
        execution
    };
    let mut bytes = domain.as_bytes().to_vec();
    bytes.push(0);
    serde_json::to_writer(&mut bytes, value).unwrap();
    hex::encode(key.sign(&bytes).to_bytes())
}

#[allow(dead_code)]
pub fn signed_frame(
    tick: u64,
    payload: &beta001_harness::storage::CommitRecordPayload,
) -> beta001_harness::network::WireFrame {
    static SETUP: std::sync::Once = std::sync::Once::new();
    let key = SigningKey::from_bytes(&[32; 32]);
    SETUP.call_once(|| {
        std::env::set_var(
            "SOVEREIGN_PRIMARY_KEY",
            hex::encode(key.verifying_key().as_bytes()),
        );
        std::env::set_var("SOVEREIGN_REPLICA_CLUSTER", "test");
    });
    beta001_harness::network::StateReplicator::signed_commit("test", &key, tick, payload)
}
