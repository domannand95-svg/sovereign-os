"""Offline cross-repo contract. Only synthetic inputs and ephemeral signing keys."""
import argparse
import contextlib
import gc
import hashlib
import io
import json
import os
from pathlib import Path
import secrets
import shlex
import sqlite3
import subprocess
import sys
import tempfile
from unittest.mock import patch

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

if not __debug__:
    raise RuntimeError("Run without -O")

ap = argparse.ArgumentParser()
ap.add_argument("--workbench", type=Path, required=True)
ap.add_argument("--signer", type=Path, required=True)
ap.add_argument("--legacy", type=Path, required=True)
args = ap.parse_args()
src = args.workbench.resolve() / "src"
sys.path.insert(0, str(src))
from sovereign_workbench import adapters, cli, staging

assert Path(staging.__file__).resolve().is_relative_to(src)
run = subprocess.run
signer, legacy = [str(x.resolve()) for x in (args.signer, args.legacy)]


def encode(obj):
    return json.dumps(obj, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()


def check(binary, proposal, approved, version="v4"):
    result = run([binary], input=encode(proposal), capture_output=True, timeout=15)
    assert result.returncode == (0 if approved else 2), result.stderr
    receipt = json.loads(result.stdout)
    assert receipt["authorized"] is approved
    assert receipt["contract_version"] == "sovereign.authorization.receipt." + version
    assert receipt["proposal_sha256"] == hashlib.sha256(encode(proposal)).hexdigest()
    key.public_key().verify(bytes.fromhex(receipt["signature"]), adapters._receipt_payload(receipt))
    assert bool(receipt["grant_id"]) == approved
    return receipt


def snapshot():
    # Close cyclic SQLite connections so both snapshots compare checkpointed databases.
    gc.collect()
    return {p.relative_to(root): p.read_bytes() if p.is_file() else None
            for p in root.rglob("*")}


def refuse(name, receipt, command):
    # Deliver actual signed bytes with transport success, even for a policy denial.
    before = snapshot()
    response = subprocess.CompletedProcess([], 0, encode(receipt), b"")
    with patch.object(adapters.subprocess, "run", return_value=response) as called:
        with contextlib.redirect_stderr(io.StringIO()):
            assert cli.main(command) == 3, name
        called.assert_called_once()
    after = snapshot()
    assert after == before, (name, [str(p) for p in before.keys() | after.keys()
                                   if before.get(p, False) != after.get(p, False)])
    print("PASS", name)


with tempfile.TemporaryDirectory() as folder:
    root = Path(folder).resolve()
    stage = root / "stage"
    stage.mkdir()
    source = root / "sample space.txt"
    source.write_bytes(b"synthetic evidence\n")
    plan = staging.build_plan(source, stage)
    plan_path = root / "plan.json"
    plan_path.write_bytes(encode(plan))
    target = Path(plan["staged_path"])
    journal, ledger = root / "journal.db", root / "grants.db"
    copy = ["stage-execute", "--plan", str(plan_path), "--state-db", str(journal)]
    rollback = ["stage-rollback", plan["plan_id"], "--state-db", str(journal)]
    seed = secrets.token_bytes(32)
    key = Ed25519PrivateKey.from_private_bytes(seed)
    for name in list(os.environ):
        if name.startswith(("SKW_", "SOVEREIGN_")):
            del os.environ[name]
    os.environ.update(
        SOVEREIGN_REQUESTER_KEY_DIGEST=secrets.token_hex(32),
        SOVEREIGN_POLICY_SEED_HEX=seed.hex(),
        SOVEREIGN_ALLOWED_OPERATIONS="stage_copy,rollback_stage_copy",
        SOVEREIGN_ALLOWED_ROOT=str(stage),
        SOVEREIGN_STAGE_SOURCE=str(source),
        SOVEREIGN_STAGE_SOURCE_SHA256=plan["source_sha256"],
        SOVEREIGN_STAGE_PLAN_ID=plan["plan_id"],
        SKW_SOVEREIGN_AUTHORIZER=shlex.quote(signer),
        SKW_SOVEREIGN_VERIFYING_KEY=key.public_key().public_bytes_raw().hex(),
        SKW_GRANT_LEDGER=str(ledger))
    identity = run([signer, "--print-requester-identity"], capture_output=True,
                   check=True, timeout=15).stdout.decode().strip()
    os.environ["SKW_REQUESTER_ID"] = identity
    # Fixed nonce only for the negative relay cases. Positive CLI calls generate fresh ones.
    nonce = secrets.token_hex(32)
    proposal = dict(staging.staging_proposal(plan), requester_identity=identity,
                    authorization_nonce=nonce)
    approval = check(signer, proposal, True)
    assert not target.parent.exists()
    print("PASS real approval for absent plan directory")
    for field, value in (("target", str(stage / "other")), ("source_path", str(root / "other")),
                         ("source_sha256", "a"*64), ("report_sha256", "b"*64),
                         ("staging_root", str(root))):
        check(signer, dict(proposal, **{field: value}), False)
        print("PASS signer refused", field)
    for pin in ("SOVEREIGN_STAGE_PLAN_ID", "SOVEREIGN_STAGE_SOURCE_SHA256", "SOVEREIGN_STAGE_SOURCE"):
        with patch.dict(os.environ):
            del os.environ[pin]
            check(signer, proposal, False)
    print("PASS missing policy pins refuse")
    with patch.dict(os.environ, SOVEREIGN_ALLOWED_OPERATIONS="rollback_stage_copy"):
        denial = check(signer, proposal, False)
    with patch.object(adapters.secrets, "token_hex", return_value=nonce):
        refuse("valid signed denial", denial, copy)
        refuse("altered denial", dict(denial, authorized=True), copy)
        # The legacy binary requires an existing parent. Supply an empty synthetic one.
        target.parent.mkdir()
        old = check(legacy, proposal, True, "v3")
        refuse("genuine v3 grant", old, copy)
        target.parent.rmdir()
    with contextlib.redirect_stdout(io.StringIO()):
        assert cli.main(copy) == 0
    assert target.read_bytes() == source.read_bytes()
    assert list(target.parent.iterdir()) == [target]
    print("PASS unmodified CLI and real signer staged exact bytes")
    with patch.object(adapters.secrets, "token_hex", return_value=nonce):
        refuse("copy approval presented for rollback", approval, rollback)
        with patch.dict(os.environ, SOVEREIGN_ALLOWED_OPERATIONS="stage_copy"):
            denied = check(signer, dict(proposal, operation="rollback_stage_copy"), False)
        refuse("valid signed rollback denial", denied, rollback)
    reverse = check(signer, dict(proposal, operation="rollback_stage_copy"), True)
    with contextlib.redirect_stdout(io.StringIO()):
        assert cli.main(rollback) == 0
    assert not target.exists() and source.read_bytes() == b"synthetic evidence\n"
    with contextlib.closing(sqlite3.connect(ledger)) as db:
        rows = db.execute("SELECT receipt_json FROM consumed_grants").fetchall()
        assert len(rows) == 2
        assert {json.loads(r[0])["operation"] for r in rows} == {"stage_copy", "rollback_stage_copy"}
    print("PASS distinct rollback approval and exactly two consumed grants")
    # Recreate initial filesystem conditions. Use a new journal to ensure
    # the earlier attempt cannot mask a receipt mismatch at preflight.
    assert not target.parent.exists()
    fresh = copy[:-1] + [str(root / "fresh.db")]
    with patch.object(adapters.secrets, "token_hex", return_value=nonce):
        refuse("rollback approval presented for fresh copy", reverse, fresh)
    # Exercise the effect boundary separately, without the CLI adapter.
    with contextlib.closing(staging.connect(root / "effect.db")):
        pass
    for value in (reverse, denial, old):
        before = snapshot()
        with contextlib.closing(staging.connect(root / "effect.db")) as db:
            try:
                staging.execute(db, plan, value)
            except staging.StagingError as exc:
                assert "does not bind" in str(exc)
            else:
                raise AssertionError("Unexpected effect")
            assert db.total_changes == 0
        assert snapshot() == before
    print("PASS direct effect checks leave journal, ledger and files unchanged")
    package = dict(operation="write_review_package", target=str(stage / "pkg.json"),
                   report_sha256="c"*64, requester_identity=identity, authorization_nonce=nonce)
    with patch.dict(os.environ, SOVEREIGN_ALLOWED_OPERATIONS="write_review_package"):
        check(signer, package, True, "v3")
    print("PASS package output stays v3")
    gc.collect()
