#!/usr/bin/env python3
# Изолированные проверки scripts/deploy/installer-maintenance.py: настоящий helper
# запускается с подменённым ssh в PATH; ни настоящие ssh, docker, хаб, сеть или
# прод-каталоги не используются. Все ответы синтетические и идут через stdin/stdout.
import contextlib
import fcntl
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


FAKE_SSH = r'''#!__PYTHON__
import fcntl, json, os, signal, sys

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

if kind == "raw":
    if "stdout_hex" in item:
        out = bytes.fromhex(item["stdout_hex"])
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
            for key, value in (item.get("binding_overrides") or {}).items():
                binding[key] = value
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
                for key, value in (item.get("binding_overrides") or {}).items():
                    binding[key] = value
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
    text = plain(body) + item.get("suffix", "\n")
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
        "binding": {
            "installation_id": INSTALL,
            "operation_id": OTHER,
            "round": 0,
            "coordinator_id": OTHER,
            "coordinator_generation": OTHER,
            "carrier_id": CARRIER,
            "restore_generation": RESTORE,
            "members": [{"machine_id": CARRIER, "role": "carrier", "admission_generation": 1}],
            "scope_digest": "ab" * 32,
            "target": {"version": VERSION, "build_identity": BUILD},
        },
        "phase": "bound",
        "attempt_id": None,
    })})
    invalid = case.run(case.status_args())
    equal("status contradictory round exit uncertain", invalid.returncode, 4)
    ok("status contradictory response invalid", "response_invalid" in invalid.stdout, invalid.stdout)


def test_wait_resume_and_no_polling(case):
    case.script(
        {"kind": "status", "payload": status_payload(2, last={
            "installation_id": INSTALL,
            "operation_id": OTHER,
            "round": 2,
            "coordinator_id": OTHER,
            "coordinator_generation": OTHER,
            "carrier_id": CARRIER,
            "restore_generation": RESTORE,
            "members": [{"machine_id": CARRIER, "role": "carrier", "admission_generation": 1}],
            "scope_digest": "cd" * 32,
            "target": {"version": "1.2.2", "build_identity": "f" * 40},
        })},
        {"kind": "open"},
        {"kind": "prepare_waiting", "blockers": ["coordinator_pending_starts", "coordinator_worker_not_quiet"]},
        {"kind": "prepare_waiting", "blockers": ["coordinator_worker_not_quiet"]},
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT, "issued_unix": 1760000999},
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
    second = case.run(case.prepare_args())
    equal("wait recheck exit 3", second.returncode, 3)
    equal("wait recheck blockers", parse_lines(second.stdout).get("blockers"),
          "coordinator_worker_not_quiet")
    third = case.run(case.prepare_args())
    equal("wait prepared exit 0", third.returncode, 0)
    equal("wait prepared outcome", parse_lines(third.stdout).get("outcome"), "prepared")
    calls = case.calls()
    requests = [json.loads(call["stdin"]) for call in calls]
    equal("resume no extra status/open", [r["command"] for r in requests],
          ["status", "open", "prepare_pbs_snapshot", "prepare_pbs_snapshot", "prepare_pbs_snapshot"])
    operations = [r["operation"] for r in requests[1:]]
    ok("resume same operation binding fields", all(op == operations[0] for op in operations))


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
        {"kind": "prepare_prepared", "attempt_id": ATTEMPT},
    )
    first = case.run(case.prepare_args())
    equal("wait setup exit", first.returncode, 3)
    before = open(case.state_path, "rb").read()
    calls = len(case.calls())
    outside = os.path.join(case.root, "outside")
    with open(outside, "w", encoding="utf-8") as file:
        file.write("unchanged")
    os.symlink(outside, case.temp_path)
    result = case.run(case.prepare_args())
    equal("unsafe temp write rejected", result.returncode, 2)
    ok("unsafe temp code", "state_unsafe" in result.stderr or "state_write_failed" in result.stderr,
       result.stderr)
    equal("unsafe temp no rpc", len(case.calls()), calls)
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


def make_waiting_state(case):
    case.script(
        {"kind": "status", "payload": status_payload(0)},
        {"kind": "open"},
        {"kind": "prepare_waiting", "blockers": ["coordinator_worker_not_quiet"]},
    )
    result = case.run(case.prepare_args())
    equal("waiting setup", result.returncode, 3)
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
    for name, override in [
        ("members", {"members": [{"machine_id": OTHER, "role": "carrier", "admission_generation": 8}]}),
        ("scope", {"scope_digest": "cd" * 31}),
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
    variants = [
        ("restore", {"restore_generation": OTHER}),
        ("round", {"round": 9}),
        ("build", {"target": {"version": VERSION, "build_identity": "f" * 40}}),
        ("members", {"members": [{"machine_id": CARRIER, "role": "carrier", "admission_generation": 8}]}),
        ("scope", {"scope_digest": "cd" * 32}),
    ]
    # Prepare response with a changed binding field.
    for name, override in variants:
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


def test_abort_refused_and_status_identity(case):
    # Свежий status с активной операцией не даёт начать новый раунд.
    case.script({"kind": "status", "payload": status_payload(0, active={
        "binding": {
            "installation_id": INSTALL,
            "operation_id": OTHER,
            "round": 1,
            "coordinator_id": OTHER,
            "coordinator_generation": OTHER,
            "carrier_id": CARRIER,
            "restore_generation": RESTORE,
            "members": [{"machine_id": CARRIER, "role": "carrier", "admission_generation": 1}],
            "scope_digest": "ab" * 32,
            "target": {"version": VERSION, "build_identity": BUILD},
        },
        "phase": "bound",
        "attempt_id": None,
    })})
    # maximum_round=0 противоречит активному раунду 1 — это негодный ответ.
    invalid = case.run(case.prepare_args())
    equal("active invalid status uncertain", invalid.returncode, 4)
    ok("active invalid no state", not os.path.exists(case.state_path))
    # Валидный активный статус: helper не усыновляет чужую операцию.
    case.script({"kind": "status", "payload": status_payload(1, active={
        "binding": {
            "installation_id": INSTALL,
            "operation_id": OTHER,
            "round": 1,
            "coordinator_id": OTHER,
            "coordinator_generation": OTHER,
            "carrier_id": CARRIER,
            "restore_generation": RESTORE,
            "members": [{"machine_id": CARRIER, "role": "carrier", "admission_generation": 1}],
            "scope_digest": "ab" * 32,
            "target": {"version": VERSION, "build_identity": BUILD},
        },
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
    # Запись вне release: блокирующий abort сохраняется как last_aborted.
    case.script({"kind": "abort", "released": False, "blockers": ["coordinator_pending_starts"]})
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
    abort_call = case.calls()[-1]
    abort_req = json.loads(abort_call["stdin"])
    equal("abort command", abort_req["command"], "abort")
    waiting_req = json.loads(case.calls()[1]["stdin"])
    abort_calls = len(case.calls())

    # Статус перед release: активная операция — release опасен, состояние не меняется.
    case.script({"kind": "status", "payload": status_payload(round_no, active={
        "binding": binding, "phase": "bound", "attempt_id": None,
    })})
    active = case.run(case.release_args())
    equal("release while active refused", active.returncode, 2)
    ok("release active code", "release_active_operation" in active.stderr, active.stderr)
    equal("release active only status call", len(case.calls()) - abort_calls, 1)
    ok("release active state preserved", case.state()["stage"] == "aborted_blocked")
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
    case.add({"kind": "abort", "released": True})
    aborted = case.run(case.abort_args())
    equal("abort released exit 0", aborted.returncode, 0)
    lines = parse_lines(aborted.stdout)
    equal("abort released outcome", lines.get("outcome"), "aborted")
    equal("abort released yes", lines.get("released"), "yes")
    equal("abort released stage", case.state()["stage"], "aborted_released")
    calls = len(case.calls())
    again = case.run(case.abort_args())
    equal("repeat abort rejected", again.returncode, 2)
    ok("repeat abort terminal", "state_terminal" in again.stderr, again.stderr)
    equal("repeat abort no rpc", len(case.calls()), calls)
    release_after = case.run(case.release_args())
    equal("release after released abort rejected", release_after.returncode, 2)
    equal("release after released abort no rpc", len(case.calls()), calls)

    # После неопределённого prepare автоматического abort нет; явный abort возможен.
    local = Case()
    try:
        local.script(
            {"kind": "status", "payload": status_payload(0)},
            {"kind": "open"},
            {"kind": "raw", "stdout": "{", "exit": 0},
        )
        equal("uncertain setup exit", local.run(local.prepare_args()).returncode, 4)
        equal("uncertain setup no auto abort", len(local.calls()), 3)
        local.add({"kind": "abort", "released": True})
        explicit = local.run(local.abort_args())
        equal("explicit abort after uncertain exit", explicit.returncode, 0)
        equal("explicit abort stage", local.state()["stage"], "aborted_released")
        equal("explicit abort sent abort", json.loads(local.calls()[-1]["stdin"])["command"], "abort")
    finally:
        local.cleanup()

    # Испорченный ответ abort не даёт release и не повторяется автоматически.
    local = Case()
    try:
        make_waiting_state(local)
        local.script({"kind": "abort", "released": True, "binding_overrides": {"round": 99}})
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
    case.add({"kind": "error", "error_kind": "refused", "code": "coordinator_binding_mismatch"})
    refused = case.run(case.prepare_args())
    equal("prepare refused exit 1", refused.returncode, 1)
    lines = parse_lines(refused.stdout)
    equal("prepare refused outcome", lines.get("outcome"), "refused")
    equal("prepare refused code", lines.get("code"), "coordinator_binding_mismatch")
    equal("prepare refused stage", case.state()["stage"], "prepare_refused")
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
    ]
    for name, func in tests:
        run_case(name, func)
    print("maintenance prepare tests: %d passed, %d failed" % (PASS_COUNT, FAIL_COUNT))
    return 0 if FAIL_COUNT == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
