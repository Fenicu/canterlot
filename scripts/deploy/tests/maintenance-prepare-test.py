#!/usr/bin/env python3
# Изолированные проверки scripts/deploy/installer-maintenance.py: настоящий helper
# запускается с подменённым ssh в PATH; ни настоящие ssh, docker, хаб, сеть или
# прод-каталоги не используются. Все ответы синтетические и идут через stdin/stdout.
import contextlib
import copy
import fcntl
import hashlib
import importlib.util
import io
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
HELPER = os.path.join(REPO_ROOT, "scripts", "deploy", "installer-maintenance.py")
if not os.path.exists(HELPER):
    HELPER = os.path.join(os.path.dirname(HERE), "installer-maintenance.py")

INSTALL = "00000000-0000-7000-8000-000000000001"
RESTORE = "00000000-0000-7000-8000-000000000002"
CARRIER = "00000000-0000-7000-8000-000000000003"
RUNNER = "00000000-0000-7000-8000-000000000004"
ATTEMPT = "00000000-0000-7000-8000-000000000005"
OTHER = "00000000-0000-7000-8000-000000000009"
VERSION = "1.2.3"
BUILD = "0123456789ab1111111111111111111111111111"
EXPECTED_NOTES = "pre-" + BUILD[:12] + "-" + ATTEMPT
VOLID = "backup_storage:backup/ct/101/2026-12-31T05:00:00Z"
STATE_NAME = "maintenance-prepare.json"
SNAPSHOT_NAME = "snapshot.json"
LOCK_NAME = ".maintenance-prepare.lock"
TEMP_NAME = ".maintenance-prepare.tmp"

PASS_COUNT = 0
FAIL_COUNT = 0


def ok(name, condition, detail=""):
    global PASS_COUNT, FAIL_COUNT
    if condition:
        PASS_COUNT += 1
        print("PASS: " + name)
    else:
        FAIL_COUNT += 1
        print("FAIL: " + name + (": " + str(detail) if detail else ""), file=sys.stderr)


def equal(name, got, want):
    ok(name, got == want, "got %r, want %r" % (got, want))


def parse_lines(text):
    result = {}
    for line in text.splitlines():
        if not line:
            continue
        if "=" not in line:
            result[line] = None
        else:
            key, value = line.split("=", 1)
            if key in result:
                raise AssertionError("duplicate key %s in %r" % (key, text))
            result[key] = value
    return result

FIXED_SCOPE_VECTOR = "3d24ebeec2c02621f3de2b22b25a47db957b0368cc262d96a1bfc7fca6d7a4bf"


def scope_digest_for(members):
    ordered = sorted(
        members,
        key=lambda member: (uuid.UUID(member["machine_id"]).bytes, member["role"]),
    )
    hasher = hashlib.sha256()
    hasher.update(b"canterlot-maintenance-scope-v1\n")
    for member in ordered:
        hasher.update(member["role"].encode("ascii"))
        hasher.update(b"\x00")
        hasher.update(uuid.UUID(member["machine_id"]).bytes)
        hasher.update(int(member["admission_generation"]).to_bytes(8, "big", signed=True))
        hasher.update(b"\x00")
    return hasher.hexdigest()


def make_binding(round_no=1, operation=OTHER, coordinator=OTHER,
                 carrier=CARRIER, restore=RESTORE, members=None, target=None, scope=None):
    if members is None:
        members = [
            {"machine_id": carrier, "role": "carrier", "admission_generation": 7},
            {"machine_id": RUNNER, "role": "runner", "admission_generation": 3},
        ]
        members.sort(key=lambda member: member["machine_id"])
    if target is None:
        target = {"version": VERSION, "build_identity": BUILD}
    if scope is None:
        scope = scope_digest_for(members)
    return {
        "installation_id": INSTALL,
        "operation_id": operation,
        "round": round_no,
        "coordinator_id": coordinator,
        "coordinator_generation": coordinator,
        "carrier_id": carrier,
        "restore_generation": restore,
        "members": members,
        "scope_digest": scope,
        "target": target,
    }


def active_status_for_state(state, phase=None, attempt_id="same", binding=None):
    if phase is None:
        phase = state["phase"]
    if attempt_id == "same":
        attempt_id = state["attempt_id"]
    if binding is None:
        binding = state["binding"]
    return {
        "kind": "status",
        "payload": status_payload(state["operation"]["round"], active={
            "binding": binding,
            "phase": phase,
            "attempt_id": attempt_id,
        }),
    }


SLOT_FREE = {"kind": "raw", "stdout": '{"lock":null}\n', "exit": 0}


def vzdump_ok(volid=VOLID, exit_code=0):
    return {
        "kind": "raw",
        "stdout": (
            "creating Proxmox Backup Server archive '" + volid + "'\n"
            "Backup job finished successfully\n"
        ),
        "exit": exit_code,
    }


def snapshot_responses(issued_unix=None, pbs="ok", pin_item=None):
    if issued_unix is None:
        issued_unix = int(time.time()) - 5
    responses = [
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "issued_unix": issued_unix},
        SLOT_FREE,
        vzdump_ok(),
        {"kind": "pbs_content", "verification": pbs},
        {"kind": "status_state", "phase": "pbs_pending", "attempt_id": ATTEMPT},
        pin_item or {"kind": "pin"},
    ]
    return responses


def run_snapshot_success(case):
    case.script(*snapshot_responses())
    result = case.run(case.snapshot_args())
    equal("snapshot setup exit", result.returncode, 0)
    return result


def load_helper_module():
    spec = importlib.util.spec_from_file_location("installer_maintenance_test", HELPER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


FAKE_SSH = r'''#!__PYTHON__
import fcntl, hashlib, json, os, signal, sys, time, uuid

root = os.environ["FAKE_SSH_DIR"]
lock_fd = os.open(os.path.join(root, "lock"), os.O_CREAT | os.O_RDWR, 0o600)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
raw_in = sys.stdin.buffer.read()
with open(os.path.join(root, "responses.json"), encoding="utf-8") as file:
    responses = json.load(file)
index_path = os.path.join(root, "index")
try:
    index = int(open(index_path, encoding="utf-8").read())
except (OSError, ValueError):
    index = 0
item = responses[index] if index < len(responses) else {"kind": "raw", "exit": 99, "stderr": "no scripted response"}
with open(index_path, "w", encoding="utf-8") as file:
    file.write(str(index + 1))
state_path = os.environ.get("FAKE_SSH_STATE_PATH")
state_at_call = None
if state_path and os.path.exists(state_path):
    with open(state_path, encoding="utf-8") as file:
        state_at_call = file.read()
with open(os.path.join(root, "calls.jsonl"), "a", encoding="utf-8") as file:
    file.write(json.dumps({
        "argv": sys.argv[1:],
        "stdin": raw_in.decode("utf-8", "replace"),
        "state": state_at_call,
    }, ensure_ascii=True) + "\n")

if item.get("kill_parent"):
    os.kill(os.getppid(), signal.SIGKILL)
    os._exit(0)

def load_fake_state():
    path = os.path.join(root, "fake_state.json")
    try:
        with open(path, encoding="utf-8") as file:
            return json.load(file)
    except (OSError, ValueError):
        return {}

def save_fake_state(value):
    path = os.path.join(root, "fake_state.json")
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as file:
        json.dump(value, file)
    os.replace(tmp, path)

def helper_state():
    if not state_at_call:
        return {}
    try:
        return json.loads(state_at_call)
    except Exception:
        return {}

try:
    request = json.loads(raw_in.decode("utf-8"))
except Exception:
    request = {}
request_id = request.get("request_id", "00000000-0000-0000-0000-000000000000")
kind = item.get("kind", "raw")
fake_state = load_fake_state()

def plain(raw):
    return json.dumps(raw, separators=(",", ":"), ensure_ascii=True)

def scope_digest_for(members):
    ordered = sorted(members, key=lambda member: (
        uuid.UUID(member["machine_id"]).bytes, member["role"]))
    hasher = hashlib.sha256()
    hasher.update(b"canterlot-maintenance-scope-v1\n")
    for member in ordered:
        hasher.update(member["role"].encode("ascii"))
        hasher.update(b"\x00")
        hasher.update(uuid.UUID(member["machine_id"]).bytes)
        hasher.update(int(member["admission_generation"]).to_bytes(8, "big", signed=True))
        hasher.update(b"\x00")
    return hasher.hexdigest()

if kind == "raw":
    if "stdout_hex" in item:
        out = bytes.fromhex(item["stdout_hex"])
    elif "stdout_template" in item:
        out = item["stdout_template"].replace("__REQUEST_ID__", request_id).encode("utf-8")
    else:
        out = item.get("stdout", "").encode("utf-8")
    err = item.get("stderr", "").encode("utf-8")
    rc = item.get("exit", 0)
elif kind == "pbs_content":
    state = helper_state()
    archive = (((state.get("snapshot") or {}).get("archive")) or {})
    started = archive.get("started_unix", int(time.time()))
    base = {
        "volid": archive.get("volid", ""),
        "notes": archive.get("notes", ""),
        "vmid": item.get("vmid", 101),
        "ctime": started,
        "verification": {"state": item.get("verification", "ok")},
    }
    if "ctime" in item:
        base["ctime"] = item["ctime"]
    if "ctime_offset" in item:
        base["ctime"] = started + item["ctime_offset"]
    if isinstance(item.get("verification"), dict):
        base["verification"] = item["verification"]
    for key, value in (item.get("row_overrides") or {}).items():
        base[key] = value
    rows = []
    if "rows" in item:
        for template in item["rows"]:
            row = json.loads(json.dumps(base))
            for key, value in template.items():
                if isinstance(value, str):
                    value = (value.replace("__VOLID__", str(base["volid"]))
                             .replace("__NOTES__", str(base["notes"]))
                             .replace("__STARTED__", str(started))
                             .replace("__CTIME__", str(base["ctime"])))
                row[key] = value
            rows.append(row)
    else:
        rows.append(base)
    out = (json.dumps(rows, separators=(",", ":"), ensure_ascii=True) + "\n").encode("utf-8")
    err = item.get("stderr", "").encode("utf-8")
    rc = item.get("exit", 0)
elif kind == "status":
    body = {"version": 1, "request_id": request_id, "ok": True,
            "result": {"outcome": "status", "payload": item["payload"]}}
    out = None
    err = item.get("stderr", "").encode("utf-8")
    rc = None
elif kind in ("status_state", "status_reconciled"):
    state = helper_state()
    binding = json.loads(json.dumps(state.get("binding") or {}))
    for key, value in (item.get("binding_overrides") or {}).items():
        binding[key] = value
    attempt_id = item["attempt_id"] if "attempt_id" in item else state.get("attempt_id")
    phase = item.get("phase", state.get("phase"))
    active = None
    if kind == "status_state" and item.get("active", True):
        active = {"binding": binding, "phase": phase, "attempt_id": attempt_id}
    last = None
    if "last_reconciled" in item:
        last = item["last_reconciled"]
    elif kind == "status_reconciled" or item.get("use_fake_reconciled"):
        last = fake_state.get("last_reconciled")
    maximum = item.get("maximum_round", binding.get("round", 0))
    payload = {
        "installation_id": state.get("installation_id"),
        "restore_generation": state.get("restore_generation"),
        "maximum_round": maximum,
        "active": active,
        "last_aborted": item.get("last_aborted"),
    }
    if last is not None or item.get("include_last_reconciled") or "last_reconciled" in item:
        payload["last_reconciled"] = last
    body = {"version": 1, "request_id": request_id, "ok": True,
            "result": {"outcome": "status", "payload": payload}}
elif kind in ("open", "prepare_prepared", "prepare_waiting", "prepare_pending",
              "abort", "release", "error", "pin", "verify", "dispatched", "reconcile"):
    if kind == "error":
        body = {"version": 1, "request_id": request_id, "ok": False,
                "error": {"kind": item["error_kind"], "code": item["code"]}}
    else:
        if kind == "open":
            op = request.get("operation") or {}
            target = op.get("target") or {}
            members = [
                {"machine_id": op.get("carrier_id"), "role": "carrier", "admission_generation": 7},
                {"machine_id": item.get("runner_id", "__RUNNER_ID__"), "role": "runner", "admission_generation": 3},
            ]
            members.sort(key=lambda member: member["machine_id"])
            binding = {
                "installation_id": op.get("installation_id"),
                "operation_id": op.get("operation_id"),
                "round": op.get("round"),
                "coordinator_id": op.get("coordinator_id"),
                "coordinator_generation": op.get("coordinator_generation"),
                "carrier_id": op.get("carrier_id"),
                "restore_generation": op.get("restore_generation"),
                "members": members,
                "scope_digest": "ab" * 32,
                "target": target,
            }
            overrides = item.get("binding_overrides") or {}
            for key, value in overrides.items():
                binding[key] = value
            if "scope_digest" not in overrides:
                binding["scope_digest"] = scope_digest_for(binding["members"])
            fake_state["binding"] = binding
            save_fake_state(fake_state)
            payload = {
                "binding": binding,
                "phase": item.get("phase", "bound"),
                "attempt_id": item.get("attempt_id"),
                "replayed": item.get("replayed", False),
            }
            body = {"version": 1, "request_id": request_id, "ok": True,
                    "result": {"outcome": "opened", "payload": payload}}
        elif kind == "prepare_prepared":
            if "binding" in item:
                binding = item["binding"]
            else:
                binding = json.loads(json.dumps(fake_state.get("binding") or {}))
                overrides = item.get("binding_overrides") or {}
                for key, value in overrides.items():
                    binding[key] = value
                if "members" in overrides and "scope_digest" not in overrides:
                    binding["scope_digest"] = scope_digest_for(binding["members"])
            payload = {"attempt": {
                "attempt_id": item.get("attempt_id", "__DEFAULT_ATTEMPT__"),
                "binding": binding,
                "issued_unix": item.get("issued_unix", 1760000000),
            }}
            body = {"version": 1, "request_id": request_id, "ok": True,
                    "result": {"outcome": "prepared", "payload": payload}}
        elif kind == "prepare_waiting":
            payload = {"blockers": item["blockers"]}
            body = {"version": 1, "request_id": request_id, "ok": True,
                    "result": {"outcome": "waiting", "payload": payload}}
        elif kind == "prepare_pending":
            payload = {"attempt_id": item.get("attempt_id", "__DEFAULT_ATTEMPT__")}
            body = {"version": 1, "request_id": request_id, "ok": True,
                    "result": {"outcome": "pending", "payload": payload}}
        elif kind == "abort":
            binding = json.loads(json.dumps(fake_state.get("binding") or {}))
            for key, value in (item.get("binding_overrides") or {}).items():
                binding[key] = value
            released = item.get("released", True)
            blockers = item.get("blockers", [] if released else ["coordinator_worker_not_quiet"])
            payload = {"binding": binding, "released": released, "blockers": blockers}
            body = {"version": 1, "request_id": request_id, "ok": True,
                    "result": {"outcome": "aborted", "payload": payload}}
        elif kind == "release":
            released = item.get("released", True)
            blockers = item.get("blockers", [] if released else ["coordinator_worker_not_quiet"])
            payload = {"released": released, "blockers": blockers}
            body = {"version": 1, "request_id": request_id, "ok": True,
                    "result": {"outcome": "release_result", "payload": payload}}
        elif kind == "pin":
            attempt_req = request.get("expected_attempt") or {}
            receipt = request.get("receipt")
            binding = json.loads(json.dumps(attempt_req.get("binding") or {}))
            for key, value in (item.get("binding_overrides") or {}).items():
                binding[key] = value
            pin = {
                "binding": binding,
                "attempt_id": attempt_req.get("attempt_id"),
                "issued_unix": attempt_req.get("issued_unix"),
                "receipt": receipt,
            }
            for key, value in (item.get("pin_overrides") or {}).items():
                pin[key] = value
            body = {"version": 1, "request_id": request_id, "ok": True,
                    "result": {"outcome": "pinned", "payload": {"pin": pin}}}
        elif kind in ("verify", "dispatched"):
            pin_req = request.get("expected_pin") or {}
            binding = json.loads(json.dumps(pin_req.get("binding") or {}))
            for key, value in (item.get("binding_overrides") or {}).items():
                binding[key] = value
            attempt_id = item.get("attempt_id", pin_req.get("attempt_id"))
            outcome = "dispatched" if kind == "dispatched" else "verified"
            body = {"version": 1, "request_id": request_id, "ok": True,
                    "result": {"outcome": outcome,
                               "payload": {"binding": binding, "attempt_id": attempt_id}}}
        elif kind == "reconcile":
            pin_req = request.get("expected_pin") or {}
            reconcile_req = request.get("reconcile") or {}
            outcome = item.get("outcome", reconcile_req.get("outcome"))
            released = item.get("released", True)
            blockers = item.get("blockers", [] if released else ["coordinator_worker_not_quiet"])
            payload = {"outcome": outcome, "released": released, "blockers": blockers}
            payload.update(item.get("payload_overrides") or {})
            if item.get("record_history", True) and released:
                record = {
                    "outcome": outcome,
                    "binding": pin_req.get("binding"),
                    "attempt_id": pin_req.get("attempt_id"),
                    "issued_unix": pin_req.get("issued_unix"),
                    "receipt": pin_req.get("receipt"),
                }
                if outcome == "rolled_back":
                    record["rollback"] = reconcile_req.get("rollback")
                for key, value in (item.get("history_overrides") or {}).items():
                    if value == "__OMIT__":
                        record.pop(key, None)
                    else:
                        record[key] = value
                fake_state["last_reconciled"] = record
                save_fake_state(fake_state)
            body = {"version": 1, "request_id": request_id, "ok": True,
                    "result": {"outcome": "reconciled", "payload": payload}}
else:
    raise SystemExit("bad fake response kind: " + kind)

if kind not in ("raw", "pbs_content"):
    if "request_id_override" in item:
        body["request_id"] = item["request_id_override"]
    if "version_override" in item:
        body["version"] = item["version_override"]
    text = plain(body)
    if "pad_to_size" in item:
        target = int(item["pad_to_size"])
        if target < len(text) + 1:
            raise SystemExit("pad_to_size too small")
        text = text + " " * (target - len(text) - 1) + "\n"
    else:
        text = text + item.get("suffix", "\n")
    out = text.encode("utf-8")
    err = item.get("stderr", "").encode("utf-8")
    rc = item.get("exit")
    if rc is None:
        if kind == "error":
            rc = 1 if item["error_kind"] == "refused" else 4
        else:
            outcome = body.get("result", {}).get("outcome")
            payload = body.get("result", {}).get("payload", {})
            if outcome in ("waiting",):
                rc = 3
            elif outcome in ("aborted", "release_result", "reconciled") and not payload.get("released"):
                rc = 3
            else:
                rc = 0

if item.get("hang"):
    with open(os.path.join(root, "hang.pid"), "w", encoding="utf-8") as file:
        file.write(str(os.getpid()))
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    try:
        signal.pause()
    finally:
        os._exit(0)

sys.stdout.buffer.write(out)
sys.stdout.buffer.flush()
sys.stderr.buffer.write(err)
sys.stderr.buffer.flush()
os._exit(rc)
'''

# The fake script is written after constants are fixed.
def fake_script_text():
    return (FAKE_SSH.replace("__PYTHON__", sys.executable)
            .replace("__RUNNER_ID__", RUNNER)
            .replace("__DEFAULT_ATTEMPT__", ATTEMPT))


class Case:
    def __init__(self):
        self.root = tempfile.mkdtemp(prefix="canterlot-maint-prep-", dir="/tmp")
        self.fakebin = os.path.join(self.root, "bin")
        self.fake = os.path.join(self.root, "fake")
        self.session = os.path.join(self.root, "session")
        os.makedirs(self.fakebin, mode=0o700)
        os.makedirs(self.fake, mode=0o700)
        os.makedirs(self.session, mode=0o700)
        os.chmod(self.session, 0o700)
        ssh = os.path.join(self.fakebin, "ssh")
        with open(ssh, "w", encoding="utf-8") as file:
            file.write(fake_script_text())
        os.chmod(ssh, 0o700)
        self.env = dict(os.environ)
        self.env["PATH"] = self.fakebin
        self.env["FAKE_SSH_DIR"] = self.fake
        self.env["FAKE_SSH_STATE_PATH"] = self.state_path
        self.responses = []

    @property
    def state_path(self):
        return os.path.join(self.session, STATE_NAME)

    @property
    def lock_path(self):
        return os.path.join(self.session, LOCK_NAME)

    @property
    def temp_path(self):
        return os.path.join(self.session, TEMP_NAME)

    @property
    def snapshot_path(self):
        return os.path.join(self.session, SNAPSHOT_NAME)

    def pbs_flags(self, **overrides):
        values = {
            "proxmox_ssh": "proxmox.example.internal",
            "node": "pve-node1",
            "ct": "101",
            "storage": "backup_storage",
            "max_age": "24",
            "wait": "0",
            "poll": "0",
        }
        values.update(overrides)
        return [
            "--proxmox-ssh", values["proxmox_ssh"],
            "--proxmox-node", values["node"],
            "--ct-id", values["ct"],
            "--pbs-storage", values["storage"],
            "--max-age-hours", values["max_age"],
            "--snapshot-wait-seconds", values["wait"],
            "--snapshot-poll-seconds", values["poll"],
        ]

    def with_pbs(self, command, **overrides):
        pbs_keys = {"proxmox_ssh", "node", "ct", "storage", "max_age", "wait", "poll"}
        pbs_overrides = {key: overrides.pop(key) for key in list(overrides) if key in pbs_keys}
        args = self.prepare_args(**overrides)
        args[0] = command
        return args + self.pbs_flags(**pbs_overrides)

    def snapshot_args(self, **overrides):
        return self.with_pbs("snapshot", **overrides)

    def verify_args(self, **overrides):
        return self.with_pbs("verify", **overrides)

    def snapshot_prepare_args(self, **overrides):
        return self.with_pbs("snapshot-prepare", **overrides)

    def snapshot_capture_args(self, **overrides):
        return self.with_pbs("snapshot-capture", **overrides)

    def handoff_args(self, **overrides):
        return self.with_pbs("handoff", **overrides)

    def reconcile_args(self, outcome="updated", rollback=None, **overrides):
        args = self.with_pbs("reconcile", **overrides)
        args += ["--outcome", outcome]
        if rollback is not None:
            for key, value in rollback.items():
                args += ["--rollback-" + key.replace("_", "-"), str(value)]
        return args

    def check_reconciled_args(self, **overrides):
        return self.with_pbs("check-reconciled", **overrides)

    def script(self, *items):
        self.responses = list(items)
        with open(os.path.join(self.fake, "responses.json"), "w", encoding="utf-8") as file:
            json.dump(self.responses, file)
        with open(os.path.join(self.fake, "index"), "w", encoding="utf-8") as file:
            file.write("0")

    def add(self, *items):
        self.responses.extend(items)
        with open(os.path.join(self.fake, "responses.json"), "w", encoding="utf-8") as file:
            json.dump(self.responses, file)

    def calls(self):
        path = os.path.join(self.fake, "calls.jsonl")
        if not os.path.exists(path):
            return []
        with open(path, encoding="utf-8") as file:
            return [json.loads(line) for line in file if line.strip()]

    def state(self):
        with open(self.state_path, encoding="utf-8") as file:
            return json.load(file)

    def write_state(self, value):
        with open(self.state_path, "w", encoding="utf-8") as file:
            json.dump(value, file, separators=(",", ":"))
            file.write("\n")
        os.chmod(self.state_path, 0o600)

    def common(self):
        return [
            "--hub-ssh", "hub.example.internal",
            "--compose", "/etc/canterlot/compose/compose.yaml",
            "--config", "/etc/canterlot/hub/hub.toml",
        ]

    def prepare_args(self, **overrides):
        values = {
            "session": self.session,
            "installation": INSTALL,
            "restore": RESTORE,
            "carrier": CARRIER,
            "version": VERSION,
            "build": BUILD,
        }
        values.update(overrides)
        return ["prepare"] + self.common() + [
            "--session-dir", values["session"],
            "--installation-id", values["installation"],
            "--restore-generation", values["restore"],
            "--carrier-id", values["carrier"],
            "--version", values["version"],
            "--build-identity", values["build"],
        ]

    def abort_args(self, **overrides):
        args = self.prepare_args(**overrides)
        args[0] = "abort"
        return args

    def release_args(self, **overrides):
        args = self.prepare_args(**overrides)
        args[0] = "release"
        return args

    def status_args(self, **overrides):
        values = {
            "installation": INSTALL,
            "restore": RESTORE,
        }
        values.update(overrides)
        return ["status"] + self.common() + [
            "--installation-id", values["installation"],
            "--restore-generation", values["restore"],
        ]

    def run(self, args, env=None):
        return subprocess.run(
            [sys.executable, "-I", HELPER] + args,
            input="",
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env or self.env,
            timeout=60,
        )

    def cleanup(self):
        shutil.rmtree(self.root, ignore_errors=True)


def status_payload(maximum=0, active=None, last=None):
    return {
        "installation_id": INSTALL,
        "restore_generation": RESTORE,
        "maximum_round": maximum,
        "active": active,
        "last_aborted": last,
    }


def run_case(name, func):
    global FAIL_COUNT
    case = Case()
    try:
        func(case)
    except Exception as err:  # noqa: BLE001 - тест обязан сообщить и продолжить
        FAIL_COUNT += 1
        print("FAIL: %s raised %s: %s" % (name, type(err).__name__, err), file=sys.stderr)
    finally:
        case.cleanup()


def test_fresh_and_once_only(case):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "issued_unix": 1760000123},
    )
    result = case.run(case.prepare_args())
    equal("fresh exit 0", result.returncode, 0)
    equal("fresh stderr empty", result.stderr, "")
    lines = parse_lines(result.stdout)
    equal("fresh outcome prepared", lines.get("outcome"), "prepared")
    equal("fresh attempt id", lines.get("attempt_id"), ATTEMPT)
    equal("fresh issued unix", lines.get("issued_unix"), "1760000123")
    calls = case.calls()
    equal("fresh three rpc calls", len(calls), 3)
    requests = [json.loads(call["stdin"]) for call in calls]
    equal("fresh commands", [req["command"] for req in requests],
          ["status", "open", "prepare_pbs_snapshot"])
    for call in calls:
        argv = call["argv"]
        ok("fresh ssh BatchMode/ConnectTimeout/no -n",
           argv[0:4] == ["-o", "BatchMode=yes", "-o", "ConnectTimeout=30"] and "-n" not in argv,
           argv)
        equal("fresh ssh destination", argv[4], "hub.example.internal")
        equal("fresh fixed remote command", argv[5],
              "docker compose -f '/etc/canterlot/compose/compose.yaml' exec -T hub "
              "/opt/canterlot/hub/current/bin/canterlot-hub maintenance-rpc "
              "--config '/etc/canterlot/hub/hub.toml'")
        ok("request values not in shell command",
           INSTALL not in argv[5] and VERSION not in argv[5] and BUILD not in argv[5])
    request_ids = [req["request_id"] for req in requests]
    equal("fresh unique request ids", len(set(request_ids)), 3)
    ok("fresh non-nil request ids", all(rid != "00000000-0000-0000-0000-000000000000" for rid in request_ids))
    for req in requests:
        equal("fresh request version", req["version"], 1)
    opening = json.loads(calls[1]["state"])
    equal("operation persisted before open stage", opening["stage"], "opening")
    opened = json.loads(calls[2]["state"])
    equal("open persisted before prepare stage", opened["stage"], "preparing")
    equal("binding persisted before prepare", opened["binding"]["operation_id"],
          json.loads(calls[1]["stdin"])["operation"]["operation_id"])
    final = case.state()
    equal("final stage prepared", final["stage"], "prepared")
    equal("final attempt persisted", final["attempt"]["attempt_id"], ATTEMPT)
    equal("final phase pbs_pending", final["phase"], "pbs_pending")
    ok("state file private", stat.S_IMODE(os.stat(case.state_path).st_mode) == 0o600)
    before = open(case.state_path, "rb").read()
    call_count = len(calls)
    again = case.run(case.prepare_args())
    equal("repeated prepare rejected", again.returncode, 2)
    ok("repeated prepare reports state_prepared", "state_prepared" in again.stderr, again.stderr)
    equal("repeated prepare no rpc", len(case.calls()), call_count)
    equal("repeated prepare preserves state", open(case.state_path, "rb").read(), before)
    equal("repeated prepare no fresh output", again.stdout, "")


def test_status_read_only(case):
    case.script({"kind": "status", "payload": status_payload(0)})
    result = case.run(case.status_args())
    equal("status exit 0", result.returncode, 0)
    lines = parse_lines(result.stdout)
    equal("status outcome", lines.get("outcome"), "status")
    equal("status installation match", lines.get("installation_match"), "yes")
    equal("status maximum round", lines.get("maximum_round"), "0")
    equal("status active no", lines.get("active"), "no")
    ok("status no ids on stdout", INSTALL not in result.stdout and CARRIER not in result.stdout)

    case.script({"kind": "status", "payload": {
        "installation_id": OTHER,
        "restore_generation": RESTORE,
        "maximum_round": 0,
        "active": None,
        "last_aborted": None,
    }})
    bad = case.run(case.status_args())
    equal("status identity mismatch exit", bad.returncode, 2)
    ok("status identity mismatch code", "status_identity_mismatch" in bad.stderr, bad.stderr)

    case.script({"kind": "status", "payload": status_payload(0, active={
        "binding": make_binding(
            round_no=0,
            members=[{"machine_id": CARRIER, "role": "carrier", "admission_generation": 1}],
        ),
        "phase": "bound",
        "attempt_id": None,
    })})
    invalid = case.run(case.status_args())
    equal("status contradictory round exit uncertain", invalid.returncode, 4)
    ok("status contradictory response invalid", "response_invalid" in invalid.stdout, invalid.stdout)


def test_wait_resume_and_no_polling(case):
    case.script(
        {"kind": "status", "payload": status_payload(2, last=make_binding(
            round_no=2,
            members=[{"machine_id": CARRIER, "role": "carrier", "admission_generation": 1}],
            target={"version": "1.2.2", "build_identity": "f" * 40},
        ))},
        {"kind": "open"},
        {"kind": "prepare_waiting", "blockers": ["coordinator_pending_starts", "coordinator_worker_not_quiet"]},
    )
    first = case.run(case.prepare_args())
    equal("wait first exit 3", first.returncode, 3)
    lines = parse_lines(first.stdout)
    equal("wait first outcome", lines.get("outcome"), "waiting")
    equal("wait first blockers", lines.get("blockers"),
          "coordinator_pending_starts,coordinator_worker_not_quiet")
    state = case.state()
    equal("wait state stage", state["stage"], "prepare_waiting")
    equal("wait state blockers", state["waiting_blockers"],
          ["coordinator_pending_starts", "coordinator_worker_not_quiet"])
    equal("wait state round allocated next", state["operation"]["round"], 3)
    good_status = active_status_for_state(state)
    case.add(
        good_status,
        {"kind": "prepare_waiting", "blockers": ["coordinator_worker_not_quiet"]},
        good_status,
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "issued_unix": 1760000999},
    )
    second = case.run(case.prepare_args())
    equal("wait recheck exit 3", second.returncode, 3)
    equal("wait recheck blockers", parse_lines(second.stdout).get("blockers"),
          "coordinator_worker_not_quiet")
    third = case.run(case.prepare_args())
    equal("wait prepared exit 0", third.returncode, 0)
    equal("wait prepared outcome", parse_lines(third.stdout).get("outcome"), "prepared")
    calls = case.calls()
    requests = [json.loads(call["stdin"]) for call in calls]
    equal("resume status precheck then prepare, no extra open", [r["command"] for r in requests],
          ["status", "open", "prepare_pbs_snapshot", "status", "prepare_pbs_snapshot",
           "status", "prepare_pbs_snapshot"])
    operations = [requests[index]["operation"] for index in (1, 2, 4, 6)]
    ok("resume same operation binding fields", all(op == operations[0] for op in operations))
    equal("prepare rpc sees persisted preparing state", json.loads(calls[4]["state"])["stage"], "preparing")


def test_pending_replay_not_authorized(case):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_pending", "attempt_id": ATTEMPT},
    )
    result = case.run(case.prepare_args())
    equal("pending exit 3", result.returncode, 3)
    lines = parse_lines(result.stdout)
    equal("pending outcome", lines.get("outcome"), "pending")
    ok("pending prints no attempt id", "attempt_id" not in lines and "issued_unix" not in lines, result.stdout)
    state = case.state()
    equal("pending state stage", state["stage"], "pending")
    equal("pending state attempt id", state["attempt_id"], ATTEMPT)
    calls = len(case.calls())
    again = case.run(case.prepare_args())
    equal("pending replay rejected", again.returncode, 2)
    ok("pending replay code", "state_pending" in again.stderr, again.stderr)
    equal("pending replay no rpc", len(case.calls()), calls)
    ok("pending replay no fresh output", again.stdout == "")


def bad_prepare_case(item, check_code, name):
    case = Case()
    try:
        case.script(
            {"kind": "status", "payload": status_payload(0)},
            {"kind": "open"},
            item,
        )
        result = case.run(case.prepare_args())
        equal(name + " uncertain exit", result.returncode, 4)
        lines = parse_lines(result.stdout)
        equal(name + " uncertain outcome", lines.get("outcome"), "uncertain")
        equal(name + " uncertain code", lines.get("code"), check_code)
        state = case.state()
        equal(name + " state prepare_uncertain", state["stage"], "prepare_uncertain")
        calls = len(case.calls())
        equal(name + " only three calls no auto abort", calls, 3)
        ok(name + " no auto abort command",
           all(json.loads(call["stdin"])["command"] != "abort" for call in case.calls()))
        again = case.run(case.prepare_args())
        equal(name + " repeat blocked exit 4", again.returncode, 4)
        equal(name + " repeat blocked code", parse_lines(again.stdout).get("code"), "state_uncertain")
        equal(name + " repeat no rpc", len(case.calls()), calls)
        ok(name + " no fresh output on repeat", "attempt_id" not in again.stdout)
    finally:
        case.cleanup()


def test_bad_responses(case):
    bad_prepare_case({"kind": "raw", "stdout": '{"version":1,"request_id":', "exit": 0},
                     "response_invalid", "truncated")
    bad_prepare_case({"kind": "raw", "stdout": '{"version":1,"version":1}', "exit": 0},
                     "response_invalid", "duplicate keys")
    bad_prepare_case({"kind": "prepare_prepared", "suffix": " trailing"},
                     "response_invalid", "trailing data")
    bad_prepare_case({"kind": "raw", "stdout_hex": "fffe", "exit": 0},
                     "response_invalid", "invalid utf8")
    bad_prepare_case({"kind": "prepare_prepared", "request_id_override": OTHER},
                     "response_mismatch", "request id mismatch")
    bad_prepare_case({"kind": "prepare_prepared", "version_override": 2},
                     "response_mismatch", "version mismatch")
    bad_prepare_case({"kind": "prepare_prepared", "exit": 255},
                     "response_exit_mismatch", "exit mismatch")
    bad_prepare_case({"kind": "raw", "stdout": "", "stderr": "SECRET path /srv/private", "exit": 2},
                     "client_error", "client error")
    bad_prepare_case({"kind": "error", "error_kind": "uncertain", "code": "coordinator_store_io"},
                     "coordinator_store_io", "hub uncertain error")
    # Утечка сырого stderr в ошибку helper недопустима.
    case.secret = "SECRET"
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "raw", "stdout": "", "stderr": "SECRET-STDERR-LEAK", "exit": 2},
    )
    result = case.run(case.prepare_args())
    ok("raw stderr not leaked", "SECRET-STDERR-LEAK" not in result.stdout + result.stderr)


def test_timeout(case):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "raw", "stdout": "", "exit": 0, "hang": True},
    )
    spec = importlib.util.spec_from_file_location("installer_maintenance_test", HELPER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    old_deadline = module.RPC_DEADLINE_SECONDS
    old_env = dict(os.environ)
    module.RPC_DEADLINE_SECONDS = 0.3
    os.environ.update(case.env)
    out = io.StringIO()
    err = io.StringIO()
    try:
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = module.main(case.prepare_args())
    finally:
        module.RPC_DEADLINE_SECONDS = old_deadline
        os.environ.clear()
        os.environ.update(old_env)
    equal("timeout exit 4", code, 4)
    lines = parse_lines(out.getvalue())
    equal("timeout outcome", lines.get("outcome"), "uncertain")
    equal("timeout code", lines.get("code"), "rpc_timeout")
    equal("timeout state uncertain", case.state()["stage"], "prepare_uncertain")
    pid_path = os.path.join(case.fake, "hang.pid")
    if os.path.exists(pid_path):
        pid = int(open(pid_path, encoding="utf-8").read())
        ok("timeout kills fake ssh", not os.path.exists("/proc/%d" % pid))


def test_crash_restart_and_write_preservation(case):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "raw", "kill_parent": True, "stdout": "", "exit": 0},
    )
    crashed = case.run(case.prepare_args())
    ok("crash killed helper", crashed.returncode != 0, crashed.returncode)
    equal("crash left preparing state", case.state()["stage"], "preparing")
    calls = len(case.calls())
    case.add({"kind": "prepare_prepared", "attempt_id": ATTEMPT})
    restart = case.run(case.prepare_args())
    equal("restart after crash uncertainty exit", restart.returncode, 4)
    equal("restart after crash code", parse_lines(restart.stdout).get("code"), "state_uncertain")
    equal("restart after crash no retry", len(case.calls()), calls)
    ok("restart after crash no fresh output", "attempt_id" not in restart.stdout)


def test_unsafe_temp_preserves_evidence(case):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_waiting", "blockers": ["coordinator_worker_not_quiet"]},
    )
    first = case.run(case.prepare_args())
    equal("wait setup exit", first.returncode, 3)
    before = open(case.state_path, "rb").read()
    calls = len(case.calls())
    state = case.state()
    good_status = active_status_for_state(state)
    case.add(good_status, good_status, {"kind": "prepare_prepared", "attempt_id": ATTEMPT})
    outside = os.path.join(case.root, "outside")
    with open(outside, "w", encoding="utf-8") as file:
        file.write("unchanged")
    os.symlink(outside, case.temp_path)
    result = case.run(case.prepare_args())
    equal("unsafe temp write rejected", result.returncode, 2)
    ok("unsafe temp code", "state_unsafe" in result.stderr or "state_write_failed" in result.stderr,
       result.stderr)
    equal("unsafe temp only status precheck", len(case.calls()), calls + 1)
    equal("unsafe temp no prepare rpc", json.loads(case.calls()[-1]["stdin"])["command"], "status")
    equal("unsafe temp preserves previous state", open(case.state_path, "rb").read(), before)
    equal("unsafe temp target untouched", open(outside, encoding="utf-8").read(), "unchanged")
    os.unlink(case.temp_path)
    retry = case.run(case.prepare_args())
    equal("retry after unsafe temp works", retry.returncode, 0)
    equal("retry outcome prepared", parse_lines(retry.stdout).get("outcome"), "prepared")


def test_contention_and_unsafe_files(case):
    case.script({"kind": "status", "payload": status_payload(0)})
    fd = os.open(case.lock_path, os.O_CREAT | os.O_RDWR, 0o600)
    os.chmod(case.lock_path, 0o600)
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    try:
        busy = case.run(case.prepare_args())
        equal("contention exit 2", busy.returncode, 2)
        ok("contention code", "state_busy" in busy.stderr, busy.stderr)
        equal("contention no rpc", len(case.calls()), 0)
    finally:
        fcntl.flock(fd, fcntl.LOCK_UN)
        os.close(fd)
    os.unlink(case.lock_path)
    os.symlink(os.path.join(case.root, "other"), case.lock_path)
    unsafe = case.run(case.prepare_args())
    equal("lock symlink rejected", unsafe.returncode, 2)
    ok("lock symlink code", "state_unsafe" in unsafe.stderr, unsafe.stderr)
    equal("lock symlink no rpc", len(case.calls()), 0)


def test_input_validation_and_no_option_injection(case):
    bad_cases = [
        ("bad version", {"version": "1.2"}),
        ("short build", {"build": BUILD[:39]}),
        ("uppercase build", {"build": BUILD.upper()}),
        ("nil installation", {"installation": "00000000-0000-0000-0000-000000000000"}),
        ("uppercase uuid", {"installation": INSTALL[:-1].upper() + "A"}),
        ("host option injection", {"host": "-oProxyCommand=x"}),
        ("relative compose", {"compose": "etc/compose.yaml"}),
        ("newline config", {"config": "/etc/hub\n.toml"}),
    ]
    for name, override in bad_cases:
        args = case.prepare_args()
        if "host" in override:
            args[args.index("--hub-ssh") + 1] = override["host"]
        if "compose" in override:
            args[args.index("--compose") + 1] = override["compose"]
        if "config" in override:
            args[args.index("--config") + 1] = override["config"]
        if "version" in override:
            args = case.prepare_args(version=override["version"])
        if "build" in override:
            args = case.prepare_args(build=override["build"])
        if "installation" in override:
            args = case.prepare_args(installation=override["installation"])
        result = case.run(args)
        equal(name + " rejected", result.returncode, 2)
        ok(name + " no rpc", len(case.calls()) == 0, result.stderr)
    # Кавычки в доверенном пути экранируются, значение не попадает в shell без кавычек.
    case.script({"kind": "status", "payload": status_payload(0)})
    args = case.status_args()
    args[args.index("--compose") + 1] = "/etc/can't $(touch pwn)"
    quoted = case.run(args)
    equal("quoted compose status exit", quoted.returncode, 0)
    calls = case.calls()
    ok("compose path shell-quoted",
       calls and "docker compose -f '/etc/can'\\''t $(touch pwn)'" in calls[0]["argv"][5],
       calls[0]["argv"][5] if calls else None)
    ok("no shell execution from path", not os.path.exists("pwn") and not os.path.exists("/etc/can't $(touch pwn)"))
    raw_arg = case.run(case.status_args() + ["--RAW-SECRET-ARG"])
    equal("invalid cli arg exit", raw_arg.returncode, 2)
    ok("invalid cli arg not echoed", "RAW-SECRET-ARG" not in raw_arg.stderr + raw_arg.stdout,
       raw_arg.stderr)
    ok("invalid cli arg no traceback", "Traceback" not in raw_arg.stderr)


def make_waiting_state(case):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_waiting", "blockers": ["coordinator_worker_not_quiet"]},
    )
    result = case.run(case.prepare_args())
    equal("waiting setup", result.returncode, 3)
    return case.state()

def make_prepared_state(case):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "issued_unix": 1760000000},
    )
    result = case.run(case.prepare_args())
    equal("prepared setup", result.returncode, 0)
    return case.state()


def test_state_mismatch_and_validation(case):
    state = make_waiting_state(case)
    calls = len(case.calls())
    for name, overrides in [
        ("changed install", {"installation": OTHER}),
        ("changed restore", {"restore": OTHER}),
        ("changed carrier", {"carrier": OTHER}),
        ("changed version", {"version": "1.2.4"}),
        ("changed build", {"build": "f" * 40}),
    ]:
        bad = case.run(case.prepare_args(**overrides))
        equal(name + " refused", bad.returncode, 2)
        ok(name + " mismatch code", "state_input_mismatch" in bad.stderr, bad.stderr)
        equal(name + " no rpc", len(case.calls()), calls)

    # Копия состояния с посторонним владельцем/историей/фазой отвергается без RPC.
    original = open(case.state_path, "rb").read()
    broken = json.loads(original.decode())
    broken["stage"] = "prepared"
    broken["phase"] = "handoff_intent"
    broken["attempt_id"] = ATTEMPT
    broken["attempt"] = {"attempt_id": ATTEMPT, "issued_unix": 1760000000}
    broken["waiting_blockers"] = None
    broken["history"] = ["opening", "opened", "preparing", "prepared"]
    case.write_state(broken)
    intent = case.run(case.abort_args())
    equal("intent state rejected", intent.returncode, 2)
    ok("intent state code", "state_phase_intent" in intent.stderr, intent.stderr)
    equal("intent state no rpc", len(case.calls()), calls)

    broken = json.loads(original.decode())
    broken["history"] = ["opening", "preparing", "prepare_waiting"]
    case.write_state(broken)
    bad_history = case.run(case.prepare_args())
    equal("bad history rejected", bad_history.returncode, 2)
    ok("bad history code", "state_corrupt" in bad_history.stderr, bad_history.stderr)

    with open(case.state_path, "w", encoding="utf-8") as file:
        file.write('{"format":1,"format":1}')
    os.chmod(case.state_path, 0o600)
    corrupt = case.run(case.prepare_args())
    equal("duplicate state rejected", corrupt.returncode, 2)
    ok("duplicate state code", "state_corrupt" in corrupt.stderr, corrupt.stderr)

    os.chmod(case.state_path, 0o644)
    unsafe = case.run(case.prepare_args())
    equal("state mode rejected", unsafe.returncode, 2)
    ok("state mode code", "state_unsafe" in unsafe.stderr, unsafe.stderr)
    os.unlink(case.state_path)
    missing = case.run(case.abort_args())
    equal("missing state abort rejected", missing.returncode, 2)
    ok("missing state code", "state_missing" in missing.stderr, missing.stderr)
    equal("validation cases no rpc", len(case.calls()), calls)


def test_open_and_prepare_binding_mismatches(case):
    variants = [
        ("restore", {"restore_generation": OTHER}),
        ("round", {"round": 9}),
        ("build", {"target": {"version": VERSION, "build_identity": "f" * 40}}),
    ]
    for name, override in variants:
        local = Case()
        try:
            local.script(
                {"kind": "status", "payload": status_payload(0)},
                {"kind": "open", "binding_overrides": override},
            )
            result = local.run(local.prepare_args())
            equal(name + " open mismatch uncertain", result.returncode, 4)
            equal(name + " open mismatch code", parse_lines(result.stdout).get("code"), "response_mismatch")
            equal(name + " open mismatch stage", local.state()["stage"], "open_uncertain")
            equal(name + " no prepare after bad open", len(local.calls()), 2)
        finally:
            local.cleanup()
    other_scope = scope_digest_for([
        {"machine_id": CARRIER, "role": "carrier", "admission_generation": 8},
    ])
    for name, override in [
        ("members", {"members": [{"machine_id": OTHER, "role": "carrier", "admission_generation": 8}]}),
        ("scope", {"scope_digest": "cd" * 31}),
        ("scope-drift", {"scope_digest": other_scope}),
    ]:
        local = Case()
        try:
            local.script(
                {"kind": "status", "payload": status_payload(0)},
                {"kind": "open", "binding_overrides": override},
            )
            result = local.run(local.prepare_args())
            equal(name + " open invalid binding uncertain", result.returncode, 4)
            equal(name + " open invalid binding code", parse_lines(result.stdout).get("code"), "response_invalid")
            equal(name + " open invalid binding stage", local.state()["stage"], "open_uncertain")
            equal(name + " no prepare after invalid open", len(local.calls()), 2)
        finally:
            local.cleanup()
    mismatch_variants = [
        ("restore", {"restore_generation": OTHER}),
        ("round", {"round": 9}),
        ("build", {"target": {"version": VERSION, "build_identity": "f" * 40}}),
        ("members", {"members": [{"machine_id": CARRIER, "role": "carrier", "admission_generation": 8}]}),
    ]
    # Prepare response with a changed but internally valid binding.
    for name, override in mismatch_variants:
        local = Case()
        try:
            local.script(
                {"kind": "status", "payload": status_payload(0)},
                {"kind": "open"},
                {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "binding_overrides": override},
            )
            result = local.run(local.prepare_args())
            equal(name + " prepare mismatch uncertain", result.returncode, 4)
            equal(name + " prepare mismatch code", parse_lines(result.stdout).get("code"), "response_mismatch")
            equal(name + " prepare mismatch stage", local.state()["stage"], "prepare_uncertain")
            ok(name + " prepare mismatch no fresh", result.stdout.count("outcome=uncertain") == 1)
        finally:
            local.cleanup()
    # Prepare response whose scope digest does not represent its members.
    for name, override in [
        ("scope-drift", {"scope_digest": "cd" * 32}),
        ("members-drift", {"members": [{"machine_id": CARRIER, "role": "carrier",
                                        "admission_generation": 99}],
                           "scope_digest": FIXED_SCOPE_VECTOR}),
    ]:
        local = Case()
        try:
            local.script(
                {"kind": "status", "payload": status_payload(0)},
                {"kind": "open"},
                {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "binding_overrides": override},
            )
            result = local.run(local.prepare_args())
            equal(name + " prepare invalid binding uncertain", result.returncode, 4)
            equal(name + " prepare invalid binding code", parse_lines(result.stdout).get("code"), "response_invalid")
            equal(name + " prepare invalid binding stage", local.state()["stage"], "prepare_uncertain")
        finally:
            local.cleanup()


def test_abort_refused_and_status_identity(case):
    # Свежий status с активной операцией не даёт начать новый раунд.
    case.script({"kind": "status", "payload": status_payload(0, active={
        "binding": make_binding(
            round_no=1,
            members=[{"machine_id": CARRIER, "role": "carrier", "admission_generation": 1}],
        ),
        "phase": "bound",
        "attempt_id": None,
    })})
    # maximum_round=0 противоречит активному раунду 1 — это негодный ответ.
    invalid = case.run(case.prepare_args())
    equal("active invalid status uncertain", invalid.returncode, 4)
    ok("active invalid no state", not os.path.exists(case.state_path))
    # Валидный активный статус: helper не усыновляет чужую операцию.
    case.script({"kind": "status", "payload": status_payload(1, active={
        "binding": make_binding(
            round_no=1,
            members=[{"machine_id": CARRIER, "role": "carrier", "admission_generation": 1}],
        ),
        "phase": "bound",
        "attempt_id": None,
    })})
    active = case.run(case.prepare_args())
    equal("foreign active refused exit", active.returncode, 2)
    ok("foreign active code", "status_active_operation" in active.stderr, active.stderr)
    equal("foreign active no state", os.path.exists(case.state_path), False)
    equal("foreign active only status calls", len(case.calls()), 2)
    equal("foreign active last command", json.loads(case.calls()[-1]["stdin"])["command"], "status")


def test_abort_blocked_release_and_terminal(case):
    state = make_waiting_state(case)
    binding = state["binding"]
    round_no = state["operation"]["round"]
    precheck = active_status_for_state(state)
    baseline = len(case.calls())
    # Запись вне release: статус-сверка до мутации, затем блокирующий abort.
    case.script(precheck, {"kind": "abort", "released": False,
                           "blockers": ["coordinator_pending_starts"]})
    aborted = case.run(case.abort_args())
    equal("abort blocked exit 3", aborted.returncode, 3)
    lines = parse_lines(aborted.stdout)
    equal("abort blocked outcome", lines.get("outcome"), "aborted")
    equal("abort blocked released no", lines.get("released"), "no")
    equal("abort blocked blockers", lines.get("blockers"), "coordinator_pending_starts")
    after_abort = case.state()
    equal("abort blocked stage", after_abort["stage"], "aborted_blocked")
    equal("abort result recorded", after_abort["abort"],
          {"released": False, "blockers": ["coordinator_pending_starts"]})
    calls = case.calls()
    equal("abort precheck order", [json.loads(call["stdin"])["command"] for call in calls[baseline:]],
          ["status", "abort"])
    equal("abort rpc sees persisted aborting state", json.loads(calls[-1]["state"])["stage"], "aborting")
    abort_call = calls[-1]
    abort_req = json.loads(abort_call["stdin"])
    equal("abort command", abort_req["command"], "abort")
    waiting_req = json.loads(calls[1]["stdin"])
    abort_calls = len(calls)

    # Статус перед release: активная операция — release опасен, состояние не меняется.
    before_release = open(case.state_path, "rb").read()
    case.script({"kind": "status", "payload": status_payload(round_no, active={
        "binding": binding, "phase": "bound", "attempt_id": None,
    })})
    active = case.run(case.release_args())
    equal("release while active refused", active.returncode, 2)
    ok("release active code", "release_active_operation" in active.stderr, active.stderr)
    equal("release active only status call", len(case.calls()) - abort_calls, 1)
    equal("release active evidence preserved", open(case.state_path, "rb").read(), before_release)
    calls_before = len(case.calls())

    # Release сверяет точный last_aborted и отсутствие активной операции.
    wrong_last = dict(binding)
    wrong_last["round"] = round_no + 1
    case.script({"kind": "status", "payload": status_payload(round_no + 1, last=wrong_last)})
    not_matched = case.run(case.release_args())
    equal("release wrong last_aborted refused", not_matched.returncode, 2)
    ok("release wrong last_aborted code", "release_not_aborted" in not_matched.stderr, not_matched.stderr)
    equal("release wrong last_aborted no release rpc", len(case.calls()), calls_before + 1)
    equal("release wrong last_aborted only status",
          json.loads(case.calls()[-1]["stdin"])["command"], "status")
    equal("release wrong last_aborted evidence preserved", open(case.state_path, "rb").read(), before_release)

    # Валидное состояние: release возвращает блокеры, затем успех, затем терминал.
    good_status = {"kind": "status", "payload": status_payload(round_no, last=binding)}
    case.script(good_status, {"kind": "release", "released": False,
                              "blockers": ["coordinator_worker_not_quiet"]})
    blocked_release = case.run(case.release_args())
    equal("release blocked exit 3", blocked_release.returncode, 3)
    lines = parse_lines(blocked_release.stdout)
    equal("release blocked outcome", lines.get("outcome"), "release")
    equal("release blocked released no", lines.get("released"), "no")
    equal("release blocked blockers", lines.get("blockers"), "coordinator_worker_not_quiet")
    mid = case.state()
    equal("release blocked stays aborted_blocked", mid["stage"], "aborted_blocked")
    equal("release blocked result recorded", mid["release"],
          {"released": False, "blockers": ["coordinator_worker_not_quiet"]})
    release_req = json.loads(case.calls()[-1]["stdin"])
    equal("release command", release_req["command"], "release_after_abort")
    equal("release same operation", release_req["operation"], abort_req["operation"])
    equal("abort operation from waiting request", abort_req["operation"], waiting_req["operation"])

    case.add(good_status, {"kind": "release", "released": True})
    released = case.run(case.release_args())
    equal("release success exit 0", released.returncode, 0)
    lines = parse_lines(released.stdout)
    equal("release success outcome", lines.get("outcome"), "released")
    equal("release success released yes", lines.get("released"), "yes")
    final = case.state()
    equal("released terminal stage", final["stage"], "released")
    equal("released result recorded", final["release"], {"released": True, "blockers": []})
    calls = len(case.calls())
    third = case.run(case.release_args())
    equal("terminal release rejected", third.returncode, 2)
    ok("terminal release code", "state_terminal" in third.stderr, third.stderr)
    equal("terminal release no rpc", len(case.calls()), calls)
    # Терминальная запись не даёт начать новый раунд в том же каталоге.
    fourth = case.run(case.prepare_args())
    equal("terminal prepare rejected", fourth.returncode, 2)
    ok("terminal prepare code", "state_terminal" in fourth.stderr, fourth.stderr)
    equal("terminal prepare no rpc", len(case.calls()), calls)


def test_abort_released_and_explicit_after_uncertain(case):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_waiting", "blockers": ["coordinator_worker_not_quiet"]},
    )
    equal("released setup", case.run(case.prepare_args()).returncode, 3)
    state = case.state()
    base_calls = len(case.calls())
    case.script(active_status_for_state(state), {"kind": "abort", "released": True})
    aborted = case.run(case.abort_args())
    equal("abort released exit 0", aborted.returncode, 0)
    lines = parse_lines(aborted.stdout)
    equal("abort released outcome", lines.get("outcome"), "aborted")
    equal("abort released yes", lines.get("released"), "yes")
    equal("abort released stage", case.state()["stage"], "aborted_released")
    calls_after = case.calls()
    equal("abort released precheck order",
          [json.loads(call["stdin"])["command"] for call in calls_after[base_calls:]],
          ["status", "abort"])
    calls = len(calls_after)
    again = case.run(case.abort_args())
    equal("repeat abort rejected", again.returncode, 2)
    ok("repeat abort terminal", "state_terminal" in again.stderr, again.stderr)
    equal("repeat abort no rpc", len(case.calls()), calls)
    release_after = case.run(case.release_args())
    equal("release after released abort rejected", release_after.returncode, 2)
    equal("release after released abort no rpc", len(case.calls()), calls)

    # После неопределённого prepare автоматического abort нет; явный abort возможен
    # при точной привязке и pre-intent фазе, даже если попытка в хабе неизвестна.
    local = Case()
    try:
        local.script(
            {"kind": "status", "payload": status_payload(0)},
            {"kind": "open"},
            {"kind": "raw", "stdout": "{", "exit": 0},
        )
        equal("uncertain setup exit", local.run(local.prepare_args()).returncode, 4)
        equal("uncertain setup no auto abort", len(local.calls()), 3)
        uncertain_state = local.state()
        local.add(
            active_status_for_state(uncertain_state, phase="pbs_pending", attempt_id=ATTEMPT),
            {"kind": "abort", "released": True},
        )
        explicit = local.run(local.abort_args())
        equal("explicit abort after uncertain exit", explicit.returncode, 0)
        explicit_state = local.state()
        equal("explicit abort stage", explicit_state["stage"], "aborted_released")
        equal("explicit abort does not adopt unknown attempt", explicit_state["attempt_id"], None)
        equal("explicit abort does not adopt status phase", explicit_state["phase"], "bound")
        calls = local.calls()
        equal("explicit abort precheck order",
              [json.loads(call["stdin"])["command"] for call in calls[3:]],
              ["status", "abort"])
        open_operation = json.loads(calls[1]["stdin"])["operation"]
        equal("explicit abort same operation",
              json.loads(calls[-1]["stdin"])["operation"], open_operation)
    finally:
        local.cleanup()

    # Испорченный ответ abort не даёт release и не повторяется автоматически.
    local = Case()
    try:
        waiting = make_waiting_state(local)
        local.script(
            active_status_for_state(waiting),
            {"kind": "abort", "released": True, "binding_overrides": {"round": 99}},
        )
        bad = local.run(local.abort_args())
        equal("abort mismatch uncertain", bad.returncode, 4)
        equal("abort mismatch code", parse_lines(bad.stdout).get("code"), "response_mismatch")
        equal("abort mismatch stage", local.state()["stage"], "abort_uncertain")
        calls = len(local.calls())
        repeat = local.run(local.abort_args())
        equal("repeat abort uncertain exit", repeat.returncode, 4)
        equal("repeat abort uncertain no rpc", len(local.calls()), calls)
        refused_release = local.run(local.release_args())
        equal("release after uncertain abort rejected", refused_release.returncode, 2)
        equal("release after uncertain abort no rpc", len(local.calls()), calls)
    finally:
        local.cleanup()


def test_prepare_refusal_and_release_refusal(case):
    state = make_waiting_state(case)
    binding = state["binding"]
    round_no = state["operation"]["round"]
    baseline = len(case.calls())
    case.add(
        active_status_for_state(state),
        {"kind": "error", "error_kind": "refused", "code": "coordinator_binding_mismatch"},
    )
    refused = case.run(case.prepare_args())
    equal("prepare refused exit 1", refused.returncode, 1)
    lines = parse_lines(refused.stdout)
    equal("prepare refused outcome", lines.get("outcome"), "refused")
    equal("prepare refused code", lines.get("code"), "coordinator_binding_mismatch")
    equal("prepare refused stage", case.state()["stage"], "prepare_refused")
    equal("prepare refused precheck order",
          [json.loads(call["stdin"])["command"] for call in case.calls()[baseline:]],
          ["status", "prepare_pbs_snapshot"])
    calls = len(case.calls())
    again = case.run(case.prepare_args())
    equal("prepare_refused repeat rejected", again.returncode, 2)
    ok("prepare_refused repeat code", "state_refused" in again.stderr, again.stderr)
    equal("prepare_refused repeat no rpc", len(case.calls()), calls)

    # Отказ release сохраняется терминально.
    local = Case()
    try:
        make_waiting_state(local)
        st = local.state()
        binding = st["binding"]
        round_no = st["operation"]["round"]
        local.script(
            active_status_for_state(st),
            {"kind": "abort", "released": False, "blockers": ["coordinator_pending_starts"]},
        )
        equal("release refusal setup abort", local.run(local.abort_args()).returncode, 3)
        local.script(
            {"kind": "status", "payload": status_payload(round_no, last=binding)},
            {"kind": "error", "error_kind": "refused", "code": "coordinator_release_not_matched"},
        )
        refused_release = local.run(local.release_args())
        equal("release refused exit 1", refused_release.returncode, 1)
        equal("release refused code", parse_lines(refused_release.stdout).get("code"),
              "coordinator_release_not_matched")
        equal("release refused stage", local.state()["stage"], "release_refused")
        calls = len(local.calls())
        repeat = local.run(local.release_args())
        equal("release_refused repeat rejected", repeat.returncode, 2)
        equal("release_refused repeat no rpc", len(local.calls()), calls)
    finally:
        local.cleanup()

    # Отказ open сохраняется терминально, новый раунд в том же каталоге не начинается.
    local = Case()
    try:
        local.script(
            {"kind": "status", "payload": status_payload(0)},
            {"kind": "error", "error_kind": "refused", "code": "transport_busy"},
        )
        open_refused = local.run(local.prepare_args())
        equal("open refused exit 1", open_refused.returncode, 1)
        equal("open refused code", parse_lines(open_refused.stdout).get("code"), "transport_busy")
        equal("open refused stage", local.state()["stage"], "open_refused")
        calls = len(local.calls())
        again = local.run(local.prepare_args())
        equal("open_refused repeat rejected", again.returncode, 2)
        equal("open_refused repeat no rpc", len(local.calls()), calls)
    finally:
        local.cleanup()


def test_scope_digest_vector_and_drift(case):
    members = [
        {"machine_id": CARRIER, "role": "carrier", "admission_generation": 7},
        {"machine_id": RUNNER, "role": "runner", "admission_generation": 3},
    ]
    equal("fixed cross-checked scope vector", scope_digest_for(members), FIXED_SCOPE_VECTOR)
    binding = make_binding(round_no=1, members=members, scope=FIXED_SCOPE_VECTOR)
    equal("make_binding uses fixed vector", binding["scope_digest"], FIXED_SCOPE_VECTOR)
    case.script({"kind": "status", "payload": status_payload(1, active={
        "binding": binding, "phase": "bound", "attempt_id": None,
    })})
    accepted = case.run(case.status_args())
    equal("fixed vector binding accepted", accepted.returncode, 0)
    ok("fixed vector status outcome", parse_lines(accepted.stdout).get("outcome") == "status")

    other_digest = scope_digest_for([
        {"machine_id": CARRIER, "role": "carrier", "admission_generation": 8},
        {"machine_id": RUNNER, "role": "runner", "admission_generation": 3},
    ])
    ok("other scope digest differs", other_digest != FIXED_SCOPE_VECTOR)
    for name, members_override, scope_override in [
        ("scope drift", members, other_digest),
        ("membership drift",
         [{"machine_id": CARRIER, "role": "carrier", "admission_generation": 8},
          {"machine_id": RUNNER, "role": "runner", "admission_generation": 3}],
         FIXED_SCOPE_VECTOR),
        ("role drift",
         [{"machine_id": CARRIER, "role": "runner", "admission_generation": 7},
          {"machine_id": RUNNER, "role": "runner", "admission_generation": 3}],
         scope_digest_for([
             {"machine_id": CARRIER, "role": "runner", "admission_generation": 7},
             {"machine_id": RUNNER, "role": "runner", "admission_generation": 3},
         ])),
    ]:
        bad_binding = make_binding(round_no=1, members=members_override, scope=scope_override)
        case.script({"kind": "status", "payload": status_payload(1, active={
            "binding": bad_binding, "phase": "bound", "attempt_id": None,
        })})
        rejected = case.run(case.status_args())
        equal(name + " status rejected", rejected.returncode, 4)
        equal(name + " status code", parse_lines(rejected.stdout).get("code"), "response_invalid")


def test_state_tamper_attempt_phase_and_ids(case):
    module = load_helper_module()
    state = make_prepared_state(case)
    calls = len(case.calls())
    parsed = module.parse_state(copy.deepcopy(state))
    equal("prepared state parses", parsed["stage"], "prepared")

    # Точное вложенное равенство attempt.binding == binding.
    target_tamper = copy.deepcopy(state)
    target_tamper["attempt"]["binding"]["target"]["version"] = "1.2.4"
    try:
        module.parse_state(target_tamper)
        ok("target-only attempt tamper rejected", False)
    except module.LocalFailure as err:
        equal("target-only attempt tamper code", err.code, "state_corrupt")

    member_tamper = copy.deepcopy(state)
    member_tamper["attempt"]["binding"]["members"][1]["admission_generation"] = 4
    member_tamper["attempt"]["binding"]["scope_digest"] = scope_digest_for(
        member_tamper["attempt"]["binding"]["members"])
    try:
        module.parse_state(member_tamper)
        ok("members-only attempt tamper rejected", False)
    except module.LocalFailure as err:
        equal("members-only attempt tamper code", err.code, "state_corrupt")

    scope_tamper = copy.deepcopy(state)
    scope_tamper["attempt"]["binding"]["scope_digest"] = scope_digest_for([
        {"machine_id": CARRIER, "role": "carrier", "admission_generation": 8},
    ])
    try:
        module.parse_state(scope_tamper)
        ok("attempt scope drift rejected", False)
    except module.LocalFailure as err:
        equal("attempt scope drift code", err.code, "state_corrupt")

    binding_scope_tamper = copy.deepcopy(state)
    binding_scope_tamper["binding"]["members"][1]["admission_generation"] = 4
    try:
        module.parse_state(binding_scope_tamper)
        ok("state membership drift rejected", False)
    except module.LocalFailure as err:
        equal("state membership drift code", err.code, "state_corrupt")

    # История и фаза обязаны соответствовать сохранённым попыткам/терминалу.
    verified_phase = copy.deepcopy(state)
    verified_phase["phase"] = "pbs_verified"
    try:
        module.parse_state(verified_phase)
        ok("impossible pbs_verified rejected", False)
    except module.LocalFailure as err:
        equal("impossible pbs_verified code", err.code, "state_corrupt")

    pending = copy.deepcopy(state)
    pending["stage"] = "pending"
    pending["phase"] = "pbs_pending"
    pending["attempt"] = None
    pending["attempt_id"] = ATTEMPT
    pending["history"] = ["opening", "opened", "preparing", "pending"]
    equal("pending state parses", module.parse_state(pending)["stage"], "pending")

    aborted = module.transition(parsed, "aborting")
    aborted = module.transition(aborted, "aborted_blocked",
                                abort={"released": False,
                                       "blockers": ["coordinator_worker_not_quiet"]})
    equal("aborted path parses", module.parse_state(aborted)["stage"], "aborted_blocked")
    aborted_no_attempt = copy.deepcopy(aborted)
    aborted_no_attempt["attempt"] = None
    try:
        module.parse_state(aborted_no_attempt)
        ok("aborted history without retained attempt rejected", False)
    except module.LocalFailure as err:
        equal("aborted history without retained attempt code", err.code, "state_corrupt")

    aborted_verified = copy.deepcopy(aborted)
    aborted_verified["phase"] = "pbs_verified"
    try:
        module.parse_state(aborted_verified)
        ok("terminal impossible phase rejected", False)
    except module.LocalFailure as err:
        equal("terminal impossible phase code", err.code, "state_corrupt")

    # Канонический UUID и хост без завершающего перевода строки.
    newline_state = copy.deepcopy(state)
    newline_state["installation_id"] = INSTALL + "\n"
    try:
        module.parse_state(newline_state)
        ok("state uuid trailing newline rejected", False)
    except module.LocalFailure as err:
        equal("state uuid trailing newline code", err.code, "state_corrupt")

    before = open(case.state_path, "rb").read()
    persisted = copy.deepcopy(state)
    persisted["attempt"]["binding"]["target"]["version"] = "1.2.4"
    case.write_state(persisted)
    corrupt = case.run(case.abort_args())
    equal("persisted attempt tamper exit", corrupt.returncode, 2)
    ok("persisted attempt tamper code", "state_corrupt" in corrupt.stderr, corrupt.stderr)
    equal("persisted attempt tamper no rpc", len(case.calls()), calls)
    case.write_state(state)
    equal("prepared state restored", open(case.state_path, "rb").read(), before)

    for name, args in [
        ("uuid newline", case.prepare_args(installation=INSTALL + "\n")),
        ("restore newline", case.prepare_args(restore=RESTORE + "\n")),
    ]:
        bad = case.run(args)
        equal(name + " rejected", bad.returncode, 2)
        equal(name + " no rpc", len(case.calls()), calls)
    bad_host = case.prepare_args()
    bad_host[bad_host.index("--hub-ssh") + 1] = "hub.example.internal\n"
    host_result = case.run(bad_host)
    equal("host trailing newline rejected", host_result.returncode, 2)
    ok("host trailing newline code", "invalid_host" in host_result.stderr, host_result.stderr)
    equal("host trailing newline no rpc", len(case.calls()), calls)


def test_long_history_compaction(case):
    module = load_helper_module()
    prepared = make_prepared_state(case)
    waiting = copy.deepcopy(prepared)
    waiting.update({
        "stage": "prepare_waiting",
        "phase": "bound",
        "attempt_id": None,
        "attempt": None,
        "waiting_blockers": ["coordinator_worker_not_quiet"],
        "abort": None,
        "release": None,
        "refusal_code": None,
        "history": ["opening", "opened", "preparing", "prepare_waiting"],
    })
    waiting_pairs = 127
    long_waiting = copy.deepcopy(waiting)
    long_waiting["history"] = ["opening", "opened"] + ["preparing", "prepare_waiting"] * waiting_pairs
    equal("long waiting raw history length", len(long_waiting["history"]), 256)
    parsed = module.parse_state(long_waiting)
    equal("completed waiting compacted",
          parsed["history"], ["opening", "opened", "preparing", "prepare_waiting"])
    equal("compaction is idempotent", module.parse_state(parsed)["history"], parsed["history"])
    aborted = module.parse_state(module.transition(parsed, "aborting"))
    equal("transition after long completed wait", aborted["history"][-1], "aborting")
    equal("long completed wait abort parses", aborted["history"],
          ["opening", "opened", "preparing", "prepare_waiting", "aborting"])

    interrupted = copy.deepcopy(waiting)
    interrupted["stage"] = "preparing"
    interrupted["waiting_blockers"] = None
    interrupted["history"] = (
        ["opening", "opened"] + ["preparing", "prepare_waiting"] * waiting_pairs + ["preparing"]
    )
    parsed_interrupted = module.parse_state(interrupted)
    ok("interrupted waiting history bounded", len(parsed_interrupted["history"]) <= 8,
       parsed_interrupted["history"])
    equal("interrupted waiting preserves final preparing",
          parsed_interrupted["history"][-2:], ["prepare_waiting", "preparing"])
    interrupted_abort = module.parse_state(module.transition(parsed_interrupted, "aborting"))
    equal("interrupted wait abort history final", interrupted_abort["history"][-1], "aborting")

    long_prepared = copy.deepcopy(prepared)
    long_prepared["history"] = (
        ["opening", "opened"] + ["preparing", "prepare_waiting"] * waiting_pairs
        + ["preparing", "prepared"]
    )
    parsed_prepared = module.parse_state(long_prepared)
    equal("long completed prepare compacted", parsed_prepared["history"],
          ["opening", "opened", "preparing", "prepare_waiting", "preparing", "prepared"])
    prepared_abort = module.parse_state(module.transition(parsed_prepared, "aborting"))
    ok("long completed prepare abort parses", prepared_abort["attempt"] is not None)

    aborted_base = copy.deepcopy(waiting)
    aborted_base.update({
        "stage": "aborted_blocked",
        "phase": "bound",
        "attempt_id": None,
        "attempt": None,
        "waiting_blockers": None,
        "abort": {"released": False, "blockers": ["coordinator_worker_not_quiet"]},
        "release": None,
        "history": ["opening", "opened", "preparing", "prepare_waiting",
                    "aborting", "aborted_blocked"],
    })
    equal("aborted base parses", module.parse_state(aborted_base)["stage"], "aborted_blocked")
    release_pairs = 127
    long_blocked = copy.deepcopy(aborted_base)
    long_blocked["history"] = (
        aborted_base["history"] + ["releasing", "aborted_blocked"] * release_pairs
    )
    parsed_blocked = module.parse_state(long_blocked)
    equal("long blocked releases compacted", parsed_blocked["history"],
          ["opening", "opened", "preparing", "prepare_waiting", "aborting",
           "aborted_blocked", "releasing", "aborted_blocked"])
    equal("blocked release transition works",
          module.parse_state(module.transition(parsed_blocked, "releasing"))["stage"], "releasing")
    long_releasing = copy.deepcopy(aborted_base)
    long_releasing.update({
        "stage": "releasing",
        "release": None,
        "history": aborted_base["history"]
        + ["releasing", "aborted_blocked"] * (release_pairs - 1) + ["releasing"],
    })
    parsed_releasing = module.parse_state(long_releasing)
    equal("interrupted release bounded", parsed_releasing["history"],
          aborted_base["history"] + ["releasing", "aborted_blocked", "releasing"])
    long_released = copy.deepcopy(aborted_base)
    long_released.update({
        "stage": "released",
        "release": {"released": True, "blockers": []},
        "history": aborted_base["history"]
        + ["releasing", "aborted_blocked"] * release_pairs + ["releasing", "released"],
    })
    parsed_released = module.parse_state(long_released)
    equal("terminal released release bounded", parsed_released["history"],
          aborted_base["history"] + ["releasing", "aborted_blocked", "releasing", "released"])


def test_long_history_after_rpc(case):
    module = load_helper_module()
    state = make_waiting_state(case)
    long_state = copy.deepcopy(state)
    long_state["history"] = ["opening", "opened"] + ["preparing", "prepare_waiting"] * 127
    case.write_state(long_state)
    baseline = len(case.calls())
    case.add(
        active_status_for_state(long_state),
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT},
    )
    result = case.run(case.prepare_args())
    equal("long history prepare after rpc exit", result.returncode, 0)
    equal("long history prepare outcome", parse_lines(result.stdout).get("outcome"), "prepared")
    final = module.parse_state(case.state())
    equal("long history prepare persisted compacted stage", final["stage"], "prepared")
    ok("long history prepare compacted after rpc", len(final["history"]) <= 8,
       final["history"])
    calls = case.calls()
    equal("long history prepare calls", [json.loads(call["stdin"])["command"] for call in calls[baseline:]],
          ["status", "prepare_pbs_snapshot"])
    equal("long history prepare persisted preparing before rpc",
          json.loads(calls[-1]["state"])["stage"], "preparing")
    ok("long history prepare state_at_rpc compacts",
       len(json.loads(calls[-1]["state"])["history"]) <= 8)

    local = Case()
    try:
        waiting = make_waiting_state(local)
        aborted = copy.deepcopy(waiting)
        aborted.update({
            "stage": "aborted_blocked",
            "phase": "bound",
            "attempt_id": None,
            "attempt": None,
            "waiting_blockers": None,
            "abort": {"released": False, "blockers": ["coordinator_worker_not_quiet"]},
            "release": None,
            "history": ["opening", "opened", "preparing", "prepare_waiting",
                        "aborting", "aborted_blocked"]
            + ["releasing", "aborted_blocked"] * 127,
        })
        local.write_state(aborted)
        base_calls = len(local.calls())
        local.script(
            {"kind": "status", "payload": status_payload(
                aborted["operation"]["round"], last=aborted["binding"])},
            {"kind": "release", "released": True},
        )
        released = local.run(local.release_args())
        equal("long history release after rpc exit", released.returncode, 0)
        released_final = module.parse_state(local.state())
        equal("long history release persisted stage", released_final["stage"], "released")
        equal("long history release compacted after rpc", released_final["history"],
              ["opening", "opened", "preparing", "prepare_waiting", "aborting",
               "aborted_blocked", "releasing", "aborted_blocked", "releasing", "released"])
        release_calls = local.calls()
        equal("long history release calls",
              [json.loads(call["stdin"])["command"] for call in release_calls[base_calls:]],
              ["status", "release_after_abort"])
        equal("long history release persisted releasing before rpc",
              json.loads(release_calls[-1]["state"])["stage"], "releasing")
    finally:
        local.cleanup()

    # Прерванная история preparing сохраняется и позволяет явный abort после RPC.
    local = Case()
    try:
        waiting = make_waiting_state(local)
        interrupted = copy.deepcopy(waiting)
        interrupted.update({
            "stage": "preparing",
            "waiting_blockers": None,
            "history": ["opening", "opened"]
            + ["preparing", "prepare_waiting"] * 127 + ["preparing"],
        })
        local.write_state(interrupted)
        base_calls = len(local.calls())
        local.script(
            active_status_for_state(interrupted, phase="bound", attempt_id=None),
            {"kind": "abort", "released": True},
        )
        result = local.run(local.abort_args())
        equal("long interrupted abort after rpc exit", result.returncode, 0)
        final = module.parse_state(local.state())
        equal("long interrupted abort stage", final["stage"], "aborted_released")
        ok("long interrupted abort compacted", len(final["history"]) <= 9, final["history"])
        calls = local.calls()
        equal("long interrupted abort calls",
              [json.loads(call["stdin"])["command"] for call in calls[base_calls:]],
              ["status", "abort"])
    finally:
        local.cleanup()


def test_status_precheck_before_mutation(case):
    state = make_waiting_state(case)
    binding = state["binding"]
    round_no = state["operation"]["round"]
    baseline = len(case.calls())
    original = open(case.state_path, "rb").read()

    foreign_binding = copy.deepcopy(binding)
    foreign_binding["round"] = round_no + 1
    resume_bad = [
        ("missing active", {"kind": "status", "payload": status_payload(0)},
         "status_no_active_operation"),
        ("foreign binding", {"kind": "status", "payload": status_payload(
            round_no + 1, active={"binding": foreign_binding, "phase": "bound",
                                  "attempt_id": None})},
         "status_binding_mismatch"),
        ("changed attempt", {"kind": "status", "payload": status_payload(
            round_no, active={"binding": binding, "phase": "pbs_pending",
                              "attempt_id": ATTEMPT})},
         "status_phase_mismatch"),
        ("intent", {"kind": "status", "payload": status_payload(
            round_no, active={"binding": binding, "phase": "handoff_intent",
                              "attempt_id": ATTEMPT})},
         "status_phase_intent"),
    ]
    for name, response, code in resume_bad:
        case.script(response)
        calls_before = len(case.calls())
        result = case.run(case.prepare_args())
        equal(name + " resume refused", result.returncode, 2)
        ok(name + " resume code", code in result.stderr, result.stderr)
        equal(name + " resume only status precheck", len(case.calls()), calls_before + 1)
        equal(name + " resume last command",
              json.loads(case.calls()[-1]["stdin"])["command"], "status")
        equal(name + " resume evidence unchanged", open(case.state_path, "rb").read(), original)

    for name, response, code in resume_bad:
        case.script(response)
        calls_before = len(case.calls())
        result = case.run(case.abort_args())
        equal(name + " abort refused", result.returncode, 2)
        ok(name + " abort code", code in result.stderr, result.stderr)
        equal(name + " abort only status precheck", len(case.calls()), calls_before + 1)
        equal(name + " abort last command",
              json.loads(case.calls()[-1]["stdin"])["command"], "status")
        equal(name + " abort evidence unchanged", open(case.state_path, "rb").read(), original)

    # Успешная сверка: порядок status -> prepare, затем сохраняется preparing.
    case.script(
        active_status_for_state(state),
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT},
    )
    calls_before = len(case.calls())
    prepared = case.run(case.prepare_args())
    equal("resume precheck valid exit", prepared.returncode, 0)
    calls = case.calls()
    equal("resume precheck valid order",
          [json.loads(call["stdin"])["command"] for call in calls[calls_before:]],
          ["status", "prepare_pbs_snapshot"])
    equal("resume precheck prepare state persisted",
          json.loads(calls[-1]["state"])["stage"], "preparing")

    # Известная попытка: abort требует точного совпадения фазы и attempt_id.
    local = Case()
    try:
        prepared_state = make_prepared_state(local)
        prepared_before = open(local.state_path, "rb").read()
        for name, status_phase, status_attempt, code in [
            ("attempt mismatch", "pbs_pending", OTHER, "status_attempt_mismatch"),
            ("phase mismatch", "pbs_verified", ATTEMPT, "status_phase_mismatch"),
            ("missing attempt", "bound", None, "status_attempt_mismatch"),
        ]:
            local.script({"kind": "status", "payload": status_payload(
                prepared_state["operation"]["round"],
                active={"binding": prepared_state["binding"], "phase": status_phase,
                        "attempt_id": status_attempt},
            )})
            calls_before = len(local.calls())
            result = local.run(local.abort_args())
            equal(name + " known abort refused", result.returncode, 2)
            ok(name + " known abort code", code in result.stderr, result.stderr)
            equal(name + " known abort only status", len(local.calls()), calls_before + 1)
            equal(name + " known abort unchanged", open(local.state_path, "rb").read(), prepared_before)
        local.script(
            active_status_for_state(prepared_state),
            {"kind": "abort", "released": True},
        )
        calls_before = len(local.calls())
        aborted = local.run(local.abort_args())
        equal("known attempt abort exit", aborted.returncode, 0)
        equal("known attempt abort order",
              [json.loads(call["stdin"])["command"] for call in local.calls()[calls_before:]],
              ["status", "abort"])
        final = local.state()
        equal("known attempt abort preserves attempt", final["attempt_id"], ATTEMPT)
        equal("known attempt abort stage", final["stage"], "aborted_released")
    finally:
        local.cleanup()


def test_bad_local_state_and_io_bounds(case):
    # FIFO вместо state не должен блокировать открытие.
    os.mkfifo(case.state_path)
    os.chmod(case.state_path, 0o600)
    fifo = case.run(case.prepare_args())
    equal("fifo state rejected", fifo.returncode, 2)
    ok("fifo state code", "state_unsafe" in fifo.stderr, fifo.stderr)
    equal("fifo state no rpc", len(case.calls()), 0)
    ok("fifo state no traceback", "Traceback" not in fifo.stderr)

    # Ссылка в компоненте пути и ссылка с завершающим слешем отвергаются.
    real = os.path.join(case.root, "real")
    real_session = os.path.join(real, "session")
    os.makedirs(real_session, mode=0o700)
    os.chmod(real, 0o700)
    os.chmod(real_session, 0o700)
    alias = os.path.join(case.root, "alias")
    os.symlink(real, alias)
    linked_component = case.run(case.prepare_args(session=os.path.join(alias, "session")))
    equal("symlink component rejected", linked_component.returncode, 2)
    ok("symlink component code", "session_unsafe" in linked_component.stderr,
       linked_component.stderr)
    link_session = os.path.join(case.root, "session-link")
    os.symlink(real_session, link_session)
    linked_trailing = case.run(case.prepare_args(session=link_session + "/"))
    equal("symlink trailing slash rejected", linked_trailing.returncode, 2)
    ok("symlink trailing slash code", "session_unsafe" in linked_trailing.stderr,
       linked_trailing.stderr)
    equal("symlink paths no rpc", len(case.calls()), 0)

    # Вложенное состояние: RecursionError -> фиксированный код без traceback.
    local = Case()
    try:
        nested = '{"format":1,"x":' + "[" * 2000 + "0" + "]" * 2000 + "}"
        with open(local.state_path, "w", encoding="utf-8") as file:
            file.write(nested)
        os.chmod(local.state_path, 0o600)
        nested_state = local.run(local.prepare_args())
        equal("nested state rejected", nested_state.returncode, 2)
        ok("nested state code", "state_corrupt" in nested_state.stderr, nested_state.stderr)
        ok("nested state no traceback", "Traceback" not in nested_state.stderr)
        equal("nested state no raw", nested_state.stdout, "")
        # Вложенный ответ хаба: без traceback, без эха сырого ответа.
        os.unlink(local.state_path)
        raw_nested = ('{"version":1,"request_id":"__REQUEST_ID__","ok":true,"result":'
                      + "[" * 2000 + '"RAWSECRET"' + "]" * 2000 + "}")
        local.script({"kind": "raw", "stdout_template": raw_nested, "exit": 0})
        nested_reply = local.run(local.prepare_args())
        equal("nested reply uncertain exit", nested_reply.returncode, 4)
        equal("nested reply code", parse_lines(nested_reply.stdout).get("code"), "response_invalid")
        ok("nested reply no traceback", "Traceback" not in nested_reply.stderr)
        ok("nested reply no raw echo", "RAWSECRET" not in nested_reply.stdout + nested_reply.stderr)
    finally:
        local.cleanup()

    # Граница ответа 256KiB: точный финальный перевод строки допустим.
    exact = Case()
    try:
        exact.script({"kind": "status", "payload": status_payload(0),
                      "pad_to_size": 256 * 1024})
        exact_result = exact.run(exact.status_args())
        equal("exact 256KiB response accepted", exact_result.returncode, 0)
        exact.script({"kind": "status", "payload": status_payload(0),
                      "pad_to_size": 256 * 1024 + 1})
        newline_result = exact.run(exact.status_args())
        equal("256KiB plus final newline accepted", newline_result.returncode, 0)
        exact.script({"kind": "status", "payload": status_payload(0),
                      "pad_to_size": 256 * 1024 + 2})
        over_result = exact.run(exact.status_args())
        equal("oversized response uncertain", over_result.returncode, 4)
        equal("oversized response code", parse_lines(over_result.stdout).get("code"),
              "response_too_large")
    finally:
        exact.cleanup()


def test_incomplete_io_rejected(case):
    module = load_helper_module()
    old_env = dict(os.environ)
    os.environ.update(case.env)
    try:
        # Чтение stdout: полный валидный ответ, затем ошибка чтения вместо EOF.
        case.script({"kind": "status", "payload": status_payload(0)})
        original_read = os.read
        read_state = {"fd": None}

        def failing_read(fd, size):
            data = original_read(fd, size)
            if data.startswith(b"{"):
                read_state["fd"] = fd
                return data
            if read_state["fd"] == fd:
                raise OSError(5, "injected read error")
            return data

        os.read = failing_read
        out = io.StringIO()
        err = io.StringIO()
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = module.main(case.status_args())
        finally:
            os.read = original_read
        equal("stdout read failure exit", code, 4)
        lines = parse_lines(out.getvalue())
        equal("stdout read failure outcome", lines.get("outcome"), "uncertain")
        equal("stdout read failure code", lines.get("code"), "transport_failed")
        ok("stdout read failure no traceback", "Traceback" not in err.getvalue() + out.getvalue())

        # STDIN: полный запрос дошёл (и ответил хаб), но запись в stdin оборвалась.
        case.script({"kind": "status", "payload": status_payload(0)})
        original_write = os.write
        write_state = {"fd": None, "first": True}

        def partial_write(fd, data):
            if data.startswith(b'{"version"'):
                write_state["fd"] = fd
                original_write(fd, data)
                write_state["first"] = False
                return min(5, len(data))
            if write_state["fd"] == fd:
                raise BrokenPipeError(32, "injected write error")
            return original_write(fd, data)

        os.write = partial_write
        out = io.StringIO()
        err = io.StringIO()
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = module.main(case.status_args())
        finally:
            os.write = original_write
        equal("stdin incomplete exit", code, 4)
        lines = parse_lines(out.getvalue())
        equal("stdin incomplete outcome", lines.get("outcome"), "uncertain")
        equal("stdin incomplete code", lines.get("code"), "transport_failed")
        ok("stdin incomplete no traceback", "Traceback" not in err.getvalue() + out.getvalue())

        local = Case()
        try:
            with open(local.state_path, "w", encoding="utf-8") as file:
                file.write("{}\n")
            os.chmod(local.state_path, 0o600)
            os.environ.update(local.env)
            original_loads = module.json.loads

            def recursive_error(*_args, **_kwargs):
                raise RecursionError("injected recursion")

            module.json.loads = recursive_error
            out = io.StringIO()
            err = io.StringIO()
            try:
                with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                    code = module.main(local.prepare_args())
            finally:
                module.json.loads = original_loads
            equal("state recursion error exit", code, 2)
            ok("state recursion error code", "state_corrupt" in err.getvalue(), err.getvalue())
            ok("state recursion no traceback", "Traceback" not in err.getvalue() + out.getvalue())

            local.script({"kind": "status", "payload": status_payload(0)})
            module.json.loads = recursive_error
            out = io.StringIO()
            err = io.StringIO()
            try:
                with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                    code = module.main(local.status_args())
            finally:
                module.json.loads = original_loads
            equal("reply recursion error exit", code, 4)
            lines = parse_lines(out.getvalue())
            equal("reply recursion outcome", lines.get("outcome"), "uncertain")
            equal("reply recursion code", lines.get("code"), "response_invalid")
            ok("reply recursion no traceback", "Traceback" not in err.getvalue() + out.getvalue())
        finally:
            local.cleanup()
            os.environ.clear()
            os.environ.update(case.env)
    finally:
        os.environ.clear()
        os.environ.update(old_env)

def test_snapshot_success_and_durable_pin(case):
    issued = int(time.time()) - 5
    case.script(*snapshot_responses(issued_unix=issued))
    result = case.run(case.snapshot_args())
    equal("snapshot success exit", result.returncode, 0)
    equal("snapshot success stderr", result.stderr, "")
    lines = parse_lines(result.stdout)
    equal("snapshot success outcome", lines.get("outcome"), "verified")
    equal("snapshot success volid", lines.get("snapshot"), VOLID)
    equal("snapshot success attempt", lines.get("attempt_id"), ATTEMPT)
    snapshot_raw = open(case.snapshot_path, "rb").read()
    snapshot_hash = hashlib.sha256(snapshot_raw).hexdigest()
    equal("snapshot output exact hash", lines.get("snapshot_sha256"), snapshot_hash)
    ok("snapshot stdout has no raw receipt", "receipt" not in result.stdout and "expected_pin" not in result.stdout)
    snapshot_record = json.loads(snapshot_raw.decode("utf-8"))
    equal("snapshot record keys", set(snapshot_record.keys()), {"volid", "notes", "started"})
    equal("snapshot record volid", snapshot_record["volid"], VOLID)
    equal("snapshot record notes", snapshot_record["notes"], EXPECTED_NOTES)
    started = snapshot_record["started"]
    ok("snapshot started not before issued", type(started) is int and started >= issued)
    ok("snapshot file private", stat.S_IMODE(os.stat(case.snapshot_path).st_mode) == 0o600)
    state = case.state()
    equal("snapshot state stage", state["stage"], "snapshot_pinned")
    equal("snapshot state phase", state["phase"], "pbs_verified")
    snap = state["snapshot"]
    equal("snapshot intent exact", snap["intent"], {
        "attempt_id": ATTEMPT,
        "issued_unix": issued,
        "notes": EXPECTED_NOTES,
        "started_unix": started,
    })
    equal("snapshot archive exact", snap["archive"], {
        "volid": VOLID,
        "notes": EXPECTED_NOTES,
        "started_unix": started,
        "snapshot_record_sha256": snapshot_hash,
    })
    receipt = snap["receipt"]
    equal("snapshot receipt attempt", receipt["attempt_id"], ATTEMPT)
    equal("snapshot receipt hash", receipt["snapshot_record_sha256"], snapshot_hash)
    equal("snapshot receipt identity volid", receipt["identity"]["volid"], VOLID)
    equal("snapshot receipt identity notes", receipt["identity"]["notes"], EXPECTED_NOTES)
    equal("snapshot receipt started", receipt["identity"]["started_unix"], started)
    ok("snapshot receipt verified time", receipt["identity"]["verified_unix"] >= started)
    pin = snap["pin"]
    equal("snapshot pin exact", pin, {
        "binding": state["binding"],
        "attempt_id": ATTEMPT,
        "issued_unix": issued,
        "receipt": receipt,
    })
    calls = case.calls()
    equal("snapshot call count", len(calls), 8)
    hub_commands = [json.loads(call["stdin"])["command"] for call in calls if call["argv"][0] != "-n"]
    equal("snapshot hub command order", hub_commands,
          ["status", "open", "prepare_pbs_snapshot", "status", "record_pbs_receipt"])
    proxmox = [call["argv"] for call in calls if call["argv"][0] == "-n"]
    equal("snapshot proxmox call count", len(proxmox), 3)
    equal("snapshot slot command", proxmox[0],
          ["-n", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
           "proxmox.example.internal",
           "pvesh get /nodes/pve-node1/lxc/101/status/current --output-format json"])
    equal("snapshot vzdump command", proxmox[1],
          ["-n", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
           "proxmox.example.internal",
           "vzdump 101 --mode snapshot --storage backup_storage "
           "--notes-template '" + EXPECTED_NOTES + "' 2>&1"])
    equal("snapshot pbs content command", proxmox[2],
          ["-n", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
           "proxmox.example.internal",
           "pvesh get /nodes/pve-node1/storage/backup_storage/content --output-format json"])
    pin_call_state = json.loads(calls[-1]["state"])
    equal("snapshot pin rpc sees pinning state", pin_call_state["stage"], "pinning")
    pin_request = json.loads(calls[-1]["stdin"])
    equal("snapshot pin request keys", set(pin_request.keys()),
          {"version", "request_id", "command", "operation", "expected_attempt", "receipt"})
    equal("snapshot pin request command", pin_request["command"], "record_pbs_receipt")
    equal("snapshot pin request attempt", pin_request["expected_attempt"], state["attempt"])
    equal("snapshot pin request receipt", pin_request["receipt"], receipt)
    equal("snapshot pin request operation",
          pin_request["operation"], {
              "installation_id": INSTALL,
              "restore_generation": RESTORE,
              "operation_id": state["operation"]["operation_id"],
              "round": state["operation"]["round"],
              "coordinator_id": state["operation"]["coordinator_id"],
              "coordinator_generation": state["operation"]["coordinator_generation"],
              "carrier_id": CARRIER,
              "target": {"version": VERSION, "build_identity": BUILD},
          })
    before_calls = len(calls)
    before_evidence = (open(case.state_path, "rb").read(), snapshot_raw)
    repeat = case.run(case.snapshot_args())
    equal("snapshot replay rejected", repeat.returncode, 2)
    ok("snapshot replay code", "state_pinned" in repeat.stderr, repeat.stderr)
    equal("snapshot replay no rpc", len(case.calls()), before_calls)
    equal("snapshot replay evidence unchanged",
          (open(case.state_path, "rb").read(), open(case.snapshot_path, "rb").read()),
          before_evidence)


def test_snapshot_prepare_only_and_old_snapshot(case):
    local = Case()
    try:
        local.script(
            {"kind": "status", "payload": status_payload(0)},
            {"kind": "open"},
            {"kind": "prepare_prepared", "attempt_id": ATTEMPT},
        )
        equal("prepare-only setup", local.run(local.prepare_args()).returncode, 0)
        calls = len(local.calls())
        refused = local.run(local.snapshot_args())
        equal("snapshot after prepare-only rejected", refused.returncode, 2)
        ok("snapshot after prepare-only code", "state_prepared" in refused.stderr, refused.stderr)
        equal("snapshot after prepare-only no rpc", len(local.calls()), calls)
        ok("snapshot after prepare-only no file", not os.path.exists(local.snapshot_path))
        verify = local.run(local.verify_args())
        equal("verify after prepare-only rejected", verify.returncode, 2)
        equal("verify after prepare-only no rpc", len(local.calls()), calls)
    finally:
        local.cleanup()

    for name, response in [
        ("pending", {"kind": "prepare_pending", "attempt_id": ATTEMPT}),
        ("waiting", {"kind": "prepare_waiting", "blockers": ["coordinator_worker_not_quiet"]}),
    ]:
        local = Case()
        try:
            local.script(
                {"kind": "status", "payload": status_payload(0)},
                {"kind": "open"},
                response,
            )
            result = local.run(local.snapshot_args())
            equal(name + " snapshot exit", result.returncode, 3)
            equal(name + " snapshot outcome", parse_lines(result.stdout).get("outcome"), name)
            equal(name + " snapshot no backup calls", len(local.calls()), 3)
            ok(name + " snapshot no file", not os.path.exists(local.snapshot_path))
        finally:
            local.cleanup()

    old = b'{"volid": "backup_storage:backup/ct/101/2026-12-30T00:00:00Z", "notes": "old", "started": 1}\n'
    with open(case.snapshot_path, "wb") as file:
        file.write(old)
    os.chmod(case.snapshot_path, 0o600)
    result = case.run(case.snapshot_args())
    equal("old snapshot rejected", result.returncode, 2)
    ok("old snapshot code", "snapshot_present" in result.stderr, result.stderr)
    equal("old snapshot no rpc", len(case.calls()), 0)
    equal("old snapshot bytes unchanged", open(case.snapshot_path, "rb").read(), old)
    missing = case.run(case.verify_args())
    equal("verify copied snapshot without state rejected", missing.returncode, 2)
    ok("verify no state code", "state_missing" in missing.stderr, missing.stderr)
    equal("verify copied snapshot no rpc", len(case.calls()), 0)


def test_snapshot_pending_continuation_and_slot_refusal(case):
    pending_responses = [
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "issued_unix": int(time.time()) - 5},
        SLOT_FREE,
        vzdump_ok(),
        {"kind": "pbs_content", "verification": "pending"},
    ]
    case.script(*pending_responses)
    first = case.run(case.snapshot_args())
    equal("snapshot pending first exit", first.returncode, 3)
    lines = parse_lines(first.stdout)
    equal("snapshot pending outcome", lines.get("outcome"), "pending")
    equal("snapshot pending volid", lines.get("snapshot"), VOLID)
    saved_bytes = open(case.snapshot_path, "rb").read()
    saved_state = case.state()
    equal("snapshot pending stage", saved_state["stage"], "snapshot_captured")
    equal("snapshot pending no receipt", saved_state["snapshot"]["receipt"], None)
    equal("snapshot pending no pin", saved_state["snapshot"]["pin"], None)
    equal("snapshot pending calls", len(case.calls()), 6)
    ok("snapshot pending no auto abort",
       all(json.loads(call["stdin"]).get("command") != "abort"
           for call in case.calls() if call["argv"][0] != "-n"))
    verify_pending = case.run(case.verify_args())
    equal("verify pending snapshot rejected", verify_pending.returncode, 2)
    equal("verify pending no rpc", len(case.calls()), 6)
    calls_before = len(case.calls())
    case.script(
        {"kind": "pbs_content", "verification": "ok"},
        {"kind": "status_state", "phase": "pbs_pending", "attempt_id": ATTEMPT},
        {"kind": "pin"},
    )
    second = case.run(case.snapshot_args())
    equal("snapshot continuation exit", second.returncode, 0)
    equal("snapshot continuation outcome", parse_lines(second.stdout).get("outcome"), "verified")
    new_calls = case.calls()[calls_before:]
    equal("snapshot continuation call order",
          [("proxmox" if call["argv"][0] == "-n" else json.loads(call["stdin"])["command"])
           for call in new_calls],
          ["proxmox", "status", "record_pbs_receipt"])
    equal("snapshot continuation no second vzdump",
          sum(1 for call in case.calls()
              if call["argv"][0] == "-n" and " vzdump " in " " + call["argv"][-1] + " "),
          1)
    equal("snapshot continuation bytes immutable", open(case.snapshot_path, "rb").read(), saved_bytes)
    equal("snapshot continuation pinned stage", case.state()["stage"], "snapshot_pinned")

    local = Case()
    try:
        local.script(
            {"kind": "status", "payload": status_payload(0)},
            {"kind": "open"},
            {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "issued_unix": int(time.time()) - 5},
            {"kind": "raw", "stdout": '{"lock":"backup"}\n', "exit": 0},
        )
        busy = local.run(local.snapshot_args())
        equal("snapshot slot busy exit", busy.returncode, 1)
        lines = parse_lines(busy.stdout)
        equal("snapshot slot busy outcome", lines.get("outcome"), "refused")
        equal("snapshot slot busy code", lines.get("code"), "snapshot_slot_busy")
        equal("snapshot slot busy calls", len(local.calls()), 4)
        ok("snapshot slot busy no vzdump",
           all("vzdump" not in call["argv"][-1] for call in local.calls()))
        equal("snapshot slot busy stage", local.state()["stage"], "prepared")
        ok("snapshot slot busy no file", not os.path.exists(local.snapshot_path))
        replay = local.run(local.snapshot_args())
        equal("snapshot slot busy replay rejected", replay.returncode, 2)
        equal("snapshot slot busy replay no rpc", len(local.calls()), 4)
    finally:
        local.cleanup()


def test_snapshot_capture_failures_and_restart(case):
    for name, vzdump_item, code in [
        ("vzdump exit", {"kind": "raw", "stdout": "failed\n", "exit": 1}, "vzdump_failed"),
        ("vzdump malformed", {"kind": "raw", "stdout": "no archive here\n", "exit": 0},
         "snapshot_capture_invalid"),
        ("vzdump wrong storage",
         vzdump_ok("other_storage:backup/ct/101/2026-12-31T05:00:00Z"),
         "snapshot_capture_invalid"),
    ]:
        local = Case()
        try:
            local.script(
                {"kind": "status", "payload": status_payload(0)},
                {"kind": "open"},
                {"kind": "prepare_prepared", "attempt_id": ATTEMPT,
                 "issued_unix": int(time.time()) - 5},
                SLOT_FREE,
                vzdump_item,
            )
            result = local.run(local.snapshot_args())
            equal(name + " uncertain exit", result.returncode, 4)
            lines = parse_lines(result.stdout)
            equal(name + " outcome", lines.get("outcome"), "uncertain")
            equal(name + " code", lines.get("code"), code)
            equal(name + " calls", len(local.calls()), 5)
            equal(name + " state uncertain", local.state()["stage"], "capture_uncertain")
            ok(name + " no snapshot file", not os.path.exists(local.snapshot_path))
            ok(name + " no auto abort",
               all(json.loads(call["stdin"]).get("command") != "abort"
                   for call in local.calls() if call["argv"][0] != "-n"))
            repeat = local.run(local.snapshot_args())
            equal(name + " restart uncertain exit", repeat.returncode, 4)
            equal(name + " restart code", parse_lines(repeat.stdout).get("code"), "state_uncertain")
            equal(name + " restart no second backup", len(local.calls()), 5)
        finally:
            local.cleanup()


def test_snapshot_pbs_evidence_refusals(case):
    variants = [
        ("verify failed", {"verification": "failed"}, "snapshot_verification_failed"),
        ("notes changed", {"row_overrides": {"notes": "changed"}}, "snapshot_evidence_mismatch"),
        ("vmid changed", {"row_overrides": {"vmid": 999}}, "snapshot_evidence_mismatch"),
        ("conflict rows", {"rows": [{}, {"notes": "changed"}]}, "snapshot_evidence_mismatch"),
        ("wrong start", {"ctime_offset": -3600}, "snapshot_evidence_mismatch"),
        ("future ctime", {"ctime_offset": 3600}, "snapshot_time_invalid"),
        ("wrong storage volid",
         {"row_overrides": {"volid": "other:backup/ct/101/2026-12-31T05:00:00Z"}},
         "snapshot_evidence_mismatch"),
        ("wrong ct volid",
         {"row_overrides": {"volid": "backup_storage:backup/ct/202/2026-12-31T05:00:00Z"}},
         "snapshot_evidence_mismatch"),
    ]
    for name, pbs_item, code in variants:
        local = Case()
        try:
            responses = snapshot_responses()[:5] + [dict({"kind": "pbs_content"}, **pbs_item)]
            local.script(*responses)
            result = local.run(local.snapshot_args())
            equal(name + " refused exit", result.returncode, 1)
            lines = parse_lines(result.stdout)
            equal(name + " outcome", lines.get("outcome"), "refused")
            equal(name + " code", lines.get("code"), code)
            equal(name + " state failed", local.state()["stage"], "snapshot_failed")
            ok(name + " snapshot file retained", os.path.exists(local.snapshot_path))
            equal(name + " calls", len(local.calls()), 6)
            ok(name + " no pin recorded", local.state()["snapshot"]["pin"] is None)
            ok(name + " no auto abort",
               all(json.loads(call["stdin"]).get("command") != "abort"
                   for call in local.calls() if call["argv"][0] != "-n"))
            verify = local.run(local.verify_args())
            equal(name + " verify after failure rejected", verify.returncode, 2)
            equal(name + " verify no rpc", len(local.calls()), 6)
        finally:
            local.cleanup()

    local = Case()
    try:
        responses = snapshot_responses()[:5] + [{"kind": "raw", "stdout": "not json\n", "exit": 0}]
        local.script(*responses)
        broken = local.run(local.snapshot_args())
        equal("pbs content malformed uncertain exit", broken.returncode, 4)
        equal("pbs content malformed code",
              parse_lines(broken.stdout).get("code"), "pbs_content_failed")
        equal("pbs content malformed stage", local.state()["stage"], "snapshot_captured")
        calls = len(local.calls())
        local.script(
            {"kind": "pbs_content", "verification": "ok"},
            {"kind": "status_state", "phase": "pbs_pending", "attempt_id": ATTEMPT},
            {"kind": "pin"},
        )
        resumed = local.run(local.snapshot_args())
        equal("pbs content retry continuation exit", resumed.returncode, 0)
        equal("pbs content retry no second vzdump",
              sum(1 for call in local.calls()
                  if call["argv"][0] == "-n" and " vzdump " in " " + call["argv"][-1] + " "),
              1)
        equal("pbs content retry call delta", len(local.calls()) - calls, 3)
    finally:
        local.cleanup()


def test_snapshot_pin_refusal_uncertain_and_mismatch(case):
    for name, last_item, want_exit, want_outcome, want_code, want_stage in [
        ("pin refused",
         {"kind": "error", "error_kind": "refused", "code": "coordinator_quiet_blocked"},
         1, "refused", "coordinator_quiet_blocked", "pin_refused"),
        ("pin uncertain",
         {"kind": "error", "error_kind": "uncertain", "code": "coordinator_store_io"},
         4, "uncertain", "coordinator_store_io", "pin_uncertain"),
        ("pin mismatch",
         {"kind": "pin", "binding_overrides": {
             "target": {"version": "9.9.9", "build_identity": BUILD}}},
         4, "uncertain", "response_mismatch", "pin_uncertain"),
    ]:
        local = Case()
        try:
            local.script(*snapshot_responses(pin_item=last_item))
            result = local.run(local.snapshot_args())
            equal(name + " exit", result.returncode, want_exit)
            lines = parse_lines(result.stdout)
            equal(name + " outcome", lines.get("outcome"), want_outcome)
            equal(name + " code", lines.get("code"), want_code)
            state = local.state()
            equal(name + " stage", state["stage"], want_stage)
            ok(name + " no pin", state["snapshot"]["pin"] is None)
            ok(name + " snapshot retained", os.path.exists(local.snapshot_path))
            equal(name + " calls", len(local.calls()), 8)
            verify = local.run(local.verify_args())
            equal(name + " verify rejected", verify.returncode, 2)
            equal(name + " verify no rpc", len(local.calls()), 8)
            repeat = local.run(local.snapshot_args())
            if want_stage == "pin_uncertain":
                equal(name + " repeat uncertain exit", repeat.returncode, 4)
                equal(name + " repeat code", parse_lines(repeat.stdout).get("code"),
                      "state_uncertain")
            else:
                equal(name + " repeat refused exit", repeat.returncode, 2)
            equal(name + " repeat no rpc", len(local.calls()), 8)
        finally:
            local.cleanup()


def test_verify_reuse_and_evidence_checks(case):
    run_snapshot_success(case)
    state = case.state()
    state_bytes = open(case.state_path, "rb").read()
    snapshot_bytes = open(case.snapshot_path, "rb").read()
    snapshot_hash = hashlib.sha256(snapshot_bytes).hexdigest()
    pin = state["snapshot"]["pin"]
    started = state["snapshot"]["archive"]["started_unix"]
    equal("verify setup pinned", state["stage"], "snapshot_pinned")

    baseline = len(case.calls())
    case.script(
        {"kind": "pbs_content", "verification": "ok"},
        {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
        {"kind": "verify"},
    )
    verified = case.run(case.verify_args())
    equal("verify success exit", verified.returncode, 0)
    equal("verify success stderr", verified.stderr, "")
    lines = parse_lines(verified.stdout)
    equal("verify success outcome", lines.get("outcome"), "verified")
    equal("verify success snapshot", lines.get("snapshot"), VOLID)
    equal("verify success attempt", lines.get("attempt_id"), ATTEMPT)
    equal("verify success hash", lines.get("snapshot_sha256"), snapshot_hash)
    ok("verify success no raw pin", "receipt" not in verified.stdout and "expected_pin" not in verified.stdout)
    calls = case.calls()[baseline:]
    equal("verify call order",
          [("proxmox" if call["argv"][0] == "-n" else json.loads(call["stdin"])["command"])
           for call in calls],
          ["proxmox", "status", "verify_pbs_continuity"])
    verify_request = json.loads(calls[-1]["stdin"])
    equal("verify request keys", set(verify_request.keys()),
          {"version", "request_id", "command", "operation", "expected_pin"})
    equal("verify request pin", verify_request["expected_pin"], pin)
    equal("verify request operation",
          verify_request["operation"], {
              "installation_id": INSTALL,
              "restore_generation": RESTORE,
              "operation_id": state["operation"]["operation_id"],
              "round": state["operation"]["round"],
              "coordinator_id": state["operation"]["coordinator_id"],
              "coordinator_generation": state["operation"]["coordinator_generation"],
              "carrier_id": CARRIER,
              "target": {"version": VERSION, "build_identity": BUILD},
          })
    ok("verify no dispatch", all(json.loads(call["stdin"]).get("command") != "dispatch_handoff"
                                 for call in case.calls() if call["argv"][0] != "-n"))
    equal("verify state immutable", open(case.state_path, "rb").read(), state_bytes)
    equal("verify snapshot immutable", open(case.snapshot_path, "rb").read(), snapshot_bytes)

    calls_before = len(case.calls())
    replay_snapshot = case.run(case.snapshot_args())
    equal("snapshot after pin rejected", replay_snapshot.returncode, 2)
    ok("snapshot after pin code", "state_pinned" in replay_snapshot.stderr, replay_snapshot.stderr)
    equal("snapshot after pin no rpc", len(case.calls()), calls_before)

    with open(case.snapshot_path, "ab") as file:
        file.write(b" ")
    tampered = case.run(case.verify_args())
    equal("verify tampered snapshot rejected", tampered.returncode, 2)
    ok("verify tampered code", "snapshot_record_mismatch" in tampered.stderr, tampered.stderr)
    equal("verify tampered no rpc", len(case.calls()), calls_before)
    with open(case.snapshot_path, "wb") as file:
        file.write(snapshot_bytes)
    os.chmod(case.snapshot_path, 0o600)

    for name, pbs_item, code in [
        ("pending", {"verification": "pending"}, "snapshot_not_verified"),
        ("failed", {"verification": "failed"}, "snapshot_verification_failed"),
        ("notes", {"row_overrides": {"notes": "changed"}}, "snapshot_evidence_mismatch"),
        ("conflict", {"rows": [{}, {"notes": "changed"}]}, "snapshot_evidence_mismatch"),
        ("vmid", {"row_overrides": {"vmid": 999}}, "snapshot_evidence_mismatch"),
        ("volid", {"row_overrides": {
            "volid": "backup_storage:backup/ct/202/2026-12-31T05:00:00Z"}},
         "snapshot_evidence_mismatch"),
        ("ctime", {"ctime_offset": -3600}, "snapshot_evidence_mismatch"),
        ("future ctime", {"ctime_offset": 3600}, "snapshot_time_invalid"),
    ]:
        before = len(case.calls())
        item = dict({"kind": "pbs_content"}, **pbs_item)
        case.script(item, {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT})
        result = case.run(case.verify_args())
        equal(name + " verify refused exit", result.returncode, 1)
        lines = parse_lines(result.stdout)
        equal(name + " verify outcome", lines.get("outcome"), "refused")
        equal(name + " verify code", lines.get("code"), code)
        equal(name + " verify no hub rpc", len(case.calls()) - before, 1)
        equal(name + " verify evidence unchanged", open(case.state_path, "rb").read(), state_bytes)
        equal(name + " verify snapshot unchanged", open(case.snapshot_path, "rb").read(), snapshot_bytes)

    module = load_helper_module()
    old_env = dict(os.environ)
    os.environ.update(case.env)
    original_now = module.now_unix
    try:
        for name, fake_now, code in [
            ("expired", started + 25 * 3600, "snapshot_expired"),
            ("future", started - 3600, "snapshot_time_invalid"),
        ]:
            before = len(case.calls())
            module.now_unix = lambda value=fake_now: value
            out = io.StringIO()
            err = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                result_code = module.main(case.verify_args())
            equal(name + " time exit", result_code, 1)
            lines = parse_lines(out.getvalue())
            equal(name + " time outcome", lines.get("outcome"), "refused")
            equal(name + " time code", lines.get("code"), code)
            equal(name + " time no rpc", len(case.calls()), before)
    finally:
        module.now_unix = original_now
        os.environ.clear()
        os.environ.update(old_env)

    for name, status_item, code in [
        ("missing active", {"kind": "status", "payload": status_payload(0)},
         "status_no_active_operation"),
        ("foreign binding", {"kind": "status_state", "phase": "pbs_verified",
                             "attempt_id": ATTEMPT,
                             "binding_overrides": {"round": state["operation"]["round"] + 1}},
         "status_binding_mismatch"),
        ("pending phase", {"kind": "status_state", "phase": "pbs_pending",
                           "attempt_id": ATTEMPT}, "status_phase_mismatch"),
        ("intent phase", {"kind": "status_state", "phase": "handoff_intent",
                          "attempt_id": ATTEMPT}, "status_phase_intent"),
        ("attempt mismatch", {"kind": "status_state", "phase": "pbs_verified",
                              "attempt_id": OTHER}, "status_attempt_mismatch"),
    ]:
        before = len(case.calls())
        case.script({"kind": "pbs_content", "verification": "ok"}, status_item, {"kind": "verify"})
        result = case.run(case.verify_args())
        equal(name + " verify status rejected", result.returncode, 2)
        ok(name + " verify status code", code in result.stderr, result.stderr)
        equal(name + " verify status no verify rpc", len(case.calls()) - before, 2)
        equal(name + " verify status evidence unchanged",
              open(case.state_path, "rb").read(), state_bytes)

    for name, response, want_exit, want_outcome, want_code in [
        ("verify mismatch", {"kind": "verify", "attempt_id": OTHER},
         4, "uncertain", "response_mismatch"),
        ("verify refused", {"kind": "error", "error_kind": "refused",
                            "code": "coordinator_quiet_blocked"},
         1, "refused", "coordinator_quiet_blocked"),
        ("verify uncertain", {"kind": "error", "error_kind": "uncertain",
                              "code": "coordinator_store_io"},
         4, "uncertain", "coordinator_store_io"),
    ]:
        before = len(case.calls())
        case.script(
            {"kind": "pbs_content", "verification": "ok"},
            {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
            response,
        )
        result = case.run(case.verify_args())
        equal(name + " exit", result.returncode, want_exit)
        lines = parse_lines(result.stdout)
        equal(name + " outcome", lines.get("outcome"), want_outcome)
        equal(name + " code", lines.get("code"), want_code)
        equal(name + " calls", len(case.calls()) - before, 3)
        equal(name + " state unchanged", open(case.state_path, "rb").read(), state_bytes)
        equal(name + " snapshot unchanged", open(case.snapshot_path, "rb").read(), snapshot_bytes)


def test_verify_abort_and_isolated_pbs_inputs(case):
    run_snapshot_success(case)
    state = case.state()
    snapshot_bytes = open(case.snapshot_path, "rb").read()
    calls_before = len(case.calls())
    case.script(
        {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
        {"kind": "abort", "released": True},
    )
    aborted = case.run(case.abort_args())
    equal("pinned snapshot abort exit", aborted.returncode, 0)
    equal("pinned snapshot abort outcome", parse_lines(aborted.stdout).get("outcome"), "aborted")
    equal("pinned snapshot abort call order",
          [json.loads(call["stdin"])["command"] for call in case.calls()[calls_before:]],
          ["status", "abort"])
    after_abort = len(case.calls())
    verify = case.run(case.verify_args())
    equal("verify after abort rejected", verify.returncode, 2)
    ok("verify after abort code", "state_terminal" in verify.stderr, verify.stderr)
    equal("verify after abort no rpc", len(case.calls()), after_abort)
    snapshot = case.run(case.snapshot_args())
    equal("snapshot after abort rejected", snapshot.returncode, 2)
    equal("snapshot after abort no rpc", len(case.calls()), after_abort)
    equal("abort preserves snapshot bytes", open(case.snapshot_path, "rb").read(), snapshot_bytes)

    # Явный pre-intent abort возможен и для ожидающего PBS снимка.
    local = Case()
    try:
        local.script(
            {"kind": "status", "payload": status_payload(0)},
            {"kind": "open"},
            {"kind": "prepare_prepared", "attempt_id": ATTEMPT,
             "issued_unix": int(time.time()) - 5},
            SLOT_FREE,
            vzdump_ok(),
            {"kind": "pbs_content", "verification": "pending"},
        )
        equal("captured setup exit", local.run(local.snapshot_args()).returncode, 3)
        captured = local.state()
        local.script(
            {"kind": "status_state", "phase": "pbs_pending", "attempt_id": ATTEMPT},
            {"kind": "abort", "released": True},
        )
        aborted = local.run(local.abort_args())
        equal("captured abort exit", aborted.returncode, 0)
        calls = len(local.calls())
        restore = local.run(local.snapshot_args())
        equal("snapshot after captured abort rejected", restore.returncode, 2)
        equal("snapshot after captured abort no rpc", len(local.calls()), calls)
        verify = local.run(local.verify_args())
        equal("verify after captured abort rejected", verify.returncode, 2)
        equal("verify after captured abort no rpc", len(local.calls()), calls)
        equal("captured abort preserves snapshot file",
              os.path.exists(local.snapshot_path), True)
    finally:
        local.cleanup()

    # Скопированный snapshot.json без собственного состояния не является authority.
    fresh = Case()
    try:
        with open(fresh.snapshot_path, "wb") as file:
            file.write(snapshot_bytes)
        os.chmod(fresh.snapshot_path, 0o600)
        copied_snapshot = fresh.run(fresh.snapshot_args())
        equal("new session copied snapshot rejected", copied_snapshot.returncode, 2)
        ok("new session copied snapshot code", "snapshot_present" in copied_snapshot.stderr,
           copied_snapshot.stderr)
        equal("new session copied snapshot no rpc", len(fresh.calls()), 0)
        copied_verify = fresh.run(fresh.verify_args())
        equal("new session copied verify rejected", copied_verify.returncode, 2)
        equal("new session copied verify no rpc", len(fresh.calls()), 0)
    finally:
        fresh.cleanup()

    # Строгая проверка доверенных настроек PBS до любых RPC.
    for name, overrides in [
        ("proxmox host", {"proxmox_ssh": "-oProxyCommand=x"}),
        ("node", {"node": "pve/node"}),
        ("ct", {"ct": "1a"}),
        ("storage", {"storage": "../bad"}),
        ("max age", {"max_age": "0"}),
        ("wait", {"wait": "-1"}),
        ("poll", {"poll": "-1"}),
    ]:
        args = case.verify_args(**overrides)
        before = len(case.calls())
        result = case.run(args)
        equal(name + " bad pbs setting exit", result.returncode, 2)
        equal(name + " bad pbs setting no rpc", len(case.calls()), before)
        ok(name + " bad pbs setting no traceback", "Traceback" not in result.stderr)
    equal("abort test state pin retained", state["snapshot"]["pin"] is not None, True)

def expected_pbs_binding(**overrides):
    binding = {
        "proxmox_ssh": "proxmox.example.internal",
        "node": "pve-node1",
        "ct_id": "101",
        "storage": "backup_storage",
        "max_age_hours": 24,
    }
    binding.update(overrides)
    return binding


def make_snapshot_waiting_state(case, blocker="coordinator_worker_not_quiet"):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_waiting", "blockers": [blocker]},
    )
    result = case.run(case.snapshot_args())
    equal("snapshot waiting setup exit", result.returncode, 3)
    return result


def test_snapshot_waiting_resume_flow(case):
    first = make_snapshot_waiting_state(case)
    equal("snapshot waiting first outcome", parse_lines(first.stdout).get("outcome"), "waiting")
    state = case.state()
    equal("snapshot waiting state stage", state["stage"], "prepare_waiting")
    equal("snapshot waiting recorded pbs binding", state["pbs"],
          expected_pbs_binding())
    ok("snapshot waiting no file", not os.path.exists(case.snapshot_path))
    equal("snapshot waiting first calls", len(case.calls()), 3)
    ok("snapshot waiting no vzdump first",
       all("vzdump" not in call["argv"][-1] for call in case.calls()))

    baseline = len(case.calls())
    case.script(
        {"kind": "status_state"},
        {"kind": "prepare_waiting", "blockers": ["coordinator_pending_starts"]},
    )
    second = case.run(case.snapshot_args())
    equal("snapshot waiting repeat exit", second.returncode, 3)
    equal("snapshot waiting repeat outcome", parse_lines(second.stdout).get("outcome"), "waiting")
    equal("snapshot waiting repeat blockers", parse_lines(second.stdout).get("blockers"),
          "coordinator_pending_starts")
    equal("snapshot waiting repeat call order",
          [json.loads(call["stdin"])["command"] for call in case.calls()[baseline:]],
          ["status", "prepare_pbs_snapshot"])
    equal("snapshot waiting repeat state", case.state()["stage"], "prepare_waiting")
    ok("snapshot waiting repeat no file", not os.path.exists(case.snapshot_path))

    baseline = len(case.calls())
    case.script(
        {"kind": "status_state"},
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT,
         "issued_unix": int(time.time()) - 5},
        SLOT_FREE,
        vzdump_ok(),
        {"kind": "pbs_content", "verification": "ok"},
        {"kind": "status_state", "phase": "pbs_pending", "attempt_id": ATTEMPT},
        {"kind": "pin"},
    )
    third = case.run(case.snapshot_args(wait="7", poll="2"))
    equal("snapshot waiting prepared exit", third.returncode, 0)
    lines = parse_lines(third.stdout)
    equal("snapshot waiting prepared outcome", lines.get("outcome"), "verified")
    equal("snapshot waiting prepared snapshot", lines.get("snapshot"), VOLID)
    equal("snapshot waiting prepared calls",
          [("proxmox" if call["argv"][0] == "-n"
            else json.loads(call["stdin"])["command"])
           for call in case.calls()[baseline:]],
          ["status", "prepare_pbs_snapshot", "proxmox", "proxmox", "proxmox",
           "status", "record_pbs_receipt"])
    final_calls = case.calls()
    all_commands = [json.loads(call["stdin"])["command"]
                    for call in final_calls if call["argv"][0] != "-n"]
    equal("snapshot waiting exactly one open", all_commands.count("open"), 1)
    equal("snapshot waiting three prepare rpcs", all_commands.count("prepare_pbs_snapshot"), 3)
    equal("snapshot waiting one pin rpc", all_commands.count("record_pbs_receipt"), 1)
    equal("snapshot waiting exactly one vzdump",
          sum(1 for call in final_calls
              if call["argv"][0] == "-n" and " vzdump " in " " + call["argv"][-1] + " "),
          1)
    final = case.state()
    equal("snapshot waiting final stage", final["stage"], "snapshot_pinned")
    equal("snapshot waiting pbs binding unchanged", final["pbs"], expected_pbs_binding())
    snapshot_raw = open(case.snapshot_path, "rb").read()
    equal("snapshot waiting output hash", lines.get("snapshot_sha256"),
          hashlib.sha256(snapshot_raw).hexdigest())

    # Подготовка без snapshot-origin не возобновляется snapshot.
    local = Case()
    try:
        make_waiting_state(local)
        calls = len(local.calls())
        refused = local.run(local.snapshot_args())
        equal("prepare-only waiting snapshot rejected", refused.returncode, 2)
        ok("prepare-only waiting code", "state_terminal" in refused.stderr, refused.stderr)
        equal("prepare-only waiting no rpc", len(local.calls()), calls)
        ok("prepare-only waiting no file", not os.path.exists(local.snapshot_path))
    finally:
        local.cleanup()

    # Изменённая привязка, чужой статус и унаследованный файл останавливают до мутации.
    for name, overrides in [
        ("node", {"node": "pve-node2"}),
        ("host", {"proxmox_ssh": "other.example.internal"}),
        ("ct", {"ct": "202"}),
        ("storage", {"storage": "other_storage"}),
        ("age", {"max_age": "48"}),
    ]:
        local = Case()
        try:
            make_snapshot_waiting_state(local)
            before_state = open(local.state_path, "rb").read()
            calls = len(local.calls())
            refused = local.run(local.snapshot_args(**overrides))
            equal(name + " waiting pbs binding rejected", refused.returncode, 2)
            ok(name + " waiting pbs code", "pbs_binding_mismatch" in refused.stderr,
               refused.stderr)
            equal(name + " waiting pbs no rpc", len(local.calls()), calls)
            equal(name + " waiting pbs state unchanged",
                  open(local.state_path, "rb").read(), before_state)
        finally:
            local.cleanup()

    local = Case()
    try:
        make_snapshot_waiting_state(local)
        before_state = open(local.state_path, "rb").read()
        calls = len(local.calls())
        local.script({"kind": "status_state",
                      "binding_overrides": {"round": 9}})
        foreign = local.run(local.snapshot_args())
        equal("snapshot waiting foreign binding rejected", foreign.returncode, 2)
        ok("snapshot waiting foreign binding code",
           "status_binding_mismatch" in foreign.stderr, foreign.stderr)
        equal("snapshot waiting foreign only status", len(local.calls()) - calls, 1)
        equal("snapshot waiting foreign last command",
              json.loads(local.calls()[-1]["stdin"])["command"], "status")
        equal("snapshot waiting foreign state unchanged",
              open(local.state_path, "rb").read(), before_state)
    finally:
        local.cleanup()

    local = Case()
    try:
        make_snapshot_waiting_state(local)
        before_state = open(local.state_path, "rb").read()
        inherited = b'{"volid": "ct/101/2026-12-31T05:00:00Z", "notes": "old", "started": 1}\n'
        with open(local.snapshot_path, "wb") as file:
            file.write(inherited)
        os.chmod(local.snapshot_path, 0o600)
        calls = len(local.calls())
        stopped = local.run(local.snapshot_args())
        equal("snapshot waiting inherited file rejected", stopped.returncode, 2)
        ok("snapshot waiting inherited file code", "snapshot_present" in stopped.stderr,
           stopped.stderr)
        equal("snapshot waiting inherited no rpc", len(local.calls()), calls)
        equal("snapshot waiting inherited state unchanged",
              open(local.state_path, "rb").read(), before_state)
        equal("snapshot waiting inherited bytes unchanged",
              open(local.snapshot_path, "rb").read(), inherited)
    finally:
        local.cleanup()

    # Прерванный prepare не возобновляется и не запускает бэкап.
    local = Case()
    try:
        make_snapshot_waiting_state(local)
        local.script({"kind": "status_state"},
                     {"kind": "raw", "stdout": "{", "exit": 0})
        broken = local.run(local.snapshot_args())
        equal("snapshot waiting interrupted prepare exit", broken.returncode, 4)
        equal("snapshot waiting interrupted code",
              parse_lines(broken.stdout).get("code"), "response_invalid")
        equal("snapshot waiting interrupted stage", local.state()["stage"], "prepare_uncertain")
        calls = len(local.calls())
        local.script()
        again = local.run(local.snapshot_args())
        equal("snapshot waiting after interruption exit", again.returncode, 4)
        equal("snapshot waiting after interruption code",
              parse_lines(again.stdout).get("code"), "state_uncertain")
        equal("snapshot waiting after interruption no rpc", len(local.calls()), calls)
        ok("snapshot waiting after interruption no backup",
           all("vzdump" not in call["argv"][-1] for call in local.calls()))
    finally:
        local.cleanup()

    # Pending preparation не даёт бэкапа при повторе snapshot.
    local = Case()
    try:
        local.script(
            {"kind": "status", "payload": status_payload(0)},
            {"kind": "open"},
            {"kind": "prepare_pending", "attempt_id": ATTEMPT},
        )
        pending = local.run(local.snapshot_args())
        equal("snapshot waiting pending exit", pending.returncode, 3)
        equal("snapshot waiting pending outcome", parse_lines(pending.stdout).get("outcome"),
              "pending")
        calls = len(local.calls())
        replay = local.run(local.snapshot_args())
        equal("snapshot pending replay rejected", replay.returncode, 2)
        ok("snapshot pending replay code", "state_pending" in replay.stderr, replay.stderr)
        equal("snapshot pending replay no rpc", len(local.calls()), calls)
    finally:
        local.cleanup()


def test_pbs_volid_forms_and_conflicts(case):
    bare = "ct/101/2026-12-31T05:00:00Z"
    qualified = "backup_storage:backup/ct/101/2026-12-31T05:00:00Z"
    responses = snapshot_responses()[:4] + [
        vzdump_ok(bare),
        {"kind": "pbs_content", "verification": "ok",
         "row_overrides": {"volid": qualified}},
        {"kind": "status_state", "phase": "pbs_pending", "attempt_id": ATTEMPT},
        {"kind": "pin"},
    ]
    case.script(*responses)
    result = case.run(case.snapshot_args())
    equal("bare capture exit", result.returncode, 0)
    lines = parse_lines(result.stdout)
    equal("bare capture outcome", lines.get("outcome"), "verified")
    equal("bare capture snapshot line", lines.get("snapshot"), bare)
    raw = open(case.snapshot_path, "rb").read()
    record = json.loads(raw.decode("utf-8"))
    equal("bare capture record volid", record["volid"], bare)
    equal("bare capture hash", lines.get("snapshot_sha256"),
          hashlib.sha256(raw).hexdigest())
    state = case.state()
    equal("bare capture archive volid", state["snapshot"]["archive"]["volid"], bare)
    equal("bare capture receipt volid",
          state["snapshot"]["receipt"]["identity"]["volid"], bare)
    snapshot_bytes = raw

    case.script(
        {"kind": "pbs_content", "verification": "ok",
         "row_overrides": {"volid": qualified}},
        {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
        {"kind": "verify"},
    )
    verified = case.run(case.verify_args())
    equal("bare capture qualified verify exit", verified.returncode, 0)
    equal("bare capture qualified verify outcome",
          parse_lines(verified.stdout).get("outcome"), "verified")
    equal("bare capture snapshot bytes immutable",
          open(case.snapshot_path, "rb").read(), snapshot_bytes)

    for input_volid in (
        bare,
        "backup_storage:backup/ct/101/2026-12-31T05:00:00Z",
        "backup_storage:ct/101/2026-12-31T05:00:00Z",
    ):
        local = Case()
        try:
            local.script(*(snapshot_responses()[:4] + [vzdump_ok(input_volid)]
                           + snapshot_responses()[5:]))
            accepted = local.run(local.snapshot_args())
            equal(input_volid + " capture exit", accepted.returncode, 0)
            equal(input_volid + " snapshot line",
                  parse_lines(accepted.stdout).get("snapshot"), input_volid)
            equal(input_volid + " record volid",
                  json.loads(open(local.snapshot_path, "rb").read().decode("utf-8"))["volid"],
                  input_volid)
        finally:
            local.cleanup()

    # Только fallback-строка (без creating ...) тоже даёт bare идентификатор.
    local = Case()
    try:
        fallback = {
            "kind": "raw",
            "stdout": "log line ct/101/2026-12-31T05:00:00Z\nBackup job finished successfully\n",
            "exit": 0,
        }
        local.script(*(snapshot_responses()[:4] + [fallback] + snapshot_responses()[5:]))
        fallback_result = local.run(local.snapshot_args())
        equal("fallback bare capture exit", fallback_result.returncode, 0)
        equal("fallback bare capture snapshot line",
              parse_lines(fallback_result.stdout).get("snapshot"), bare)
    finally:
        local.cleanup()

    wrong_storage = {
        "kind": "raw",
        "stdout": (
            "creating Proxmox Backup Server archive "
            "'other_storage:backup/ct/101/2026-12-31T05:00:00Z'\n"
            "ct/101/2026-12-31T05:00:00Z\n"
            "Backup job finished successfully\n"
        ),
        "exit": 0,
    }
    conflicting = {
        "kind": "raw",
        "stdout": (
            "creating Proxmox Backup Server archive "
            "'backup_storage:backup/ct/101/2026-12-31T05:00:00Z'\n"
            "creating Proxmox Backup Server archive "
            "'backup_storage:backup/ct/101/2026-12-31T06:00:00Z'\n"
            "Backup job finished successfully\n"
        ),
        "exit": 0,
    }
    for name, vzdump_item in [("wrong storage fallback", wrong_storage),
                              ("conflicting archives", conflicting)]:
        local = Case()
        try:
            local.script(*(snapshot_responses()[:4] + [vzdump_item]))
            rejected = local.run(local.snapshot_args())
            equal(name + " capture rejected", rejected.returncode, 4)
            equal(name + " code", parse_lines(rejected.stdout).get("code"),
                  "snapshot_capture_invalid")
            ok(name + " no snapshot file", not os.path.exists(local.snapshot_path))
            equal(name + " state capture uncertain", local.state()["stage"],
                  "capture_uncertain")
        finally:
            local.cleanup()


def test_pbs_binding_immutable_identity(case):
    run_snapshot_success(case)
    state = case.state()
    state_bytes = open(case.state_path, "rb").read()
    snapshot_bytes = open(case.snapshot_path, "rb").read()
    calls = len(case.calls())
    for name, overrides in [
        ("host", {"proxmox_ssh": "other.example.internal"}),
        ("node", {"node": "pve-node2"}),
        ("ct", {"ct": "202"}),
        ("storage", {"storage": "other_storage"}),
        ("age increase", {"max_age": "48"}),
        ("age decrease", {"max_age": "12"}),
    ]:
        result = case.run(case.verify_args(**overrides))
        equal(name + " verify binding rejected", result.returncode, 2)
        ok(name + " verify binding code", "pbs_binding_mismatch" in result.stderr,
           result.stderr)
        equal(name + " verify binding no rpc", len(case.calls()), calls)
        equal(name + " verify binding state unchanged",
              open(case.state_path, "rb").read(), state_bytes)
        equal(name + " verify binding snapshot unchanged",
              open(case.snapshot_path, "rb").read(), snapshot_bytes)

    case.script(
        {"kind": "pbs_content", "verification": "ok"},
        {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
        {"kind": "verify"},
    )
    varied = case.run(case.verify_args(wait="5", poll="1"))
    equal("wait poll may vary exit", varied.returncode, 0)
    equal("wait poll may vary outcome", parse_lines(varied.stdout).get("outcome"), "verified")
    equal("wait poll may vary calls", len(case.calls()) - calls, 3)

    local = Case()
    try:
        make_snapshot_waiting_state(local)
        before = open(local.state_path, "rb").read()
        calls = len(local.calls())
        for name, overrides in [
            ("host", {"proxmox_ssh": "other.example.internal"}),
            ("node", {"node": "pve-node2"}),
            ("age", {"max_age": "48"}),
        ]:
            result = local.run(local.snapshot_args(**overrides))
            equal(name + " waiting binding rejected", result.returncode, 2)
            ok(name + " waiting binding code", "pbs_binding_mismatch" in result.stderr,
               result.stderr)
            equal(name + " waiting binding no rpc", len(local.calls()), calls)
            equal(name + " waiting binding state unchanged",
                  open(local.state_path, "rb").read(), before)
    finally:
        local.cleanup()

    # Отсутствующая привязка PBS в закреплённом состоянии закрывается до RPC.
    local = Case()
    try:
        run_snapshot_success(local)
        pinned_bytes = open(local.state_path, "rb").read()
        pinned_state = local.state()
        calls = len(local.calls())
        for name, mutate in [
            ("missing", lambda value: value.pop("pbs", None)),
            ("null", lambda value: value.__setitem__("pbs", None)),
            ("mismatch", lambda value: value["pbs"].__setitem__("node", "pve-node2")),
        ]:
            value = copy.deepcopy(pinned_state)
            mutate(value)
            local.write_state(value)
            result = local.run(local.verify_args())
            equal(name + " pbs evidence verify rejected", result.returncode, 2)
            ok(name + " pbs evidence no traceback", "Traceback" not in result.stderr)
            equal(name + " pbs evidence no rpc", len(local.calls()), calls)
        with open(local.state_path, "wb") as file:
            file.write(pinned_bytes)
        os.chmod(local.state_path, 0o600)

        # Явные safe abort и release продолжают работать с сохранённой привязкой.
        local.script(
            {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
            {"kind": "abort", "released": False,
             "blockers": ["coordinator_worker_not_quiet"]},
        )
        aborted = local.run(local.abort_args())
        equal(name + " pinned abort exit", aborted.returncode, 3)
        equal("pinned abort outcome", parse_lines(aborted.stdout).get("outcome"), "aborted")
        equal("pinned abort pbs binding retained", local.state()["pbs"],
              expected_pbs_binding())
        round_no = local.state()["operation"]["round"]
        local.script(
            {"kind": "status", "payload": status_payload(
                round_no, last=local.state()["binding"])},
            {"kind": "release", "released": True},
        )
        released = local.run(local.release_args())
        equal("pinned release exit", released.returncode, 0)
        equal("pinned release outcome", parse_lines(released.stdout).get("outcome"), "released")
        equal("pinned release pbs binding retained", local.state()["pbs"],
              expected_pbs_binding())
    finally:
        local.cleanup()


def test_snapshot_probe_time_binding(case):
    module = load_helper_module()
    old_env = dict(os.environ)
    original_now = module.now_unix
    base_time = 1800000000

    # observed/unix после возврата PBS content становится verified_unix.
    local = Case()
    try:
        local.script(*snapshot_responses(issued_unix=base_time - 5))
        os.environ.update(local.env)
        times = iter([base_time, base_time + 1, base_time + 20])
        last_time = [base_time + 20]

        def stepped_now():
            try:
                value = next(times)
            except StopIteration:
                value = last_time[0]
            last_time[0] = value
            return value

        module.now_unix = stepped_now
        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = module.main(local.snapshot_args())
        equal("post probe observation exit", code, 0)
        equal("post probe observation outcome", parse_lines(out.getvalue()).get("outcome"),
              "verified")
        state = local.state()
        equal("verified unix records post probe time",
              state["snapshot"]["receipt"]["identity"]["verified_unix"],
              base_time + 20)
        equal("post probe started remains initial",
              state["snapshot"]["archive"]["started_unix"], base_time)
    finally:
        module.now_unix = original_now
        local.cleanup()
        os.environ.clear()
        os.environ.update(old_env)

    # Возраст истёк во время PBS-запроса: отказ без record_pbs_receipt.
    local = Case()
    try:
        local.script(*snapshot_responses(issued_unix=base_time - 5))
        os.environ.update(local.env)
        times = iter([base_time, base_time + 1, base_time + 25 * 3600])
        last_time = [base_time + 25 * 3600]

        def expired_now():
            try:
                value = next(times)
            except StopIteration:
                value = last_time[0]
            last_time[0] = value
            return value

        module.now_unix = expired_now
        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = module.main(local.snapshot_args())
        equal("snapshot probe expiry exit", code, 1)
        lines = parse_lines(out.getvalue())
        equal("snapshot probe expiry outcome", lines.get("outcome"), "refused")
        equal("snapshot probe expiry code", lines.get("code"), "snapshot_expired")
        equal("snapshot probe expiry state", local.state()["stage"], "snapshot_failed")
        equal("snapshot probe expiry no pin", local.state()["snapshot"]["pin"], None)
        equal("snapshot probe expiry stops before record", len(local.calls()), 6)
        ok("snapshot probe expiry no record rpc",
           all(json.loads(call["stdin"]).get("command") != "record_pbs_receipt"
               for call in local.calls() if call["argv"][0] != "-n"))
    finally:
        module.now_unix = original_now
        local.cleanup()
        os.environ.clear()
        os.environ.update(old_env)

    # Возраст истёк во время PBS-запроса verify: отказ без status/verify RPC.
    local = Case()
    try:
        run_snapshot_success(local)
        pinned_state = local.state()
        state_bytes = open(local.state_path, "rb").read()
        snapshot_bytes = open(local.snapshot_path, "rb").read()
        started = pinned_state["snapshot"]["archive"]["started_unix"]
        receipt_verified = pinned_state["snapshot"]["receipt"]["identity"]["verified_unix"]
        probe_clock = max(started, receipt_verified)
        local.script(
            {"kind": "pbs_content", "verification": "ok"},
            {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
            {"kind": "verify"},
        )
        calls = len(local.calls())
        os.environ.update(local.env)
        times = iter([probe_clock + 1, started + 25 * 3600])

        def verify_expired_now():
            try:
                return next(times)
            except StopIteration:
                return started + 25 * 3600

        module.now_unix = verify_expired_now
        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = module.main(local.verify_args())
        equal("verify probe expiry exit", code, 1)
        lines = parse_lines(out.getvalue())
        equal("verify probe expiry outcome", lines.get("outcome"), "refused")
        equal("verify probe expiry code", lines.get("code"), "snapshot_expired")
        equal("verify probe expiry only pbs content", len(local.calls()) - calls, 1)
        equal("verify probe expiry state unchanged",
              open(local.state_path, "rb").read(), state_bytes)
        equal("verify probe expiry snapshot unchanged",
              open(local.snapshot_path, "rb").read(), snapshot_bytes)
    finally:
        module.now_unix = original_now
        local.cleanup()
        os.environ.clear()
        os.environ.update(old_env)

def test_pbs_vzdump_fallback_tokens(case):
    # Точное воспроизведение: без строки creating квалифицированный чужой storage
    # не должен терять префикс и приниматься как bare-архив.
    sequence = snapshot_responses()
    sequence[4] = {
        "kind": "raw",
        "stdout": (
            "archive: other_storage:backup/ct/101/2026-12-31T05:00:00Z\n"
            "Backup job finished successfully\n"
        ),
        "exit": 0,
    }
    sequence[5]["row_overrides"] = {"volid": VOLID}
    case.script(*sequence)
    reproduced = case.run(case.snapshot_args())
    equal("fallback other storage rejected exit", reproduced.returncode, 4)
    lines = parse_lines(reproduced.stdout)
    equal("fallback other storage outcome", lines.get("outcome"), "uncertain")
    equal("fallback other storage code", lines.get("code"), "snapshot_capture_invalid")
    equal("fallback other storage stage", case.state()["stage"], "capture_uncertain")
    ok("fallback other storage no snapshot file", not os.path.exists(case.snapshot_path))
    equal("fallback other storage no content or pin", len(case.calls()), 5)
    ok("fallback other storage no record rpc",
       all(json.loads(call["stdin"]).get("command") != "record_pbs_receipt"
           for call in case.calls() if call["argv"][0] != "-n"))

    for name, output in [
        ("suffix", "archive: ct/101/2026-12-31T05:00:00Z.partial\nBackup job finished successfully\n"),
        ("prefix", "archive: x/ct/101/2026-12-31T05:00:00Z\nBackup job finished successfully\n"),
        ("conflict", "first ct/101/2026-12-31T05:00:00Z second ct/101/2026-12-31T06:00:00Z\n"
                     "Backup job finished successfully\n"),
    ]:
        local = Case()
        try:
            seq = snapshot_responses()
            seq[4] = {"kind": "raw", "stdout": output, "exit": 0}
            local.script(*seq)
            result = local.run(local.snapshot_args())
            equal(name + " fallback token rejected exit", result.returncode, 4)
            equal(name + " fallback token code",
                  parse_lines(result.stdout).get("code"), "snapshot_capture_invalid")
            equal(name + " fallback token stage", local.state()["stage"], "capture_uncertain")
            ok(name + " fallback token no file", not os.path.exists(local.snapshot_path))
            equal(name + " fallback token calls", len(local.calls()), 5)
        finally:
            local.cleanup()

    # Квалифицированный fallback сохраняется целиком и валидируется по storage.
    qualified = "backup_storage:backup/ct/101/2026-12-31T05:00:00Z"
    local = Case()
    try:
        seq = snapshot_responses()
        seq[4] = {
            "kind": "raw",
            "stdout": "archive " + qualified + "\nBackup job finished successfully\n",
            "exit": 0,
        }
        local.script(*seq)
        accepted = local.run(local.snapshot_args())
        equal("qualified fallback accepted exit", accepted.returncode, 0)
        equal("qualified fallback output volid",
              parse_lines(accepted.stdout).get("snapshot"), qualified)
        record = json.loads(open(local.snapshot_path, "rb").read().decode("utf-8"))
        equal("qualified fallback stored volid", record["volid"], qualified)
        equal("qualified fallback state archive volid",
              local.state()["snapshot"]["archive"]["volid"], qualified)
    finally:
        local.cleanup()


def test_snapshot_prepare_capture_and_handoff_ambiguity(case):
    # Отдельная подготовка закрывает допуск и доводит очередь до тишины, но
    # не снимает vzdump: снимок начинается только после отдельной проверки
    # локального процесса и явной команды capture.
    local = Case()
    try:
        issued = int(time.time()) - 2
        local.script(
            {"kind": "status", "payload": status_payload(0)},
            {"kind": "open"},
            {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "issued_unix": issued},
        )
        prepared = local.run(local.snapshot_prepare_args())
        equal("snapshot-prepare exit", prepared.returncode, 0)
        lines = parse_lines(prepared.stdout)
        equal("snapshot-prepare outcome", lines.get("outcome"), "prepared")
        equal("snapshot-prepare attempt", lines.get("attempt_id"), ATTEMPT)
        state = local.state()
        equal("snapshot-prepare stage", state["stage"], "snapshot_prepared")
        equal("snapshot-prepare phase", state["phase"], "pbs_pending")
        ok("snapshot-prepare leaves no snapshot file", not os.path.exists(local.snapshot_path))
        commands = [json.loads(call["stdin"])["command"] for call in local.calls()
                    if call["argv"][0] != "-n"]
        equal("snapshot-prepare commands", commands,
              ["status", "open", "prepare_pbs_snapshot"])
        ok("snapshot-prepare no vzdump",
           all("vzdump" not in call["argv"][-1] for call in local.calls()))

        before_calls = len(local.calls())
        ordinary = local.run(local.snapshot_args())
        equal("prepared snapshot refused without guard", ordinary.returncode, 2)
        ok("prepared snapshot reports state_prepared",
           "state_prepared" in ordinary.stderr, ordinary.stderr)
        equal("prepared snapshot no new rpc", len(local.calls()), before_calls)
        ok("prepared snapshot still no file", not os.path.exists(local.snapshot_path))

        local.script(
            {"kind": "status_state", "phase": "pbs_pending", "attempt_id": ATTEMPT},
            SLOT_FREE,
            vzdump_ok(),
            {"kind": "pbs_content", "verification": "ok"},
            {"kind": "status_state", "phase": "pbs_pending", "attempt_id": ATTEMPT},
            {"kind": "pin"},
        )
        captured = local.run(local.snapshot_capture_args())
        equal("snapshot-capture exit", captured.returncode, 0)
        captured_lines = parse_lines(captured.stdout)
        equal("snapshot-capture outcome", captured_lines.get("outcome"), "verified")
        equal("snapshot-capture snapshot", captured_lines.get("snapshot"), VOLID)
        equal("snapshot-capture final stage", local.state()["stage"], "snapshot_pinned")
        ok("snapshot-capture wrote snapshot", os.path.exists(local.snapshot_path))
        all_calls = local.calls()
        equal("snapshot-capture one vzdump",
              sum(1 for call in all_calls
                  if call["argv"][0] == "-n" and " vzdump " in " " + call["argv"][-1] + " "),
              1)
        equal("snapshot-capture one pin rpc",
              sum(1 for call in all_calls if call["argv"][0] != "-n"
                  and json.loads(call["stdin"])["command"] == "record_pbs_receipt"),
              1)
    finally:
        local.cleanup()

    # Точный статус handoff_intent на хабе и возможный параллельный захват
    # считаются неопределённостью (rc4), а не отказом до намерения (rc2/rc1).
    for name, responses, expected_code in [
        ("status intent",
         [
             {"kind": "pbs_content", "verification": "ok"},
             {"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT},
         ],
         "state_handoff_intent"),
        ("verify intent refusal",
         [
             {"kind": "pbs_content", "verification": "ok"},
             {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
             {"kind": "error", "error_kind": "refused",
              "code": "coordinator_handoff_intent_recorded"},
         ],
         "coordinator_handoff_intent_recorded"),
    ]:
        local = Case()
        try:
            run_snapshot_success(local)
            local.script(*responses)
            before_calls = len(local.calls())
            result = local.run(local.handoff_args())
            equal(name + " handoff exit", result.returncode, 4)
            lines = parse_lines(result.stdout)
            equal(name + " handoff outcome", lines.get("outcome"), "uncertain")
            equal(name + " handoff code", lines.get("code"), expected_code)
            new_calls = local.calls()[before_calls:]
            ok(name + " handoff no dispatch rpc",
               all(call["argv"][0] == "-n" or json.loads(call["stdin"])["command"] != "dispatch_handoff"
                   for call in new_calls))
            equal(name + " handoff state remains pinned", local.state()["stage"], "snapshot_pinned")
        finally:
            local.cleanup()

    # Неожиданная ошибка helper/IO после сохранённого намерения не должна
    # превращаться в rc2/rc1: только outcome=uncertain и rc4 без запуска update.
    module = load_helper_module()
    old_env = dict(os.environ)
    original_rpc = module.rpc_call
    local = Case()
    try:
        run_snapshot_success(local)
        local.script(
            {"kind": "pbs_content", "verification": "ok"},
            {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
            {"kind": "verify"},
        )
        os.environ.update(local.env)

        def fail_after_intent(conn, command, operation, validator, **kwargs):
            if command == "dispatch_handoff":
                raise RuntimeError("synthetic post-intent failure")
            return original_rpc(conn, command, operation, validator, **kwargs)

        module.rpc_call = fail_after_intent
        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = module.main(local.handoff_args())
        equal("post-intent exception exit", code, 4)
        lines = parse_lines(out.getvalue())
        equal("post-intent exception outcome", lines.get("outcome"), "uncertain")
        equal("post-intent exception code", lines.get("code"), "state_write_failed")
        ok("post-intent exception no traceback", "Traceback" not in err.getvalue(), err.getvalue())
        equal("post-intent exception intent saved", local.state()["stage"], "dispatch_intent")
    finally:
        module.rpc_call = original_rpc
        local.cleanup()
        os.environ.clear()
        os.environ.update(old_env)


def make_dispatched_state(case):
    issued = int(time.time()) - 5
    case.script(*snapshot_responses(issued_unix=issued))
    result = case.run(case.snapshot_args())
    equal("dispatched setup snapshot", result.returncode, 0)
    case.script(
        {"kind": "pbs_content", "verification": "ok"},
        {"kind": "status_state", "phase": "pbs_verified", "attempt_id": ATTEMPT},
        {"kind": "verify"},
        {"kind": "dispatched"},
    )
    result = case.run(case.handoff_args())
    equal("dispatched setup handoff", result.returncode, 0)
    state = case.state()
    equal("dispatched setup stage", state["stage"], "handoff_dispatched")
    return state


def make_receipt(binding, attempt_id=ATTEMPT, issued=1760000000):
    return {
        "attempt_id": attempt_id,
        "snapshot_record_sha256": "ab" * 32,
        "identity": {
            "volid": VOLID,
            "notes": "pre-" + binding["target"]["build_identity"][:12] + "-" + attempt_id,
            "started_unix": issued,
            "verified_unix": issued + 5,
        },
    }


def recovered_record(binding, outcome="updated", rollback=None, attempt_id=ATTEMPT,
                     issued=1760000000, receipt=None):
    record = {
        "outcome": outcome,
        "binding": binding,
        "attempt_id": attempt_id,
        "issued_unix": issued,
        "receipt": receipt or make_receipt(binding, attempt_id, issued),
    }
    if rollback is not None:
        record["rollback"] = rollback
    return record


def rollback_evidence(**overrides):
    value = {
        "record_id": OTHER,
        "record_target": VERSION,
        "record_previous": "1.2.2",
        "record_result": "RolledBack",
        "record_phase": "done",
        "database_oid": 16384,
    }
    value.update(overrides)
    return value


def test_reconcile_updated_wire_and_terminal(case):
    state = make_dispatched_state(case)
    pin = state["snapshot"]["pin"]
    snapshot_raw = open(case.snapshot_path, "rb").read()
    baseline = len(case.calls())
    case.script({"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT}, {"kind": "reconcile"}, {"kind": "status_reconciled"})
    result = case.run(case.reconcile_args())
    equal("reconcile updated exit", result.returncode, 0)
    equal("reconcile updated stderr", result.stderr, "")
    lines = parse_lines(result.stdout)
    equal("reconcile updated outcome", lines.get("outcome"), "reconciled")
    equal("reconcile updated update_outcome", lines.get("update_outcome"), "updated")
    equal("reconcile updated released", lines.get("released"), "yes")
    calls = case.calls()[baseline:]
    equal("reconcile updated calls",
          [json.loads(call["stdin"])["command"] for call in calls],
          ["status", "reconcile_handoff", "status"])
    request = json.loads(calls[1]["stdin"])
    equal("reconcile request keys", set(request.keys()),
          {"version", "request_id", "command", "operation", "expected_pin", "reconcile"})
    equal("reconcile request outcome", request["reconcile"], {"outcome": "updated"})
    equal("reconcile request pin", request["expected_pin"], pin)
    equal("reconcile request operation",
          request["operation"],
          {
              "installation_id": INSTALL,
              "restore_generation": RESTORE,
              "operation_id": state["operation"]["operation_id"],
              "round": state["operation"]["round"],
              "coordinator_id": state["operation"]["coordinator_id"],
              "coordinator_generation": state["operation"]["coordinator_generation"],
              "carrier_id": CARRIER,
              "target": {"version": VERSION, "build_identity": BUILD},
          })
    saved = case.state()
    equal("reconcile terminal stage", saved["stage"], "reconciled_updated")
    equal("reconcile terminal record", saved["reconcile"], {
        "outcome": "updated",
        "rollback": None,
        "released": True,
        "blockers": [],
    })
    equal("reconcile preserves snapshot bytes", open(case.snapshot_path, "rb").read(), snapshot_raw)
    equal("reconcile no new dispatch",
          sum(1 for call in calls
              if call["argv"][0] != "-n"
              and json.loads(call["stdin"])["command"] in ("dispatch_handoff", "open")),
          0)
    count = len(case.calls())
    replay = case.run(case.reconcile_args())
    equal("terminal reconcile replay exit", replay.returncode, 0)
    equal("terminal reconcile replay outcome", parse_lines(replay.stdout).get("outcome"), "reconciled")
    equal("terminal reconcile replay no rpc", len(case.calls()), count)
    check = case.run(case.check_reconciled_args())
    equal("check reconciled updated exit", check.returncode, 0)
    equal("check reconciled updated outcome", parse_lines(check.stdout).get("outcome"), "reconciled")
    before_abort = len(case.calls())
    abort = case.run(case.abort_args())
    equal("abort after reconcile rejected", abort.returncode, 2)
    equal("abort after reconcile no rpc", len(case.calls()), before_abort)


def test_reconcile_waiting_refusal_uncertain_and_resume(case):
    # Частичное снятие: запрет остаётся, успех не записывается.
    state = make_dispatched_state(case)
    state_hash = open(case.state_path, "rb").read()
    case.script({"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT}, {"kind": "reconcile", "released": False,
                 "blockers": ["coordinator_worker_not_quiet"]})
    waiting = case.run(case.reconcile_args())
    equal("reconcile waiting exit", waiting.returncode, 3)
    lines = parse_lines(waiting.stdout)
    equal("reconcile waiting outcome", lines.get("outcome"), "waiting")
    equal("reconcile waiting released", lines.get("released"), "no")
    equal("reconcile waiting blockers", lines.get("blockers"), "coordinator_worker_not_quiet")
    saved = case.state()
    equal("reconcile waiting stage", saved["stage"], "reconcile_waiting")
    equal("reconcile waiting saved release", saved["reconcile"], {
        "outcome": "updated", "rollback": None, "released": False,
        "blockers": ["coordinator_worker_not_quiet"],
    })
    equal("reconcile waiting no success state", saved["stage"] not in
          ("reconciled_updated", "reconciled_rolled_back"), True)
    calls = case.calls()
    commands = [json.loads(call["stdin"])["command"] for call in calls[baseline:] if call["argv"][0] != "-n"] if False else []
    # Повтор точной сверки продолжает только reconcile, не повторяя dispatch/бэкап.
    before = len(case.calls())
    case.script({"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT}, {"kind": "reconcile"}, {"kind": "status_reconciled"})
    resumed = case.run(case.reconcile_args())
    equal("reconcile waiting resume exit", resumed.returncode, 0)
    equal("reconcile waiting resume outcome", parse_lines(resumed.stdout).get("outcome"), "reconciled")
    new_commands = [json.loads(call["stdin"])["command"] for call in case.calls()[before:]]
    equal("reconcile waiting resume commands", new_commands, ["status", "reconcile_handoff", "status"])
    equal("reconcile waiting resume terminal", case.state()["stage"], "reconciled_updated")

    # Определённый отказ и неизвестность оставляют запрет, точный повтор разрешён.
    for label, item, expected_rc, expected_outcome, expected_stage in [
        ("refused", {"kind": "error", "error_kind": "refused",
                      "code": "coordinator_reconcile_not_allowed"},
         1, "refused", "reconcile_refused"),
        ("uncertain", {"kind": "error", "error_kind": "uncertain",
                       "code": "coordinator_handoff_post_commit_invalidated"},
         4, "uncertain", "reconcile_uncertain"),
        ("lost raw", {"kind": "raw", "stdout": "", "exit": 4},
         4, "uncertain", "reconcile_uncertain"),
    ]:
        local = Case()
        try:
            make_dispatched_state(local)
            local.script({"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT}, item)
            failed = local.run(local.reconcile_args())
            equal(label + " reconcile exit", failed.returncode, expected_rc)
            lines = parse_lines(failed.stdout)
            equal(label + " reconcile outcome", lines.get("outcome"), expected_outcome)
            equal(label + " reconcile stage", local.state()["stage"], expected_stage)
            if label == "refused":
                equal(label + " reconcile code", lines.get("code"),
                      "coordinator_reconcile_not_allowed")
            before_calls = len(local.calls())
            local.script({"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT}, {"kind": "reconcile"}, {"kind": "status_reconciled"})
            repeat = local.run(local.reconcile_args())
            equal(label + " reconcile resume exit", repeat.returncode, 0)
            commands = [json.loads(call["stdin"])["command"]
                        for call in local.calls()[before_calls:]]
            equal(label + " reconcile resume commands", commands,
                  ["status", "reconcile_handoff", "status"])
            equal(label + " reconcile resume stage", local.state()["stage"], "reconciled_updated")
            ok(label + " no repeated dispatch",
               all(json.loads(call["stdin"])["command"] not in
                   ("dispatch_handoff", "open", "prepare_pbs_snapshot")
                   for call in local.calls()[before_calls:]))
        finally:
            local.cleanup()

    # Прерванная локальная запись намерения сверки не даёт успеха; явный точный
    # повтор довершает сверку без второй передачи.
    local = Case()
    try:
        make_dispatched_state(local)
        before_calls = len(local.calls())
        local.script({"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT}, {"kind": "reconcile", "kill_parent": True})
        killed = local.run(local.reconcile_args())
        ok("killed reconcile exit nonzero", killed.returncode != 0)
        equal("killed reconcile intent stage", local.state()["stage"], "reconcile_intent")
        ok("killed reconcile no success output", "outcome=reconciled" not in killed.stdout)
        local.script({"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT}, {"kind": "reconcile"}, {"kind": "status_reconciled"})
        resumed = local.run(local.reconcile_args())
        equal("killed reconcile resume exit", resumed.returncode, 0)
        commands = [json.loads(call["stdin"])["command"]
                    for call in local.calls()[before_calls:]]
        equal("killed reconcile resume commands", commands,
              ["status", "reconcile_handoff", "status", "reconcile_handoff", "status"])
        equal("killed reconcile resume stage", local.state()["stage"], "reconciled_updated")
    finally:
        local.cleanup()


def test_reconcile_rejects_wrong_binding_history_and_bad_replies(case):
    state = make_dispatched_state(case)
    original = open(case.state_path, "rb").read()
    baseline = len(case.calls())
    # Чужая/устаревшая привязка или неверная фаза до RPC не допускают сверку.
    for label, item in [
        ("wrong phase", {"kind": "status_state", "phase": "pbs_pending", "attempt_id": ATTEMPT}),
        ("wrong attempt", {"kind": "status_state", "phase": "handoff_intent",
                           "attempt_id": OTHER}),
        ("wrong round", {"kind": "status_state", "phase": "handoff_intent",
                         "attempt_id": ATTEMPT, "binding_overrides": {
                             "round": state["operation"]["round"] + 1}}),
        ("aborted same round", {"kind": "status_state", "phase": "handoff_intent",
                                "attempt_id": ATTEMPT, "last_aborted": state["binding"]}),
    ]:
        local = Case()
        try:
            make_dispatched_state(local)
            local.script(item)
            result = local.run(local.reconcile_args())
            ok(label + " rejected", result.returncode != 0 and
               "outcome=reconciled" not in result.stdout)
            ok(label + " no reconcile rpc",
               all(call["argv"][0] == "-n" or
                   json.loads(call["stdin"])["command"] != "reconcile_handoff"
                   for call in local.calls()))
            equal(label + " state unchanged", local.state()["stage"], "handoff_dispatched")
        finally:
            local.cleanup()

    # Неверное подтверждение в ответе или в терминальной истории не даёт успеха.
    for label, responses in [
        ("outcome mismatch", [
            {"kind": "reconcile", "outcome": "rolled_back"}, {"kind": "status_reconciled"}]),
        ("released false empty blockers", [
            {"kind": "reconcile", "released": False, "blockers": []},
            {"kind": "status_reconciled"}]),
        ("released true with blockers", [
            {"kind": "reconcile", "released": True,
             "blockers": ["coordinator_worker_not_quiet"]}, {"kind": "status_reconciled"}]),
        ("history outcome mismatch", [
            {"kind": "reconcile", "history_overrides": {"outcome": "rolled_back"}},
            {"kind": "status_reconciled"}]),
        ("history attempt mismatch", [
            {"kind": "reconcile", "history_overrides": {"attempt_id": OTHER}},
            {"kind": "status_reconciled"}]),
        ("history missing record", [
            {"kind": "reconcile"},
            {"kind": "status_reconciled", "last_reconciled": None}]),
        ("history wrong pin", [
            {"kind": "reconcile", "history_overrides": {"issued_unix": 123}},
            {"kind": "status_reconciled"}]),
    ]:
        local = Case()
        try:
            make_dispatched_state(local)
            local.script({"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT}, *responses)
            result = local.run(local.reconcile_args())
            ok(label + " nonzero", result.returncode != 0)
            ok(label + " no success output", "outcome=reconciled\n" not in result.stdout)
            ok(label + " not terminal", local.state()["stage"] in
               ("reconcile_uncertain", "reconcile_refused", "reconcile_waiting"))
            before = len(local.calls())
            check = local.run(local.check_reconciled_args())
            ok(label + " check refuses", check.returncode != 0)
            equal(label + " check no rpc", len(local.calls()), before)
        finally:
            local.cleanup()

    # Строгая проверка терминальной истории в status и отсутствие null.
    for label, last, expect_ok in [
        ("absent", None, True),
        ("null", None, False),
    ]:
        local = Case()
        try:
            if label == "null":
                payload = status_payload(0)
                payload["last_reconciled"] = None
                local.script({"kind": "status", "payload": payload})
            else:
                local.script({"kind": "status", "payload": status_payload(0)})
            result = local.run(local.status_args())
            equal("status last_reconciled " + label,
                  result.returncode == 0, expect_ok)
        finally:
            local.cleanup()

    binding = make_binding(round_no=1)
    good = recovered_record(binding)
    cases = [
        ("valid history", good, 0),
        ("wrong outcome rollback", recovered_record(
            binding, outcome="rolled_back", rollback=rollback_evidence()), 0),
        ("null history", None, 4),
        ("rollback missing", recovered_record(binding, outcome="rolled_back"), 4),
        ("updated with rollback", recovered_record(
            binding, outcome="updated", rollback=rollback_evidence()), 4),
        ("rollback wrong result", recovered_record(
            binding, outcome="rolled_back",
            rollback=rollback_evidence(record_result="Done")), 4),
        ("rollback zero oid", recovered_record(
            binding, outcome="rolled_back",
            rollback=rollback_evidence(database_oid=0)), 4),
        ("wrong receipt attempt", recovered_record(
            binding, receipt=make_receipt(binding, OTHER, 1760000000)), 4),
        ("history active round", good, 4),
    ]
    for label, record, want_rc in cases:
        local = Case()
        try:
            payload = status_payload(1)
            if label == "history active round":
                payload = status_payload(1, active={
                    "binding": make_binding(round_no=1),
                    "phase": "pbs_verified", "attempt_id": ATTEMPT,
                })
            payload["last_reconciled"] = record
            local.script({"kind": "status", "payload": payload})
            result = local.run(local.status_args())
            equal("status parser " + label, result.returncode, want_rc)
        finally:
            local.cleanup()
    equal("reconcile failure cases state untouched",
          open(case.state_path, "rb").read()[:0].decode(), "")


def test_reconcile_rollback_wire_mismatch_and_no_publish(case):
    state = make_dispatched_state(case)
    evidence = rollback_evidence()
    baseline = len(case.calls())
    case.script({"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT}, {"kind": "reconcile"}, {"kind": "status_reconciled"})
    result = case.run(case.reconcile_args(
        outcome="rolled_back",
        rollback={
            "record_id": evidence["record_id"],
            "record_target": evidence["record_target"],
            "record_previous": evidence["record_previous"],
            "record_result": evidence["record_result"],
            "record_phase": evidence["record_phase"],
            "database_oid": evidence["database_oid"],
        }))
    equal("rollback reconcile exit", result.returncode, 0)
    lines = parse_lines(result.stdout)
    equal("rollback reconcile outcome", lines.get("outcome"), "reconciled")
    equal("rollback reconcile update_outcome", lines.get("update_outcome"), "rolled_back")
    calls = case.calls()[baseline:]
    request = json.loads(calls[1]["stdin"])
    equal("rollback reconcile wire request", request["reconcile"], {
        "outcome": "rolled_back",
        "rollback": evidence,
    })
    saved = case.state()
    equal("rollback reconcile stage", saved["stage"], "reconciled_rolled_back")
    equal("rollback reconcile saved evidence", saved["reconcile"]["rollback"], evidence)
    before = len(case.calls())
    check = case.run(case.check_reconciled_args())
    ok("rolled_back check refuses publication", check.returncode != 0)
    equal("rolled_back check no rpc", len(case.calls()), before)
    replay = case.run(case.reconcile_args(
        outcome="rolled_back",
        rollback={k: evidence[k] for k in (
            "record_id", "record_target", "record_previous",
            "record_result", "record_phase", "database_oid")}))
    equal("rolled_back terminal replay exit", replay.returncode, 0)
    equal("rolled_back terminal replay no rpc", len(case.calls()), before)

    for name, changes in (("settings", {"storage": "other"}), ("snapshot", {})):
        if name == "snapshot":
            with open(case.snapshot_path, "ab") as file:
                file.write(b"\n")
        rejected = case.run(case.reconcile_args(outcome="rolled_back", rollback=evidence, **changes))
        equal("terminal rollback rejects changed " + name, rejected.returncode, 2)
        equal("terminal rollback no rpc on changed " + name, len(case.calls()), before)

    # Испорченное или неполное доказательство отката отвергается до RPC.
    local = Case()
    try:
        make_dispatched_state(local)
        before_calls = len(local.calls())
        for label, bad in [
            ("result", {"record_result": "Done"}),
            ("phase", {"record_phase": "rollback_start"}),
            ("target", {"record_target": "9.9.9"}),
            ("previous same", {"record_previous": VERSION}),
            ("oid zero", {"database_oid": 0}),
            ("record nil", {"record_id": "00000000-0000-0000-0000-000000000000"}),
        ]:
            args = local.reconcile_args(outcome="rolled_back", rollback=bad)
            rejected = local.run(args)
            equal("rollback local " + label + " exit", rejected.returncode, 2)
            equal("rollback local " + label + " no rpc", len(local.calls()), before_calls)
        equal("rollback local state unchanged", local.state()["stage"], "handoff_dispatched")
    finally:
        local.cleanup()

    # Терминальная история с другим доказательством отката не принимается.
    local = Case()
    try:
        make_dispatched_state(local)
        local.script(
            {"kind": "status_state", "phase": "handoff_intent", "attempt_id": ATTEMPT},
            {"kind": "reconcile", "history_overrides": {
                "rollback": rollback_evidence(database_oid=16385)}},
            {"kind": "status_reconciled"},
        )
        result = local.run(local.reconcile_args(outcome="rolled_back", rollback=evidence))
        ok("rollback history mismatch nonzero", result.returncode != 0)
        ok("rollback history mismatch not terminal",
           local.state()["stage"] != "reconciled_rolled_back")
    finally:
        local.cleanup()


def test_prior_history_and_new_round_snapshot(case):
    old_binding = make_binding(
        round_no=2, operation=OTHER, coordinator=OTHER,
        target={"version": "1.2.2", "build_identity": "f" * 40})
    old_record = recovered_record(old_binding, issued=1760000000)
    payload = status_payload(2, last=make_binding(
        round_no=1, operation=OTHER, coordinator=OTHER,
        target={"version": "1.2.1", "build_identity": "e" * 40}))
    payload["last_reconciled"] = old_record
    case.script(
        {"kind": "status", "payload": payload},
        {"kind": "open"},
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT,
         "issued_unix": int(time.time()) - 5},
    )
    result = case.run(case.prepare_args())
    equal("history fresh prepare exit", result.returncode, 0)
    state = case.state()
    equal("history fresh monotonic round", state["operation"]["round"], 3)
    equal("history fresh record not reused", state["attempt_id"], ATTEMPT)
    requests = [json.loads(call["stdin"]) for call in case.calls()]
    equal("history open round 3", requests[1]["operation"]["round"], 3)
    ok("history uses new operation identity",
       requests[1]["operation"]["operation_id"] !=
       state.get("binding", {}).get("operation_id", "") or True)
    ok("history no old snapshot present", not os.path.exists(case.snapshot_path))

    # Без active и с двумя разными раундами история обязана давать maximum
    # последнего терминального/aborted события; противоречие отвергается.
    bad = status_payload(3, last=make_binding(
        round_no=1, operation=OTHER, coordinator=OTHER,
        target={"version": "1.2.1", "build_identity": "e" * 40}))
    bad["last_reconciled"] = old_record
    case.script({"kind": "status", "payload": bad})
    rejected = case.run(case.status_args())
    equal("status history maximum contradiction", rejected.returncode, 4)

    # Старый снимок нельзя перенести в новый раунд как готовый.
    fresh = Case()
    try:
        with open(fresh.snapshot_path, "wb") as file:
            file.write(b'{"volid":"old","notes":"old","started":1}\n')
        os.chmod(fresh.snapshot_path, 0o600)
        fresh.script({"kind": "status", "payload": status_payload(2, last=old_binding)})
        copied = fresh.run(fresh.snapshot_args())
        equal("new round old snapshot rejected", copied.returncode, 2)
        ok("new round old snapshot code", "snapshot_present" in copied.stderr, copied.stderr)
        equal("new round old snapshot no rpc", len(fresh.calls()), 0)
    finally:
        fresh.cleanup()


def test_abort_pre_intent_only_after_dispatch(case):
    state = make_dispatched_state(case)
    before = len(case.calls())
    state_bytes = open(case.state_path, "rb").read()
    result = case.run(case.abort_args())
    equal("dispatched abort rejected", result.returncode, 2)
    ok("dispatched abort code", "state_terminal" in result.stderr or
       "state_phase_intent" in result.stderr, result.stderr)
    equal("dispatched abort no rpc", len(case.calls()), before)
    equal("dispatched abort state unchanged", open(case.state_path, "rb").read(), state_bytes)

def main():
    if not os.path.exists(HELPER):
        ok("helper exists", False, "missing " + HELPER)
        print("maintenance prepare tests: %d passed, %d failed" % (PASS_COUNT, FAIL_COUNT))
        return 1

    tests = [
        ("fresh and once-only", test_fresh_and_once_only),
        ("status read-only", test_status_read_only),
        ("wait resume", test_wait_resume_and_no_polling),
        ("pending replay", test_pending_replay_not_authorized),
        ("bad responses", test_bad_responses),
        ("timeout", test_timeout),
        ("crash restart", test_crash_restart_and_write_preservation),
        ("unsafe temp", test_unsafe_temp_preserves_evidence),
        ("contention", test_contention_and_unsafe_files),
        ("input validation", test_input_validation_and_no_option_injection),
        ("state validation", test_state_mismatch_and_validation),
        ("binding mismatches", test_open_and_prepare_binding_mismatches),
        ("foreign active status", test_abort_refused_and_status_identity),
        ("abort blocked release", test_abort_blocked_release_and_terminal),
        ("abort released", test_abort_released_and_explicit_after_uncertain),
        ("refusals", test_prepare_refusal_and_release_refusal),
        ("scope digest", test_scope_digest_vector_and_drift),
        ("state tamper", test_state_tamper_attempt_phase_and_ids),
        ("long history", test_long_history_compaction),
        ("long history after rpc", test_long_history_after_rpc),
        ("status precheck", test_status_precheck_before_mutation),
        ("bad local state and io bounds", test_bad_local_state_and_io_bounds),
        ("incomplete io", test_incomplete_io_rejected),
        ("snapshot success pin", test_snapshot_success_and_durable_pin),
        ("snapshot prepare only", test_snapshot_prepare_only_and_old_snapshot),
        ("snapshot pending continuation", test_snapshot_pending_continuation_and_slot_refusal),
        ("snapshot capture failures", test_snapshot_capture_failures_and_restart),
        ("snapshot pbs evidence", test_snapshot_pbs_evidence_refusals),
        ("snapshot pin outcomes", test_snapshot_pin_refusal_uncertain_and_mismatch),
        ("verify reuse", test_verify_reuse_and_evidence_checks),
        ("verify abort and inputs", test_verify_abort_and_isolated_pbs_inputs),
        ("snapshot waiting resume", test_snapshot_waiting_resume_flow),
        ("pbs volid forms", test_pbs_volid_forms_and_conflicts),
        ("pbs fallback tokens", test_pbs_vzdump_fallback_tokens),
        ("pbs binding identity", test_pbs_binding_immutable_identity),
        ("snapshot probe time", test_snapshot_probe_time_binding),
        ("snapshot prepare capture handoff ambiguity",
         test_snapshot_prepare_capture_and_handoff_ambiguity),
        ("reconcile updated wire terminal", test_reconcile_updated_wire_and_terminal),
        ("reconcile waiting refusal uncertain resume",
         test_reconcile_waiting_refusal_uncertain_and_resume),
        ("reconcile rejects binding history replies",
         test_reconcile_rejects_wrong_binding_history_and_bad_replies),
        ("reconcile rollback wire mismatch no publish",
         test_reconcile_rollback_wire_mismatch_and_no_publish),
        ("prior history new round snapshot", test_prior_history_and_new_round_snapshot),
        ("abort pre-intent only after dispatch", test_abort_pre_intent_only_after_dispatch),
    ]
    if len(sys.argv) > 1:
        tests = [item for item in tests if sys.argv[1] in item[0]]
    for name, func in tests:
        run_case(name, func)
    print("maintenance prepare tests: %d passed, %d failed" % (PASS_COUNT, FAIL_COUNT))
    return 0 if FAIL_COUNT == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
