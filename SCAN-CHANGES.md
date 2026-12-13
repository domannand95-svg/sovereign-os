# Internal candidate for 8775c02e

Review and migrate on disposable copies. Do not start against production storage.

## Ledger trust boundary

- Give the service an exclusive, stable, absolute ledger directory under an
  **independently protected parent**. Only the contents of the ledger directory
  may be supplied by a lower-trust writer. The parent, ancestors and sibling
  `<directory>.trusted-history` must be protected against modification and
  rollback. Use a single writer. This design cannot detect replacement of both
  storage and its trust anchor or rollback of the entire machine.
- The sibling contains one 32-byte BLAKE3 digest per LSN in order. Each record
  is verified before use. The count must agree with the tail. Missing history
  for a populated ledger is an error. Provision a new empty ledger for tests.
  Existing installations require independently authenticated historical records
  and a separate, reviewed migration. Never generate trust from unverified files.
- Publication and witness persistence are two filesystem operations. A crash in
  between can require operator reconciliation. Acknowledge only after both.
  Retain both files and stop on a mismatch. Do not discard proof or initialize
  from a shortened directory. The observer's Published event now follows witness
  sync. The crash test does not simulate power loss between these operations.
- Snapshot reads enforce a 64 MiB envelope and a 128 MiB aggregate payload
  budget. A candidate state must agree with replay through its LSN. This trades
  restart speed for verification. Segment reads obey the configured limit.
- This change applies to sovereign-ledger. The separate receipt-ledger prototype
  has no dependency on this code.

## Experimental harness

Provide distinct operator-controlled Ed25519 public keys in hex via
`SOVEREIGN_APPROVAL_KEY`, `SOVEREIGN_EXECUTION_KEY` and
`SOVEREIGN_PRIMARY_KEY`. Set `SOVEREIGN_REPLICA_CLUSTER` on replicas.
Missing or malformed pins fail closed. Keep private keys outside the verifier.
Never deploy test keys. This prototype uses one trusted signer per role.

Signing input is the ASCII domain, one zero byte, then compact serde_json bytes
in Rust declaration order. Clear the signature field of the object being signed.

- `approval-v1` signs the receipt with RFC 3339 issue and expiry times.
- `execution-v1` signs the tuple of request, signed receipt and admitted proposal.
- `replication-v1` signs the tuple of cluster, sequence tick and lowercase BLAKE3
  payload digest. Use StateReplicator::signed_commit for transmission. Legacy
  unsigned frames no longer commit. The handshake provides protocol information
  only. Commit authentication is independent of network session identity.

The model response cap is 4 MiB. Wire and storage frames are capped at 64 MiB,
individual nested fields and signed replication payloads at 16 MiB and mutation
counts at 65,536. Changes are staged on a cloned tree before persistence.
No live provider, operational key management, distributed failover or physical
durability qualification is included.

Beta startup limits each binary snapshot to 64 MiB, each field to 16 MiB and entry count to one million. Discovery keeps the best verified candidate. Beta compaction prunes history, so this path still requires trusted local snapshot storage. Its checksum cannot establish provenance.
