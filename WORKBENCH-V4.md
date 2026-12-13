# Local staging signer candidate

Reviewed Workbench interface at 46023c8dc0de2aeae827c566a174a1d0187d4ea1. The base OS revision is f7cfbd2c6a8aad6618642811b6bbb55074d840de. Draft #271 is separate.

Only stage_copy and rollback_stage_copy use receipt v4. Allow operations individually in SOVEREIGN_ALLOWED_OPERATIONS. Treat policy configuration as trusted and separate from Workbench requests. Independently approve one exact plan at a time.

- SOVEREIGN_ALLOWED_ROOT is the absolute staging root.
- SOVEREIGN_STAGE_SOURCE is the exact absolute source path.
- SOVEREIGN_STAGE_SOURCE_SHA256 is the independently approved content digest.
- SOVEREIGN_STAGE_PLAN_ID is the independently approved plan digest, including the lineage on retries.
- Keep the existing policy ID, requester key digest, signing key and TTL settings. Protect the policy and grant ledger. Never derive the approval pins automatically from a submitted plan.

The target must be the exact root, plan ID directory and source filename. Copy requires a missing plan directory. Rollback requires an existing regular target. No links or reparse points are permitted on these paths. The signer checks metadata and policy pins. Workbench verifies the plan and actual bytes before publication. These are separate processes with no shared filesystem lock. Use private directories and trusted configuration. This does not protect against a compromised signer host.

The digest covers the original proposal bytes. The v4 domain and decision byte precede the existing length-prefixed fields. A well-formed, recognized staging request rejected by policy gets a signed false decision, no grant ID and exit 2. Malformed input, invalid identity and configuration errors can fail without a receipt. Denial must never produce an effect. Nonstaging package authorization retains v3. There is no staging fallback.

## Reproduction

Use disposable OS builds at the base and candidate revisions, saving the base executable separately. Run cargo build --offline --locked -p sovereign-agent-runtime --bin sovereign-authorize for each. Run cargo test --offline --locked -p sovereign-agent-runtime and cargo clippy --offline --locked -p sovereign-agent-runtime --bin sovereign-authorize --no-deps -- -D warnings.

With the Workbench Python environment run python -I -B scripts/check_workbench_v4.py --workbench PATH_TO_WORKBENCH --signer PATH_TO_CANDIDATE --legacy PATH_TO_BASE_BINARY. Use only trusted local binaries. The script generates an ephemeral test key and synthetic plan in a temporary directory. Positive CLI cases invoke the actual signer. Negative relay tests supply genuine receipts through a successful mock transport, including a genuine v3 grant and an additional tampered denial test. This separates verification from transport. Direct staging checks use a clean journal. Closed SQLite snapshots are compared before and after. No production key or data is needed.

## Single admission of signed evaluations

CapabilityRegistry::admit accepts each signed evaluation once, keyed by its signed evaluation digest. A second admission returns EvaluationAlreadyAdmitted whatever issue time is supplied, and leaves existing grants, revocations and consumption unchanged. An admission rejected for any other reason records nothing, so the evaluation stays usable.

This record lives in memory only. A new registry, process or restart starts empty, so it does not stop one evaluation being admitted again across processes. The signer builds a new registry for every request and does not rely on this property. For Workbench staging, one-time use across processes comes from the persistent SKW_GRANT_LEDGER, which refuses a repeated grant ID or authorization nonce. Any other caller that keeps evaluations across processes needs its own persistent admission record.

Event-log replay applies the same rule. replay refuses a second GrantAdmitted whose evaluation digest was already admitted (DuplicateEvaluation), including a replacement for a revoked grant. A log produced by a registry that admitted one evaluation twice before this rule existed no longer replays. Replay checks consistency only; it does not authenticate the grants recorded in a log.
