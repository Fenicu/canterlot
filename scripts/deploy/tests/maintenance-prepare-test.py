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
STATE_NAME = "maintenance-prepare.json"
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


def load_helper_module():
    spec = importlib.util.spec_from_file_location("installer_maintenance_test", HELPER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


FAKE_SSH = r'''#!__PYTHON__
import fcntl, hashlib, json, os, signal, sys, uuid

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
elif kind == "status":
    body = {"version": 1, "request_id": request_id, "ok": True,
            "result": {"outcome": "status", "payload": item["payload"]}}
    out = None
    err = item.get("stderr", "").encode("utf-8")
    rc = None
elif kind in ("open", "prepare_prepared", "prepare_waiting", "prepare_pending",
              "abort", "release", "error"):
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
else:
    raise SystemExit("bad fake response kind: " + kind)

if kind != "raw":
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
            elif outcome in ("aborted", "release_result") and not payload.get("released"):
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
            timeout=20,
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
    ]
    for name, func in tests:
        run_case(name, func)
    print("maintenance prepare tests: %d passed, %d failed" % (PASS_COUNT, FAIL_COUNT))
    return 0 if FAIL_COUNT == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
