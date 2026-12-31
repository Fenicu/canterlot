#!/usr/bin/env python3
# Синтетический сервер maintenance-rpc для изолированных тестов стенда.
import hashlib
import json
import os
import sys
import time
import uuid

ROOT = os.environ.get("FAKE_ROOT")
if not ROOT:
    sys.exit(99)
PATH = os.path.join(ROOT, "state", "maintenance-rpc.json")


def load():
    try:
        with open(PATH, encoding="utf-8") as file:
            value = json.load(file)
    except Exception:
        value = {}
    return value


def save(value):
    tmp = PATH + ".tmp"
    with open(tmp, "w", encoding="utf-8") as file:
        json.dump(value, file, separators=(",", ":"))
    os.replace(tmp, PATH)


def log(text):
    with open(os.path.join(ROOT, "state", "calls.log"), "a", encoding="utf-8") as file:
        file.write("maintenance " + text + "\n")


def scope_digest(members):
    ordered = sorted(members, key=lambda m: (uuid.UUID(m["machine_id"]).bytes, m["role"]))
    h = hashlib.sha256(b"canterlot-maintenance-scope-v1\n")
    for member in ordered:
        h.update(member["role"].encode("ascii") + b"\0")
        h.update(uuid.UUID(member["machine_id"]).bytes)
        h.update(int(member["admission_generation"]).to_bytes(8, "big", signed=True) + b"\0")
    return h.hexdigest()


def binding_for(operation, carrier_member=None):
    carrier = operation["carrier_id"]
    members = [{"machine_id": carrier, "role": "carrier", "admission_generation": 1}]
    return {
        "installation_id": operation["installation_id"],
        "operation_id": operation["operation_id"],
        "round": operation["round"],
        "coordinator_id": operation["coordinator_id"],
        "coordinator_generation": operation["coordinator_generation"],
        "carrier_id": carrier,
        "restore_generation": operation["restore_generation"],
        "members": members,
        "scope_digest": scope_digest(members),
        "target": operation["target"],
    }


def matches_binding(binding, operation):
    return (
        binding.get("installation_id") == operation["installation_id"]
        and binding.get("operation_id") == operation["operation_id"]
        and binding.get("round") == operation["round"]
        and binding.get("coordinator_id") == operation["coordinator_id"]
        and binding.get("coordinator_generation") == operation["coordinator_generation"]
        and binding.get("carrier_id") == operation["carrier_id"]
        and binding.get("restore_generation") == operation["restore_generation"]
        and binding.get("target") == operation["target"]
    )


def emit(code, reply):
    sys.stdout.write(json.dumps(reply, separators=(",", ":")) + "\n")
    sys.stdout.flush()
    sys.exit(code)


def ok(req, outcome, payload, code=0):
    emit(code, {"version": 1, "request_id": req["request_id"], "ok": True,
                "result": {"outcome": outcome, "payload": payload}})


def error(req, kind, code):
    emit(1 if kind == "refused" else 4,
         {"version": 1, "request_id": req["request_id"], "ok": False,
          "error": {"kind": kind, "code": code}})


def reset_operation(state, active):
    state["active"] = active
    save(state)


def main():
    raw = sys.stdin.buffer.read()
    try:
        req = json.loads(raw.decode("utf-8"))
    except Exception:
        sys.exit(2)
    state = load()
    command = req.get("command")
    log(command)
    if command == "status":
        payload = {
            "installation_id": state["installation_id"],
            "restore_generation": state["restore_generation"],
            "maximum_round": state.get("maximum_round", 0),
            "active": (None if not state.get("active") else {
                "binding": state["active"]["binding"],
                "phase": state["active"]["phase"],
                "attempt_id": state["active"].get("attempt_id"),
            }),
            "last_aborted": state.get("last_aborted"),
        }
        if state.get("last_reconciled") is not None:
            payload["last_reconciled"] = state["last_reconciled"]
        emit(0, {"version": 1, "request_id": req["request_id"], "ok": True,
                 "result": {"outcome": "status", "payload": payload}})
    operation = req.get("operation") or {}
    active = state.get("active")
    if command == "open":
        if active:
            if matches_binding(active["binding"], operation) and active.get("replayed_ok"):
                ok(req, "opened", {
                    "binding": active["binding"], "phase": active["phase"],
                    "attempt_id": active.get("attempt_id"), "replayed": True})
            error(req, "refused", "coordinator_round_not_newer")
        binding = binding_for(operation)
        state["maximum_round"] = max(state.get("maximum_round", 0), operation["round"])
        state["active"] = {"binding": binding, "phase": "bound", "attempt_id": None,
                           "issued_unix": None}
        save(state)
        ok(req, "opened", {"binding": binding, "phase": "bound",
                           "attempt_id": None, "replayed": False})
    if command == "reconcile_handoff":
        pin = req.get("expected_pin") or {}
        reconcile = req.get("reconcile") or {}
        outcome = reconcile.get("outcome")
        if outcome not in ("updated", "rolled_back"):
            error(req, "refused", "protocol_invalid_request")
        if outcome == "rolled_back":
            rollback = reconcile.get("rollback")
            if not isinstance(rollback, dict) or rollback.get("record_result") != "RolledBack" \
                    or rollback.get("record_phase") != "done" or not rollback.get("database_oid"):
                error(req, "refused", "protocol_invalid_request")
        if not matches_binding(pin.get("binding") or {}, operation):
            error(req, "refused", "coordinator_binding_mismatch")
        record = {
            "outcome": outcome,
            "binding": pin["binding"],
            "attempt_id": pin["attempt_id"],
            "issued_unix": pin["issued_unix"],
            "receipt": pin["receipt"],
        }
        if outcome == "rolled_back":
            record["rollback"] = reconcile["rollback"]
        existing = state.get("last_reconciled")
        if existing is not None and existing == record and active is None:
            ok(req, "reconciled", {"outcome": outcome, "released": True, "blockers": []})
        state["reconcile_count"] = state.get("reconcile_count", 0) + 1
        if state.get("reconcile_refused_times", 0) > 0:
            state["reconcile_refused_times"] -= 1
            save(state)
            error(req, "refused", state.get("reconcile_refused_code", "coordinator_reconcile_not_allowed"))
        if state.get("reconcile_uncertain_times", 0) > 0:
            state["reconcile_uncertain_times"] -= 1
            save(state)
            error(req, "uncertain", state.get("reconcile_uncertain_code", "coordinator_handoff_post_commit_invalidated"))
        if state.get("reconcile_partial_times", 0) > 0:
            state["reconcile_partial_times"] -= 1
            save(state)
            ok(req, "reconciled", {"outcome": outcome, "released": False,
                                   "blockers": ["coordinator_worker_not_quiet"]}, code=3)
        if active is None or active.get("phase") != "handoff_intent" \
                or active.get("pin") != pin:
            save(state)
            error(req, "refused", "coordinator_handoff_stale_proof")
        if state.get("reconcile_mismatch") is not None:
            record["outcome"] = state["reconcile_mismatch"]
            if record["outcome"] == "updated":
                record.pop("rollback", None)
        state["last_reconciled"] = record
        state["active"] = None
        state["reconcile_done"] = state.get("reconcile_done", 0) + 1
        save(state)
        if state.get("reconcile_lost_after_commit"):
            sys.exit(4)
        ok(req, "reconciled", {"outcome": outcome, "released": True, "blockers": []})
    if active is None:
        error(req, "refused", "coordinator_no_active_operation")
    if not matches_binding(active["binding"], operation):
        error(req, "refused", "coordinator_binding_mismatch")
    if command == "prepare_pbs_snapshot":
        if state.get("prepare_waits", 0) > 0:
            state["prepare_waits"] -= 1
            save(state)
            emit(3, {"version": 1, "request_id": req["request_id"], "ok": True,
                     "result": {"outcome": "waiting",
                                "payload": {"blockers": ["coordinator_pending_starts"]}}})
        if active["phase"] == "pbs_pending":
            ok(req, "pending", {"attempt_id": active["attempt_id"]})
        if active["phase"] != "bound":
            error(req, "refused", "coordinator_binding_mismatch")
        attempt_id = state.get("attempt_id", "00000000-0000-7000-8000-0000000000a1")
        issued = int(time.time())
        active["phase"] = "pbs_pending"
        active["attempt_id"] = attempt_id
        active["issued_unix"] = issued
        save(state)
        ok(req, "prepared", {"attempt": {
            "attempt_id": attempt_id, "binding": active["binding"], "issued_unix": issued}})
    if command == "record_pbs_receipt":
        attempt = req.get("expected_attempt") or {}
        receipt = req.get("receipt") or {}
        if (active["phase"] not in ("pbs_pending", "pbs_verified")
                or attempt.get("attempt_id") != active.get("attempt_id")
                or attempt.get("issued_unix") != active.get("issued_unix")
                or attempt.get("binding") != active["binding"]
                or receipt.get("attempt_id") != active.get("attempt_id")):
            error(req, "refused", "coordinator_receipt_rejected")
        pin = {"binding": active["binding"], "attempt_id": active["attempt_id"],
               "issued_unix": active["issued_unix"], "receipt": receipt}
        active["phase"] = "pbs_verified"
        active["receipt"] = receipt
        active["pin"] = pin
        save(state)
        ok(req, "pinned", {"pin": pin})
    if command == "verify_pbs_continuity":
        pin = req.get("expected_pin") or {}
        state["verify_count"] = state.get("verify_count", 0) + 1
        save(state)
        if state.get("verify_lost"):
            emit(4, {})
        if state.get("verify_refused"):
            error(req, "refused", state.get("verify_refused"))
        if state.get("verify_uncertain"):
            error(req, "uncertain", state.get("verify_uncertain"))
        if (active["phase"] != "pbs_verified"
                or active.get("pin") != pin):
            error(req, "refused", "coordinator_handoff_stale_proof")
        payload = {"binding": pin["binding"], "attempt_id": pin["attempt_id"]}
        if state.get("verify_mismatch"):
            payload["attempt_id"] = state.get("verify_mismatch")
        ok(req, "verified", payload)
    if command == "dispatch_handoff":
        pin = req.get("expected_pin") or {}
        state["dispatch_count"] = state.get("dispatch_count", 0) + 1
        if state.get("dispatch_refused"):
            save(state)
            error(req, "refused", state.get("dispatch_refused"))
        if state.get("dispatch_uncertain"):
            save(state)
            error(req, "uncertain", state.get("dispatch_uncertain"))
        if active["phase"] == "handoff_intent":
            save(state)
            error(req, "refused", "coordinator_handoff_intent_recorded")
        if active["phase"] != "pbs_verified" or active.get("pin") != pin:
            save(state)
            error(req, "refused", "coordinator_handoff_stale_proof")
        active["phase"] = "handoff_intent"
        save(state)
        if state.get("dispatch_lost_after_commit"):
            sys.exit(4)
        payload = {"binding": pin["binding"], "attempt_id": pin["attempt_id"]}
        if state.get("dispatch_mismatch"):
            payload["attempt_id"] = state["dispatch_mismatch"]
        ok(req, "dispatched", payload)
    if command == "abort":
        if active["phase"] == "handoff_intent":
            error(req, "refused", "coordinator_handoff_intent_recorded")
        state["last_aborted"] = active["binding"]
        state["active"] = None
        save(state)
        ok(req, "aborted", {"binding": state["last_aborted"], "released": True, "blockers": []})
    if command == "release_after_abort":
        ok(req, "release_result", {"released": True, "blockers": []})
    error(req, "refused", "protocol_unknown_command")


if __name__ == "__main__":
    main()
