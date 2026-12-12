#!/usr/bin/env python3
"""Самодостаточные проверки раздельного runner'а: без Docker, ssh, сети и настоящих задач.

Каждый случай строит синтетическую рабочую копию в приватном временном каталоге, кладёт
рядом подменные docker/ssh и запускает runner.py как отдельный процесс. Настоящие образы,
демоны, псевдонимы ssh и пути пользователя не участвуют.
"""
from __future__ import annotations

import base64
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent

CANDIDATE_VERSION = "1.73.1"
PREVIOUS_VERSION = "1.72.1"
PREPARE_ID = "11111111-2222-4333-8444-555555555555"
MATRIX = [
    "fresh_bootstrap", "signin_link", "proxy_ok_worker_egress_blocked", "turn_claude",
    "turn_codex", "turn_opencode", "turn_pi", "isolated_accept", "codex_read_only_refused",
    "dictation_live_and_final", "worker_restart_mid_turn", "compose_down_with_hub",
    "restart_keeps_logins", "uid_change", "offline_first_start", "partial_loss_hub_etc",
    "partial_loss_pg_secret", "origin_change", "update_between_releases",
    "update_retry_after_failure", "updater_between_releases",
    "updater_restores_on_init_failure", "updater_no_restore_after_migrations",
    "updater_cross_version",
]
NAMES = ("hub", "web", "worker", "speech", "updater")
RUNNER_FILES = ("runner.py", "runner.sh", "runner-speech/Dockerfile", "runner-speech/build.sh",
                "runner-speech/espeak-ng.py")


def image_id(text: str) -> str:
    return "sha256:" + hashlib.sha256(text.encode()).hexdigest()


CANDIDATE = {name: {"id": image_id("candidate-" + name)} for name in NAMES}
PREVIOUS = {name: {"id": image_id("previous-" + name)} for name in NAMES}
SPEECH_IMAGE = image_id("speech-helper-image")
HELPER_DAEMON = hashlib.sha256(b"local-daemon").hexdigest()
RUNNER_DAEMON = hashlib.sha256(b"runner-daemon").hexdigest()
OTHER_DAEMON = hashlib.sha256(b"other-daemon").hexdigest()


FAKE_TOOLS = r'''#!/usr/bin/env python3
import io, json, os, shlex, sys, tarfile, wave
from pathlib import Path

role, argv = sys.argv[1], sys.argv[2:]
state = json.loads(Path(os.environ["FAKE_DOCKER_STATE"]).read_text())

def labels(image):
    return state["images"].get(image, {}).get("labels", {})

if role == "docker":
    if argv[:1] == ["info"]:
        if os.environ.get("FAKE_DAEMON_EMPTY") == "1":
            sys.exit(0)
        if os.environ.get("FAKE_DAEMON_UUID") == "1":
            print("12345678-1234-4234-8234-123456789abc")
        else:
            print(os.environ.get("FAKE_DAEMON_ID", state["daemon"]))
        sys.exit(0)
    if argv[:1] == ["version"]:
        print(json.dumps({"Server": {"Version": "29.10.1", "ApiVersion": "1.57"}}))
        sys.exit(0)
    if argv[:2] == ["compose", "version"]:
        print("5.8.1")
        sys.exit(0)
    if argv[:2] == ["ps", "-a"] and "--format" in argv:
        for row in state.get("containers", []):
            print(f"{row['id']}|{row['name']}")
        sys.exit(0)
    if argv[:2] == ["ps", "-aq"]:
        wanted = set()
        for index, item in enumerate(argv):
            if item == "--filter" and argv[index + 1].startswith("label="):
                key, value = argv[index + 1][len("label="):].split("=", 1)
                wanted.update(row["id"] for row in state.get("containers", [])
                              if row.get("labels", {}).get(key) == value)
        for item in sorted(wanted):
            print(item)
        sys.exit(0)
    if argv[:2] == ["volume", "ls"]:
        wanted = {}
        for index, item in enumerate(argv):
            if item == "--filter" and argv[index + 1].startswith("label="):
                key, value = argv[index + 1][len("label="):].split("=", 1)
                wanted[key] = value
        for name, labels in sorted(state.get("volumes", {}).items()):
            if all(labels.get(key) == value for key, value in wanted.items()):
                print(name)
        sys.exit(0)
    if argv[:2] == ["network", "ls"]:
        wanted = {}
        for index, item in enumerate(argv):
            if item == "--filter" and argv[index + 1].startswith("label="):
                key, value = argv[index + 1][len("label="):].split("=", 1)
                wanted[key] = value
        for name, labels in sorted(state.get("networks", {}).items()):
            if all(labels.get(key) == value for key, value in wanted.items()):
                print(name)
        sys.exit(0)
    if argv[:2] == ["volume", "inspect"]:
        print(argv[-1] if argv[-1] in state.get("volumes", {}) else "no such volume",
              file=sys.stdout if argv[-1] in state.get("volumes", {}) else sys.stderr)
        sys.exit(0 if argv[-1] in state.get("volumes", {}) else 1)
    if argv[:2] == ["rm", "-f"]:
        wanted = set(argv[2:])
        before = len(state.get("containers", []))
        state["containers"] = [row for row in state.get("containers", [])
                               if row["id"] not in wanted]
        Path(os.environ["FAKE_DOCKER_STATE"]).write_text(json.dumps(state))
        sys.exit(0 if len(state["containers"]) != before else 1)
    if argv[:2] == ["volume", "rm"]:
        missing = [name for name in argv[2:] if name not in state.get("volumes", {})]
        for name in argv[2:]:
            state.get("volumes", {}).pop(name, None)
        Path(os.environ["FAKE_DOCKER_STATE"]).write_text(json.dumps(state))
        print("no such volume", file=sys.stderr)
        sys.exit(1 if missing else 0)
    if argv[:2] == ["network", "rm"]:
        missing = [name for name in argv[2:] if name not in state.get("networks", {})]
        for name in argv[2:]:
            state.get("networks", {}).pop(name, None)
        Path(os.environ["FAKE_DOCKER_STATE"]).write_text(json.dumps(state))
        print("no such network", file=sys.stderr)
        sys.exit(1 if missing else 0)
    if argv[:1] == ["rmi"]:
        missing = [name for name in argv[1:] if name not in state.get("tags", {})]
        for name in argv[1:]:
            state.get("tags", {}).pop(name, None)
        Path(os.environ["FAKE_DOCKER_STATE"]).write_text(json.dumps(state))
        print("no such image", file=sys.stderr)
        sys.exit(1 if missing else 0)
    if argv[:2] == ["image", "inspect"]:
        format_text = argv[argv.index("--format") + 1] if "--format" in argv else ""
        if "{{.Id}}" in format_text:
            ref = argv[-1]
            value = state.get("tags", {}).get(ref)
            if value is None:
                print("No such image", file=sys.stderr)
                sys.exit(1)
            print(value)
            sys.exit(0)
        ids = [item for item in argv if item.startswith("sha256:")]
        if any(item not in state["images"] for item in ids):
            print("No such image", file=sys.stderr)
            sys.exit(1)
        for item in ids:
            print(json.dumps({"Id": item, "Config": {"Labels": labels(item)}}))
        sys.exit(0)
    if argv[:1] == ["save"]:
        if os.environ.get("FAKE_SAVE_BROKEN") == "1":
            sys.stdout.buffer.write(b"not a tar archive")
            sys.exit(0)
        ids = [item for item in argv[1:] if item.startswith("sha256:")]
        manifest = []
        index = {"schemaVersion": 2,
                 "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": []}
        with tarfile.open(fileobj=sys.stdout.buffer, mode="w|") as tar:
            if os.environ.get("FAKE_SAVE_LARGE") == "1":
                blob = b"x" * (4 * 1024 * 1024)
                big = tarfile.TarInfo("blobs/sha256/big")
                big.size = len(blob)
                tar.addfile(big, io.BytesIO(blob))
            for item in ids:
                digest = item.split(":", 1)[1]
                body = b"config-" + digest.encode()
                info = tarfile.TarInfo("blobs/sha256/" + digest)
                info.size = len(body)
                tar.addfile(info, io.BytesIO(body))
                layer = b"layer"
                layer_info = tarfile.TarInfo("blobs/sha256/layer-" + digest[:8])
                layer_info.size = len(layer)
                tar.addfile(layer_info, io.BytesIO(layer))
                manifest.append({"Config": "blobs/sha256/" + digest,
                                 "RepoTags": ["canterlot-aio:" + digest[:6]],
                                 "Layers": ["blobs/sha256/layer-" + digest[:8]]})
                index["manifests"].append({
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": "sha256:" + digest, "size": len(body),
                    "annotations": {
                        "org.opencontainers.image.ref.name": "canterlot-aio:" + digest[:6],
                        "io.containerd.image.name": "docker.io/canterlot-aio:" + digest[:6],
                        "org.opencontainers.image.title": "canterlot"}})
            text = json.dumps(manifest).encode()
            info = tarfile.TarInfo("manifest.json")
            info.size = len(text)
            tar.addfile(info, io.BytesIO(text))
            legacy = {item.split(":", 1)[1][:12] + ":canterlot-aio": "latest" for item in ids}
            for name, value in (("index.json", index), ("repositories", legacy),
                                ("oci-layout", {"imageLayoutVersion": "1.0.0"})):
                body = json.dumps(value).encode()
                entry = tarfile.TarInfo(name)
                entry.size = len(body)
                tar.addfile(entry, io.BytesIO(body))
        sys.exit(0)
    if argv[:1] == ["run"]:
        log = os.environ.get("FAKE_DOCKER_RUN_LOG")
        if log:
            Path(log).write_text(json.dumps(argv))
        given = os.environ.get("FAKE_SPEECH_BYTES")
        if given is not None:
            sys.stdout.buffer.write(given.encode())
        else:
            buffer = io.BytesIO()
            with wave.open(buffer, "wb") as wav:
                wav.setnchannels(1)
                wav.setsampwidth(2)
                wav.setframerate(16000)
                wav.writeframes(b"\x00\x00" * 1600)
            sys.stdout.buffer.write(buffer.getvalue())
        sys.exit(0)
    print("fake docker: unsupported " + repr(argv), file=sys.stderr)
    sys.exit(3)

if role == "ssh":
    if "-G" in argv:
        print("host alias\nhostname 192.0.2.10\nuser operator\n")
        sys.exit(0)
    rest, index = [], 0
    while index < len(argv):
        item = argv[index]
        if item == "-o":
            index += 2
            continue
        if item.startswith("-"):
            index += 1
            continue
        rest = argv[index + 1:]
        break
    command = " ".join(rest)
    log = os.environ.get("FAKE_SSH_LOG")
    if log:
        with open(log, "a") as handle:
            handle.write(command + "\n")
    if command.startswith("docker info"):
        print(os.environ.get("FAKE_REMOTE_DAEMON", state["daemon"]))
        sys.exit(0)
    if command.startswith("docker image load"):
        if os.environ.get("FAKE_SSH_FAIL_LOAD") == "1":
            print("load refused", file=sys.stderr)
            sys.exit(1)
        data = sys.stdin.buffer.read()
        Path(os.environ["FAKE_SSH_TAR"]).write_bytes(data)
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:") as tar:
            manifest = json.load(tar.extractfile("manifest.json"))
        loaded = ["sha256:" + entry["Config"].rsplit("/", 1)[1] for entry in manifest]
        Path(os.environ["FAKE_SSH_STATE"]).write_text(json.dumps(loaded))
        print("Loaded image: " + " ".join(loaded))
        sys.exit(0)
    if "docker image inspect" in command:
        tokens = shlex.split(command)
        ids = [item for item in tokens if item.startswith("sha256:")]
        path = Path(os.environ["FAKE_SSH_STATE"])
        loaded = json.loads(path.read_text()) if path.exists() else []
        if os.environ.get("FAKE_SSH_DROP_ONE") == "1" and loaded:
            loaded = loaded[:-1]
        for item in ids:
            if item in loaded:
                print(json.dumps({"Id": item, "Config": {"Labels": labels(item)}}))
        sys.exit(0)
    print("fake ssh: unsupported " + command, file=sys.stderr)
    sys.exit(3)

sys.exit(4)
'''


FAKE_END_TO_END = r'''#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

here = Path(__file__).resolve().parent
matrix = (here / "fake-matrix.txt").read_text().splitlines()
if "--list" in sys.argv[1:]:
    print("\n".join(matrix))
    raise SystemExit(0)

def option(name):
    args = sys.argv[1:]
    return args[args.index(name) + 1]

if os.environ.get("FAKE_E2E_SPEAK") == "1":
    import subprocess, tempfile
    with tempfile.TemporaryDirectory() as directory:
        subprocess.run(["espeak-ng", "-v", "ru", "-w", directory + "/clip.wav",
                        "проверка речи"], check=True)
images = json.loads(Path(option("--images")).read_text())
previous = json.loads(Path(option("--previous-images")).read_text())
selected = []
args = sys.argv[1:]
for index, item in enumerate(args):
    if item == "--case":
        selected.append(args[index + 1])
mode = os.environ.get("FAKE_E2E_MODE", "ok")
jobs = int(option("--jobs")) if "--jobs" in sys.argv[1:] else 1
details = {"migration": True, "from_schema": 180, "to_schema": 181}
if mode == "na_good":
    details = {"migration": False, "from_schema": 180, "to_schema": 180}
if mode == "na_missing":
    details = {"migration": False}
if mode == "na_bool":
    details = {"migration": False, "from_schema": True, "to_schema": True}
if mode == "na_string":
    details = {"migration": False, "from_schema": "180", "to_schema": "180"}
if mode == "na_zero":
    details = {"migration": False, "from_schema": 0, "to_schema": 0}
cases = []
for name in selected:
    entry = {"name": name, "status": "passed", "duration_seconds": 0.0}
    if name in ("update_between_releases", "update_retry_after_failure"):
        entry["details"] = dict(details)
    if name == "update_retry_after_failure" and mode.startswith("na_"):
        entry = {"name": name, "status": "not_applicable",
                 "reason": "no migration to fail", "duration_seconds": 0.0,
                 "details": dict(details)}
    cases.append(entry)
report = {"started_at": "2026-12-12T00:00:00Z", "images": images,
          "previous_images": previous, "selected": selected, "allowed_skips": [],
          "ok": True, "cases": cases, "duration_seconds": 0.0}
path = Path(option("--report"))
path.parent.mkdir(parents=True, exist_ok=True)


def write_ledger(jobs, cleanup, *, status="cleaned", ok=True):
    import importlib.util
    spec = importlib.util.spec_from_file_location("fake_ownership", here / "ownership.py")
    own = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(own)
    base = "0123456789abcdef"
    tmpdir = Path(os.environ.get("TMPDIR") or "/tmp").resolve()
    data = own.new_header(report=path, base_nonce=base, jobs=jobs,
                          images_sha256="a" * 64, previous_images_sha256=None,
                          tmpdir=tmpdir)
    data["parent"]["pid"] = int(os.environ.get("FAKE_E2E_LEDGER_PID", "99999999"))
    data["parent"]["pid_start"] = os.environ.get("FAKE_E2E_LEDGER_PID_START") or None
    worker = own.new_worker(
        data, index=0, nonce=base + "00", group="main",
        work=tmpdir / f"aio-test-e2e.{base}00.work",
        ports=[41500, 41501, 41502], registry_port=41509,
        subnets=["172.30.229.0/24"])
    worker["cases"] = selected[:1] or ["fresh_bootstrap"]
    own.add_worker(data, worker)
    data["status"] = status
    data["ok"] = ok
    data["cleanup"] = cleanup
    own.atomic_write_json(own.path_for(path), data)


if os.environ.get("FAKE_E2E_CANCEL") == "1":
    write_ledger(jobs, None, status="running", ok=False)
    import signal
    os.kill(os.getppid(), signal.SIGTERM)
    raise SystemExit(0)

proof = (jobs > 1 or "--require-cleanup" in sys.argv[1:]
         or os.environ.get("FAKE_E2E_FORCE_PARALLEL_REPORT") == "1")
cleanup = {"ok": True, "errors": [], "remaining": {}, "removed": {"projects": []}}
if mode == "cleanup_fail":
    cleanup = {"ok": False, "errors": ["project teardown failed"],
               "remaining": {"containers": ["stuck"]}, "removed": {}}
if proof:
    report.update({"jobs": jobs, "cleanup": cleanup, "workers": [{
        "index": 0, "group": "main", "nonce": "0123456789abcdef00",
        "cases": selected or ["fresh_bootstrap"], "complete": True}]})
    report["ok"] = report["ok"] and cleanup["ok"]
if mode == "skip":
    report["cases"][0]["status"] = "skipped"
    report["cases"][0]["reason"] = "not installed"
    report["ok"] = False
if mode == "not_ok":
    report["ok"] = False
if mode == "seam":
    report["test_seams"] = 1
if mode == "wrong_images":
    report["images"] = {"hub": {"id": "sha256:" + "0" * 64}}
if mode == "missing":
    report["cases"].pop()
path.write_text(json.dumps(report, indent=1) + "\n")
if proof and os.environ.get("FAKE_E2E_NO_OWNERSHIP") != "1":
    status = "cleaned" if cleanup["ok"] else "failed"
    if mode == "ownership":
        status = "kept"
    write_ledger(jobs, cleanup, status=status, ok=cleanup["ok"])
if os.environ.get("FAKE_E2E_DRIVE_SPEECH"):
    import importlib.util
    spec = importlib.util.spec_from_file_location(
        "drive", os.environ["FAKE_E2E_DRIVE_SPEECH"])
    drive = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(drive)
    speech = drive.synthesize_speech("проверка речи")
    if not speech:
        raise SystemExit("drive.synthesize_speech returned no samples")
    out = os.environ.get("FAKE_E2E_DRIVE_OUT")
    if out:
        Path(out).write_text(str(len(speech)))
raise SystemExit(0 if report["ok"] else 1)
'''


def tree(root: Path) -> None:
    for relative in RUNNER_FILES:
        source = HERE / relative
        target = root / "scripts/compose-e2e" / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, target)
    # Подставной run.sh строит настоящий заголовок владения: проверка восстановления
    # разбирает его тем же ownership.py, что и настоящий стенд.
    shutil.copy2(HERE / "ownership.py", root / "scripts/compose-e2e/ownership.py")


class Fixture:
    def __init__(self, base: Path, *, candidate_labels: dict | None = None,
                 previous_labels: dict | None = None,
                 candidate_version: str = CANDIDATE_VERSION):
        self.base = base
        self.root = base / "checkout"
        self.root.mkdir()
        (self.root / ".superpowers/deploy").mkdir(parents=True)
        (self.root / ".gitignore").write_text("/.superpowers/\n")
        self.state = base / "state"
        self.state.mkdir()
        self.home = base / "home"
        self.home.mkdir()
        self.tools = base / "tools"
        self.tools.mkdir()
        self.worker_state = base / "worker"
        self.worker_state.mkdir()
        self.work = base / "work"
        self.work.mkdir()
        (self.root / "scripts/compose-e2e").mkdir(parents=True)
        tree(self.root)
        (self.root / "Cargo.toml").write_text('[workspace.package]\nversion = "%s"\n'
                                              % candidate_version)
        (self.root / "web").mkdir()
        (self.root / "web/package.json").write_text('{"version": "%s"}\n' % candidate_version)
        (self.root / "scripts/compose-e2e/run.sh").write_text(
            '#!/usr/bin/env bash\nexec python3 -B "$(dirname "$0")/fake-e2e.py" "$@"\n')
        (self.root / "scripts/compose-e2e/fake-e2e.py").write_text(FAKE_END_TO_END)
        (self.root / "scripts/compose-e2e/fake-matrix.txt").write_text("\n".join(MATRIX) + "\n")
        self.git("init", "-q")
        self.git("config", "user.email", "runner@example.invalid")
        self.git("config", "user.name", "runner test")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "fixture")
        self.sha = self.git("rev-parse", "HEAD").strip()
        labels = {}
        for name in NAMES:
            labels[CANDIDATE[name]["id"]] = {"labels": {
                "org.opencontainers.image.version": candidate_version,
                "org.opencontainers.image.revision": self.sha}}
            labels[PREVIOUS[name]["id"]] = {"labels": {
                "org.opencontainers.image.version": PREVIOUS_VERSION}}
        labels[SPEECH_IMAGE] = {"labels": {}}
        if candidate_labels:
            for image, update in candidate_labels.items():
                labels[image]["labels"].update(update)
        if previous_labels:
            for image, update in previous_labels.items():
                labels[image]["labels"].update(update)
        self.docker_state = self.state / "docker.json"
        self.docker_state.write_text(json.dumps({"daemon": HELPER_DAEMON,
                                                 "images": labels}))
        self.images_path = self.state / "images.json"
        self.images_path.write_text(json.dumps(CANDIDATE))
        self.previous_path = self.state / "previous.json"
        release_previous = {"_updater": True}
        for name in NAMES:
            release_previous[name] = {"id": PREVIOUS[name]["id"],
                                      "digest": "sha256:" + "a" * 64}
        self.previous_path.write_text(json.dumps(release_previous))
        self.ssh_tar = self.state / "remote.tar"
        self.ssh_state = self.state / "remote.json"
        self.inputs = 0
        self._tools()

    def git(self, *args: str) -> str:
        return subprocess.run(["git", "-C", str(self.root), *args], check=True,
                              capture_output=True, text=True).stdout

    def _tools(self) -> None:
        fake = self.tools / "fake-tools.py"
        fake.write_text(FAKE_TOOLS)
        for role in ("docker", "ssh"):
            wrapper = self.tools / role
            wrapper.write_text('#!/bin/sh\nexec python3 -B "%s" %s "$@"\n' % (fake, role))
            wrapper.chmod(0o755)
        espeak = self.tools / "espeak-ng"
        espeak.write_text("#!/bin/sh\nexit 0\n")
        espeak.chmod(0o755)

    def env(self, *, daemon: str = HELPER_DAEMON, remote: str = RUNNER_DAEMON,
            extra: dict | None = None, path: str | None = None) -> dict:
        environment = {key: value for key, value in os.environ.items()
                       if not key.startswith(("CANTERLOT_", "FAKE_", "DOCKER_",
                                              "XDG_STATE_HOME"))}
        environment.update({
            "HOME": str(self.home), "TMPDIR": str(self.base), "LC_ALL": "C",
            "PATH": str(self.tools) + ":" + os.environ.get("PATH", ""),
            "FAKE_DOCKER_STATE": str(self.docker_state), "FAKE_DAEMON_ID": daemon,
            "FAKE_REMOTE_DAEMON": remote, "FAKE_SSH_TAR": str(self.ssh_tar),
            "FAKE_SSH_STATE": str(self.ssh_state),
        })
        if path is not None:
            environment["PATH"] = path
        if extra:
            environment.update(extra)
        return environment

    def run_runner(self, args: list[str], *, cwd: Path | None = None,
                   daemon: str = HELPER_DAEMON, extra: dict | None = None,
                   path: str | None = None,
                   script_root: Path | None = None) -> subprocess.CompletedProcess:
        script = (script_root or self.root) / "scripts/compose-e2e/runner.py"
        return subprocess.run(
            [sys.executable, "-B", str(script), *args],
            cwd=str(cwd or self.root), env=self.env(daemon=daemon, extra=extra, path=path),
            capture_output=True, text=True, timeout=180)

    def input(self, out: Path | None = None, *, version: str = CANDIDATE_VERSION,
              rehearsal: bool = False, images: Path | None = None,
              previous: Path | None = None, sha: str | None = None) -> tuple[Path, subprocess.CompletedProcess]:
        if out is None:
            self.inputs += 1
            out = self.state / f"input-{self.inputs}.json"
        args = ["input", "--sha", sha or self.sha, "--version", version,
                "--prepare-id", PREPARE_ID, "--images", str(images or self.images_path),
                "--previous-images", str(previous or self.previous_path),
                "--out", str(out)]
        if rehearsal:
            args.append("--rehearsal")
        return out, self.run_runner(args)

    def job(self, name: str | None = None) -> tuple[str, Path]:
        job = name or str(uuid.uuid4())
        directory = self.base / "jobs" / "personal" / job
        directory.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(self.root, directory)
        return job, directory

    def run_part(self, input_path: Path, part: str, *, job: str | None = None,
                 daemon: str = HELPER_DAEMON, extra: dict | None = None,
                 path: str | None = None,
                 jobs: int = 2) -> tuple[str, Path, subprocess.CompletedProcess]:
        job, directory = self.job(job)
        raw = input_path.read_bytes()
        encoded = base64.b64encode(raw).decode()
        result = self.run_runner(
            ["run", "--input-b64", encoded, "--input-sha256",
             hashlib.sha256(raw).hexdigest(), "--part", part, "--jobs", str(jobs)],
            cwd=directory, daemon=daemon, extra=extra, path=path, script_root=directory)
        return job, directory, result

    def collect(self, job: str, directory: Path) -> Path:
        target = self.worker_state / "job-outputs" / job / ".compose-out"
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(directory / ".compose-out", target)
        config = self.worker_state / "worker.toml"
        config.write_text('data_dir = "%s"\n' % self.worker_state)
        return target

    def ledger(self, job: str, attempt: int = 1) -> Path:
        return (self.home / ".local/state/canterlot-compose-e2e"
                / job / str(attempt))

    def recover(self, input_path: Path | None, job: str, *, attempt: int = 1,
                check: bool = False, daemon: str = HELPER_DAEMON,
                input_sha: str | None = None,
                extra: dict | None = None) -> subprocess.CompletedProcess:
        args = ["recover"]
        if input_path is not None:
            args += ["--input", str(input_path)]
        else:
            args += ["--input-sha256", input_sha or ""]
        args += ["--job", job, "--attempt", str(attempt)]
        if check:
            args.append("--check")
        return self.run_runner(args, cwd=self.work, daemon=daemon, extra=extra,
                               script_root=REPO)

    def verify(self, input_path: Path, out: Path, *, core: str,
               updater: str | None = None, rehearsal: bool = False) -> subprocess.CompletedProcess:
        args = ["verify", "--input", str(input_path), "--from-job", core,
                "--out", str(out)]
        if updater:
            args += ["--updater-job", updater]
        if rehearsal:
            args.append("--rehearsal")
        return self.run_runner(args, cwd=self.work,
                               extra={"CANTERLOT_WORKER_CONFIG":
                                      str(self.worker_state / "worker.toml")})


class RunnerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.base = Path(tempfile.mkdtemp(prefix="compose-e2e-runner-test."))
        self.fixture = Fixture(self.base)

    def tearDown(self) -> None:
        shutil.rmtree(self.base, ignore_errors=True)

    def ok(self, result, what: str) -> None:
        if result.returncode != 0:
            self.fail(f"{what} failed ({result.returncode}):\n{result.stdout}\n{result.stderr}")

    def refuses(self, result, what: str, needle: str = "") -> None:
        if result.returncode == 0:
            self.fail(f"{what} was accepted:\n{result.stdout}\n{result.stderr}")
        if needle and needle not in (result.stdout + result.stderr):
            self.fail(f"{what} refused without {needle!r}:\n{result.stderr}")

    # --- вход ---

    def test_input_roundtrip_encode_and_immutability(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        payload = json.loads(path.read_text())
        self.assertEqual(payload["matrix"], MATRIX)
        self.assertEqual(payload["sha"], self.fixture.sha)
        self.assertEqual(sorted(payload["images"]), sorted(NAMES))
        self.assertEqual(payload["prepare_id"], PREPARE_ID)
        self.assertFalse(payload["rehearsal"])
        encoded = self.fixture.run_runner(["encode", "--input", str(path)])
        self.ok(encoded, "encode")
        self.assertEqual(len(encoded.stdout.rstrip("\n").splitlines()), 1)
        self.assertEqual(base64.b64decode(encoded.stdout.strip()), path.read_bytes())
        same = self.fixture.state / "same.json"
        _first, first = self.fixture.input(out=same)
        self.ok(first, "first input to the same path")
        _again, second = self.fixture.input(out=same)
        self.refuses(second, "a second input", "immutable")

    def test_input_refuses_dirty_wrong_sha_and_version(self) -> None:
        (self.fixture.root / "dirty.txt").write_text("x")
        _path, dirty = self.fixture.input()
        self.refuses(dirty, "a dirty checkout", "not clean")
        (self.fixture.root / "dirty.txt").unlink()
        _path, wrong_sha = self.fixture.input(sha="0" * 40)
        self.refuses(wrong_sha, "another sha", "HEAD")
        _path, wrong_version = self.fixture.input(version="9.9.9")
        self.refuses(wrong_version, "another version", "differ")
        inside = self.fixture.root / "input.json"
        _path, in_repo = self.fixture.input(out=inside)
        self.refuses(in_repo, "an input inside the checkout", "outside the checkout")
        self.assertFalse(inside.exists())

    def test_input_refuses_previous_without_updater(self) -> None:
        previous = dict(PREVIOUS)
        previous.pop("updater")
        path = self.fixture.state / "previous-no-updater.json"
        path.write_text(json.dumps(previous))
        _out, result = self.fixture.input(previous=path)
        self.refuses(result, "a previous release without the updater", "previous usual")
        without = json.loads(self.fixture.previous_path.read_text())
        without["_updater"] = False
        path.write_text(json.dumps(without))
        _out, result = self.fixture.input(previous=path)
        self.refuses(result, "a previous release marked without the updater", "previous usual")

    def test_input_allows_only_the_ignored_deploy_subtree(self) -> None:
        deploy = self.fixture.root / ".superpowers/deploy"
        path, result = self.fixture.input(out=deploy / "input.json")
        self.ok(result, "an input under .superpowers/deploy")
        self.assertTrue(path.is_file())
        self.assertEqual(self.fixture.git("status", "--porcelain").strip(), "")
        self.assertEqual(self.fixture.git("ls-files", "--", ".superpowers/deploy/input.json"), "")
        other = self.fixture.root / ".superpowers/other"
        other.mkdir()
        _path, result = self.fixture.input(out=other / "input.json")
        self.refuses(result, "an input outside the deploy subtree", "outside the checkout")
        traversed = self.fixture.root / ".superpowers/deploy/../input.json"
        _path, result = self.fixture.input(out=traversed)
        self.refuses(result, "a traversed input", "outside the checkout")
        outside = self.base / "outside"
        outside.mkdir()
        (deploy / "link").symlink_to(outside)
        _path, result = self.fixture.input(out=deploy / "link/input.json")
        self.refuses(result, "a symlinked directory", "symlink")
        tracked = deploy / "tracked.json"
        tracked.write_text("{}\n")
        self.fixture.git("add", "-f", ".superpowers/deploy/tracked.json")
        _path, result = self.fixture.input(out=tracked)
        self.refuses(result, "a tracked input path", "tracked by git")

    def test_input_rehearsal_records_flag_and_skips_version_tie(self) -> None:
        path, result = self.fixture.input(version="9.9.9", rehearsal=True)
        self.ok(result, "rehearsal input")
        self.assertTrue(json.loads(path.read_text())["rehearsal"])

    # --- прогон ---

    def test_run_core_success_writes_part_and_report(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        job, directory, run = self.fixture.run_part(path, "core")
        self.ok(run, "core run")
        out = directory / ".compose-out"
        part = json.loads((out / "part.json").read_text())
        report = json.loads((out / "report.json").read_text())
        self.assertEqual(part["job"], {"uuid": job, "attempt": 1, "dir": job})
        self.assertEqual(part["part"], "core")
        self.assertEqual(part["matrix"]["selected"], [n for n in MATRIX
                                                      if not n.startswith("updater_")])
        self.assertEqual(part["checkout"], {"head": self.fixture.sha, "clean": True,
                                           "toplevel": True})
        self.assertEqual(part["speech"], {"mode": "system", "image": None})
        self.assertEqual(part["images"]["after"]["candidate"], CANDIDATE)
        self.assertEqual(part["exit_code"], 0)
        self.assertEqual(part["jobs"], 2)
        self.assertEqual(report["selected"], part["matrix"]["selected"])
        self.assertTrue(report["ok"])

    def test_run_keeps_the_attempt_number_from_the_directory(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        job = str(uuid.uuid4())
        _job, directory, run = self.fixture.run_part(path, "core", job=job + "-2",
                                                     daemon=RUNNER_DAEMON)
        self.ok(run, "second attempt run")
        part = json.loads((directory / ".compose-out/part.json").read_text())
        self.assertEqual(part["job"], {"uuid": job, "attempt": 2, "dir": job + "-2"})
        self.fixture.collect(job, directory)
        updater_input, updater_result = self.fixture.input()
        self.ok(updater_result, "second input")
        updater, updater_dir, updater_run = self.fixture.run_part(updater_input, "updater")
        self.ok(updater_run, "updater")
        self.fixture.collect(updater, updater_dir)
        out = self.fixture.work / "verified.json"
        done = self.fixture.verify(updater_input, out, core=job, updater=updater)
        self.ok(done, "verify with an attempt")
        summary = json.loads(out.read_text())
        self.assertEqual(summary["jobs"]["core"]["attempt"], 2)

    def test_run_updater_and_all_parts(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        _job, directory, run = self.fixture.run_part(path, "updater")
        self.ok(run, "updater run")
        part = json.loads((directory / ".compose-out/part.json").read_text())
        self.assertEqual(part["matrix"]["selected"], [n for n in MATRIX
                                                      if n.startswith("updater_")])
        self.assertEqual(part["speech"], {"mode": "unused", "image": None})
        _job, directory, run = self.fixture.run_part(path, "all")
        self.ok(run, "all run")
        part = json.loads((directory / ".compose-out/part.json").read_text())
        self.assertEqual(part["matrix"]["selected"], MATRIX)

    def test_run_refuses_bad_input_seams_and_dirty_source(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        raw = path.read_bytes()
        encoded = base64.b64encode(raw).decode()
        job, directory = self.fixture.job()
        bad_hash = self.fixture.run_runner(
            ["run", "--input-b64", encoded, "--input-sha256", "0" * 64,
             "--part", "core"], cwd=directory,
            script_root=directory)
        self.refuses(bad_hash, "another input hash", "input-sha256")
        bad_b64 = self.fixture.run_runner(
            ["run", "--input-b64", "not base64!", "--input-sha256", "0" * 64,
             "--part", "core"], cwd=directory,
            script_root=directory)
        self.refuses(bad_b64, "malformed base64", "base64")
        api = self.fixture.run_runner(
            ["run", "--input-b64", encoded, "--input-sha256",
             hashlib.sha256(raw).hexdigest(), "--part", "core"],
            cwd=directory, extra={"DOCKER_API_VERSION": "1.56"},
            script_root=directory)
        self.refuses(api, "an API override", "DOCKER_API_VERSION")
        seam = self.fixture.run_runner(
            ["run", "--input-b64", encoded, "--input-sha256",
             hashlib.sha256(raw).hexdigest(), "--part", "core"],
            cwd=directory, extra={"CANTERLOT_GATE_TMPDIR": str(self.base)},
            script_root=directory)
        self.refuses(seam, "a test seam", "seam")
        (directory / "extra.txt").write_text("x")
        dirty = self.fixture.run_runner(
            ["run", "--input-b64", encoded, "--input-sha256",
             hashlib.sha256(raw).hexdigest(), "--part", "core"], cwd=directory,
            script_root=directory)
        self.refuses(dirty, "a dirty job checkout", "not clean")

    def test_run_uses_container_speech_without_system_engine(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        log = self.state_log()
        job, directory, run = self.fixture.run_part(
            path, "core", path=self.restricted_path(),
            extra={"CANTERLOT_E2E_ESPEAK_IMAGE": SPEECH_IMAGE,
                   "FAKE_DOCKER_RUN_LOG": str(log), "FAKE_E2E_SPEAK": "1"})
        self.ok(run, "container speech run")
        part = json.loads((directory / ".compose-out/part.json").read_text())
        self.assertEqual(part["speech"], {"mode": "container", "image": SPEECH_IMAGE})
        self.assertTrue(log.exists(), "the speech container never ran")

    def test_run_refuses_wrong_image_labels_and_newer_previous(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        self.fixture.docker_state.write_text(json.dumps({
            "daemon": HELPER_DAEMON,
            "images": {image: ({"labels": {"org.opencontainers.image.version": "9.9.9"}}
                               if image == CANDIDATE["hub"]["id"] else entry)
                       for image, entry in json.loads(
                           self.fixture.docker_state.read_text())["images"].items()}}))
        _job, directory, run = self.fixture.run_part(path, "core")
        self.refuses(run, "a wrongly labelled image", "version label")
        self.assertFalse((directory / ".compose-out").exists())
        self.setUp_state()
        changed = json.loads(self.fixture.docker_state.read_text())
        changed["images"][CANDIDATE["worker"]["id"]]["labels"][
            "org.opencontainers.image.revision"] = "b" * 40
        self.fixture.docker_state.write_text(json.dumps(changed))
        _job, _directory, run = self.fixture.run_part(path, "core")
        self.refuses(run, "a wrongly revisioned image", "revision")
        self.setUp_state()
        changed = json.loads(self.fixture.docker_state.read_text())
        changed["images"][PREVIOUS["worker"]["id"]]["labels"][
            "org.opencontainers.image.version"] = "1.72.0"
        self.fixture.docker_state.write_text(json.dumps(changed))
        _job, _directory, run = self.fixture.run_part(path, "core")
        self.refuses(run, "contradictory previous labels", "version labels differ")
        self.setUp_state()
        changed = json.loads(self.fixture.docker_state.read_text())
        for name in NAMES:
            changed["images"][PREVIOUS[name]["id"]]["labels"][
                "org.opencontainers.image.version"] = "2.0.0"
        self.fixture.docker_state.write_text(json.dumps(changed))
        _job, _directory, run = self.fixture.run_part(path, "core")
        self.refuses(run, "a newer previous release", "not older")

    def state_log(self) -> Path:
        return self.fixture.state / "docker-run.json"

    def restricted_path(self) -> str:
        only = self.base / ("only-" + uuid.uuid4().hex)
        only.mkdir()
        for tool in ("bash", "sh", "git", "python3", "dirname", "cat", "env", "uname",
                     "sed"):
            found = shutil.which(tool)
            if not found:
                self.skipTest(f"{tool} is not installed")
            os.symlink(found, only / tool)
        for tool in ("docker", "ssh"):
            os.symlink(self.fixture.tools / tool, only / tool)
        return str(only)

    def setUp_state(self) -> None:
        # Возвращает исходные метки после подмены в предыдущем случае.
        labels = {}
        for name in NAMES:
            labels[CANDIDATE[name]["id"]] = {"labels": {
                "org.opencontainers.image.version": CANDIDATE_VERSION,
                "org.opencontainers.image.revision": self.fixture.sha}}
            labels[PREVIOUS[name]["id"]] = {"labels": {
                "org.opencontainers.image.version": PREVIOUS_VERSION}}
        labels[SPEECH_IMAGE] = {"labels": {}}
        self.fixture.docker_state.write_text(json.dumps({"daemon": HELPER_DAEMON,
                                                         "images": labels}))

    # --- доставка ---

    def test_transfer_strips_tags_and_verifies_exact_ids(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        log = self.fixture.state / "ssh.log"
        done = self.fixture.run_runner(["transfer", "--input", str(path),
                                        "--host", "runner-a"],
                                       extra={"FAKE_SSH_LOG": str(log)})
        self.ok(done, "transfer")
        raw = self.fixture.ssh_tar.read_bytes()
        with tarfile.open(fileobj=__import__("io").BytesIO(raw), mode="r:") as tar:
            manifest = json.load(tar.extractfile("manifest.json"))
            index = json.load(tar.extractfile("index.json"))
            layout = json.load(tar.extractfile("oci-layout"))
            self.assertNotIn("repositories", tar.getnames())
        self.assertEqual(layout, {"imageLayoutVersion": "1.0.0"})
        self.assertTrue(manifest)
        for entry in manifest:
            self.assertIsNone(entry["RepoTags"])
        ids = {entry["Config"].rsplit("/", 1)[1] for entry in manifest}
        self.assertEqual(ids, {entry["id"].split(":", 1)[1]
                               for entry in list(CANDIDATE.values()) + list(PREVIOUS.values())})
        # Дескрипторы OCI не должны возвращать теги или имена ссылок при загрузке.
        self.assertEqual({entry["digest"].split(":", 1)[1] for entry in index["manifests"]}, ids)
        for entry in index["manifests"]:
            annotations = entry.get("annotations") or {}
            self.assertNotIn("org.opencontainers.image.ref.name", annotations)
            self.assertNotIn("io.containerd.image.name", annotations)
            self.assertEqual(annotations.get("org.opencontainers.image.title"), "canterlot")
        for digest in ids:
            self.assertNotIn(b"canterlot-aio:" + digest[:6].encode(), raw)
        loaded = json.loads(self.fixture.ssh_state.read_text())
        self.assertEqual(len(loaded), 10)
        commands = log.read_text().splitlines()
        loads = [line for line in commands if "image load" in line]
        self.assertEqual(loads, ["docker image load"])
        self.assertNotIn("-i", loads[0].split())

    def test_transfer_reaps_a_broken_stream_without_hanging(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        failed = self.fixture.run_runner(
            ["transfer", "--input", str(path), "--host", "runner-a"],
            extra={"FAKE_SSH_FAIL_LOAD": "1", "FAKE_SAVE_LARGE": "1"})
        self.refuses(failed, "a broken load", "docker image load")
        broken = self.fixture.run_runner(
            ["transfer", "--input", str(path), "--host", "runner-a"],
            extra={"FAKE_SAVE_BROKEN": "1"})
        self.refuses(broken, "a malformed archive", "docker image load")

    def test_probe_docker_accepts_uuid_and_refuses_empty(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        _job, directory, run = self.fixture.run_part(
            path, "core", extra={"FAKE_DAEMON_UUID": "1"})
        self.ok(run, "a UUID daemon id")
        part = json.loads((directory / ".compose-out/part.json").read_text())
        self.assertEqual(part["docker"]["id"], "12345678-1234-4234-8234-123456789abc")
        _job, _directory, run = self.fixture.run_part(
            path, "core", extra={"FAKE_DAEMON_EMPTY": "1"})
        self.refuses(run, "an empty daemon id", "no daemon id")

    def test_transfer_refusals(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        same = subprocess.run(
            [sys.executable, "-B", str(self.fixture.root / "scripts/compose-e2e/runner.py"),
             "transfer", "--input", str(path), "--host", "runner-a"],
            cwd=str(self.fixture.root),
            env=self.fixture.env(extra={"FAKE_REMOTE_DAEMON": HELPER_DAEMON}),
            capture_output=True, text=True, timeout=120)
        self.refuses(same, "the same daemon", "different Docker daemons")
        alias = self.fixture.run_runner(["transfer", "--input", str(path),
                                         "--host=-oProxyCommand=x"])
        self.refuses(alias, "an option as host", "plain SSH alias")
        failed = self.fixture.run_runner(["transfer", "--input", str(path), "--host", "runner-a"],
                                         extra={"FAKE_SSH_FAIL_LOAD": "1"})
        self.refuses(failed, "a failed load", "docker image load")
        dropped = self.fixture.run_runner(["transfer", "--input", str(path), "--host", "runner-a"],
                                          extra={"FAKE_SSH_DROP_ONE": "1"})
        self.refuses(dropped, "a missing destination image", "first missing")

    def test_run_refuses_a_ledger_inside_the_job_checkout(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        raw = path.read_bytes()
        job, directory = self.fixture.job()
        run = self.fixture.run_runner(
            ["run", "--input-b64", base64.b64encode(raw).decode(),
             "--input-sha256", hashlib.sha256(raw).hexdigest(),
             "--part", "core", "--jobs", "2"],
            cwd=directory, extra={"HOME": str(directory)}, script_root=directory)
        self.refuses(run, "a ledger inside the checkout", "outside the job checkout")

    def test_run_keeps_a_recovery_ledger_outside_the_checkout(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        job, directory, run = self.fixture.run_part(path, "core", daemon=RUNNER_DAEMON)
        self.ok(run, "core run with a recovery ledger")
        ledger = self.fixture.ledger(job)
        self.assertFalse(ledger.is_relative_to(directory))
        for name in ("binding.json", "report.json", "report.json.ownership.json"):
            self.assertTrue((ledger / name).is_file(), f"{name} is not in {ledger}")
        self.assertTrue((directory / ".compose-out/report.json").is_file())
        binding = json.loads((ledger / "binding.json").read_text())
        self.assertEqual(binding["job"], {"uuid": job, "attempt": 1, "dir": job})
        self.assertEqual(binding["daemon"], RUNNER_DAEMON)
        self.assertEqual(binding["input_sha256"], hashlib.sha256(path.read_bytes()).hexdigest())
        # Терминальная задача удаляет рабочую копию: журнал обязан остаться и пройти
        # явную проверку по UUID/попытке, входу и демону.
        shutil.rmtree(directory)
        self.assertFalse(directory.exists())
        done = self.fixture.recover(path, job, check=True, daemon=RUNNER_DAEMON)
        self.ok(done, "recovery check after the checkout was removed")
        hashed = self.fixture.recover(None, job, check=True, daemon=RUNNER_DAEMON,
                                      input_sha=binding["input_sha256"])
        self.ok(hashed, "recovery check by the input fingerprint alone")
        wrong = self.fixture.recover(None, job, check=True, daemon=RUNNER_DAEMON,
                                     input_sha="0" * 64)
        self.refuses(wrong, "another input fingerprint", "another input")

    def test_recover_check_does_not_repair_or_create_state(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        job, _directory, run = self.fixture.run_part(path, "core", daemon=RUNNER_DAEMON)
        self.ok(run, "core run")
        ledger = self.fixture.ledger(job)
        base = ledger.parent.parent
        job_dir = ledger.parent
        tmp = ledger / "tmp"
        if tmp.exists():
            shutil.rmtree(tmp)
        modes = {str(item): item.stat().st_mode & 0o777
                 for item in (base, job_dir, ledger)}
        done = self.fixture.recover(path, job, check=True, daemon=RUNNER_DAEMON)
        self.ok(done, "read-only recovery check")
        self.assertFalse(tmp.exists(), "recover --check created a temporary directory")
        for item, mode in modes.items():
            self.assertEqual(Path(item).stat().st_mode & 0o777, mode,
                             f"recover --check changed the mode of {item}")
        os.chmod(ledger, 0o755)
        unsafe = self.fixture.recover(path, job, check=True, daemon=RUNNER_DAEMON)
        self.refuses(unsafe, "a non-private ledger", "not a private directory")

    def test_recover_refuses_foreign_daemon_attempt_symlink_or_active_run(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        job, _directory, run = self.fixture.run_part(path, "core", daemon=RUNNER_DAEMON)
        self.ok(run, "core run")
        foreign = self.fixture.recover(path, job, check=True, daemon=OTHER_DAEMON)
        self.refuses(foreign, "a ledger of another daemon", "another Docker daemon")
        missing = self.fixture.recover(path, job, attempt=2, check=True,
                                       daemon=RUNNER_DAEMON)
        self.refuses(missing, "another attempt", "no recovery evidence")
        ledger = self.fixture.ledger(job)
        saved = ledger.with_name("saved")
        os.rename(ledger, saved)
        os.symlink(saved, ledger)
        linked = self.fixture.recover(path, job, check=True, daemon=RUNNER_DAEMON)
        self.refuses(linked, "a symlinked ledger", "symlink")
        active_job, _active_dir, run = self.fixture.run_part(
            path, "core", daemon=RUNNER_DAEMON,
            extra={"FAKE_E2E_CANCEL": "1",
                   "FAKE_E2E_LEDGER_PID": str(os.getpid()),
                   "FAKE_E2E_LEDGER_PID_START": pid_start(os.getpid())})
        self.assertNotEqual(run.returncode, 0, "the fake cancellation must stop the runner")
        active = self.fixture.recover(path, active_job, check=True, daemon=RUNNER_DAEMON)
        self.refuses(active, "a ledger of an active run", "still active")

    def test_a_cancelled_run_leaves_a_recoverable_ledger(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        project = "aio-test-e2e-0123456789abcdef00-main"
        state = json.loads(self.fixture.docker_state.read_text())
        state["containers"] = [{"id": "cancelled-container",
                                "name": f"{project}-hub-1",
                                "labels": {"com.docker.compose.project": project}}]
        state.setdefault("volumes", {})
        state.setdefault("networks", {})
        state.setdefault("tags", {})
        self.fixture.docker_state.write_text(json.dumps(state))
        job, directory, run = self.fixture.run_part(
            path, "core", daemon=RUNNER_DAEMON, extra={"FAKE_E2E_CANCEL": "1"})
        self.assertNotEqual(run.returncode, 0, "a cancelled job must not look successful")
        self.assertFalse((directory / ".compose-out/part.json").exists())
        ledger = self.fixture.ledger(job)
        self.assertTrue((ledger / "binding.json").is_file())
        self.assertTrue((ledger / "report.json.ownership.json").is_file())
        shutil.rmtree(directory)
        check = self.fixture.recover(path, job, check=True, daemon=RUNNER_DAEMON)
        self.assertNotEqual(check.returncode, 0, "a left resource must not look clean")
        self.assertIn("cancelled-container", check.stderr)
        cleaned = self.fixture.recover(path, job, daemon=RUNNER_DAEMON)
        self.ok(cleaned, "recovery of a cancelled run")
        after = json.loads(self.fixture.docker_state.read_text())
        self.assertEqual(after["containers"], [])
        ownership = json.loads((ledger / "report.json.ownership.json").read_text())
        self.assertEqual(ownership["status"], "cleaned")
        self.assertTrue(ownership["cleanup"]["ok"])

# --- проверка ---

    def split(self, *, daemon_core: str = RUNNER_DAEMON,
              daemon_updater: str = HELPER_DAEMON, mode: str = "ok") -> tuple[Path, str, str]:
        path, result = self.fixture.input()
        self.ok(result, "input")
        core, core_dir, run = self.fixture.run_part(path, "core", daemon=daemon_core,
                                                    extra={"FAKE_E2E_MODE": mode})
        self.ok(run, "core run")
        updater, updater_dir, run = self.fixture.run_part(path, "updater",
                                                          daemon=daemon_updater,
                                                          extra={"FAKE_E2E_MODE": mode})
        self.ok(run, "updater run")
        self.fixture.collect(core, core_dir)
        self.fixture.collect(updater, updater_dir)
        return path, core, updater

    def test_verify_split_is_deterministic_and_release_eligible(self) -> None:
        path, core, updater = self.split()
        first = self.fixture.work / "verified-1.json"
        second = self.fixture.work / "verified-2.json"
        result = self.fixture.verify(path, first, core=core, updater=updater)
        self.ok(result, "split verify")
        result = self.fixture.verify(path, second, core=core, updater=updater)
        self.ok(result, "repeated split verify")
        self.assertEqual(first.read_bytes(), second.read_bytes())
        summary = json.loads(first.read_text())
        self.assertEqual(summary["mode"], "split")
        self.assertTrue(summary["release_eligible"])
        self.assertFalse(summary["rehearsal"])
        self.assertEqual([entry["name"] for entry in summary["cases"]], MATRIX)
        self.assertEqual(summary["jobs"]["core"]["daemon"], RUNNER_DAEMON)
        self.assertEqual(summary["jobs"]["updater"]["daemon"], HELPER_DAEMON)
        self.assertRegex(summary["jobs"]["core"]["ownership_sha256"], r"^[0-9a-f]{64}$")
        self.assertNotIn(str(self.base), first.read_text())
        inside = self.fixture.root / ".superpowers/deploy/verified.json"
        self.ok(self.fixture.verify(path, inside, core=core, updater=updater),
                "verify summary under .superpowers/deploy")
        self.assertTrue(inside.is_file())

    def test_verify_all_mode(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        job, directory, run = self.fixture.run_part(path, "all", daemon=HELPER_DAEMON)
        self.ok(run, "all run")
        self.fixture.collect(job, directory)
        out = self.fixture.work / "verified.json"
        result = self.fixture.verify(path, out, core=job)
        self.ok(result, "all verify")
        summary = json.loads(out.read_text())
        self.assertEqual(summary["mode"], "all")
        self.assertEqual(len(summary["cases"]), 24)

    def test_verify_accepts_justified_not_applicable_only(self) -> None:
        path, core, updater = self.split(mode="na_good")
        out = self.fixture.work / "verified.json"
        result = self.fixture.verify(path, out, core=core, updater=updater)
        self.ok(result, "justified not_applicable")
        summary = json.loads(out.read_text())
        self.assertEqual(summary["not_applicable"][0]["justified_by"]["migration"], False)
        path, core, updater = self.split(mode="na_bad")
        result = self.fixture.verify(path, self.fixture.work / "bad.json", core=core,
                                     updater=updater)
        self.refuses(result, "an unjustified not_applicable", "no-migration")

    def rewrite(self, job: str, mutate) -> None:
        collected = self.fixture.worker_state / "job-outputs" / job / ".compose-out"
        report_path = collected / "report.json"
        report = json.loads(report_path.read_text())
        mutate(report)
        data = json.dumps(report, indent=1).encode() + b"\n"
        report_path.write_bytes(data)
        part_path = collected / "part.json"
        part = json.loads(part_path.read_text())
        part["report"]["sha256"] = hashlib.sha256(data).hexdigest()
        part_path.write_text(json.dumps(part, indent=1) + "\n")

    def rewrite_ownership(self, job: str, mutate) -> None:
        collected = self.fixture.worker_state / "job-outputs" / job / ".compose-out"
        path = collected / "report.json.ownership.json"
        document = json.loads(path.read_text())
        mutate(document)
        data = json.dumps(document, indent=1).encode() + b"\n"
        path.write_bytes(data)
        part_path = collected / "part.json"
        part = json.loads(part_path.read_text())
        part["ownership"]["sha256"] = hashlib.sha256(data).hexdigest()
        part_path.write_text(json.dumps(part, indent=1) + "\n")

    def restore(self, job: str) -> None:
        target = self.fixture.worker_state / "job-outputs" / job
        shutil.rmtree(target)
        shutil.copytree(self.base / "jobs/personal" / job, target)

    def test_verify_rejects_incomplete_skipped_or_foreign_report(self) -> None:
        path, core, updater = self.split()
        target = self.fixture.work / "verified.json"

        def drop(report):
            report["cases"].pop()

        self.rewrite(core, drop)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "an incomplete report", "cases differ")
        shutil.rmtree(self.fixture.worker_state / "job-outputs" / core)
        shutil.copytree(self.base / "jobs/personal" / core, self.fixture.worker_state /
                        "job-outputs" / core)

        self.restore(core)

        def skip(report):
            report["cases"][0]["status"] = "skipped"

        self.rewrite(core, skip)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a skipped case", "passed or a justified")

        self.restore(core)

        def foreign(report):
            report["images"] = json.loads(json.dumps(CANDIDATE))
            report["images"]["hub"] = {"id": "sha256:" + "0" * 64}

        self.rewrite(core, foreign)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "another image set", "other images")

        self.restore(core)

        def duplicate(_report):
            text = (self.fixture.worker_state / "job-outputs" / core /
                    ".compose-out/report.json").read_text()
            text = text.replace('"ok": true', '"ok": true, "ok": false', 1)
            data = text.encode()
            (self.fixture.worker_state / "job-outputs" / core /
             ".compose-out/report.json").write_bytes(data)
            part_path = self.fixture.worker_state / "job-outputs" / core / \
                ".compose-out/part.json"
            part = json.loads(part_path.read_text())
            part["report"]["sha256"] = hashlib.sha256(data).hexdigest()
            part_path.write_text(json.dumps(part, indent=1) + "\n")

        duplicate(None)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a duplicate key", "duplicate key")

    def test_verify_rejects_ownership_failure_symlink_and_mismatches(self) -> None:
        path, core, updater = self.split()
        target = self.fixture.work / "verified.json"
        collected = self.fixture.worker_state / "job-outputs" / core / ".compose-out"
        ownership = collected / "report.json.ownership.json"
        changed = json.loads(ownership.read_text())
        changed["nonce"] = "another-run"
        ownership.write_text(json.dumps(changed) + "\n")
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a changed ownership report", "changed after the run")
        self.restore(core)
        collected = self.fixture.worker_state / "job-outputs" / core / ".compose-out"
        ownership = collected / "report.json.ownership.json"
        data = json.dumps({
            "kind": "canterlot-compose-e2e-ownership", "version": 1,
            "status": "cleaned", "ok": True, "jobs": 2,
            "cleanup": {"ok": True, "errors": ["project"], "remaining": {},
                        "removed": {}}}).encode() + b"\n"
        ownership.write_bytes(data)
        part_path = collected / "part.json"
        part = json.loads(part_path.read_text())
        part["ownership"]["sha256"] = hashlib.sha256(data).hexdigest()
        part_path.write_text(json.dumps(part, indent=1) + "\n")
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a failed cleanup", "cleanup")
        self.restore(core)
        collected = self.fixture.worker_state / "job-outputs" / core / ".compose-out"
        report = collected / "report.json"
        holder = collected / "report.real"
        report.rename(holder)
        report.symlink_to(holder)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a symlinked report", "symlink")
        self.restore(core)
        self.refuses(self.fixture.verify(path, target, core=core, updater=core),
                     "a part in the wrong job", "expected 'updater'")
        self.refuses(self.fixture.verify(path, target, core=core),
                     "a split without its updater job", "is part 'core'")
        missing = self.fixture.verify(path, target, core=str(uuid.uuid4()), updater=updater)
        self.refuses(missing, "a missing job", "no collected outputs")
        path2, result = self.fixture.input(version="9.9.9", rehearsal=True)
        self.ok(result, "rehearsal input")
        self.refuses(self.fixture.verify(path2, target, core=core, updater=updater),
                     "a rehearsal input without the flag", "--rehearsal")
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater,
                                         rehearsal=True),
                     "a release input with the rehearsal flag", "--rehearsal")
        self.refuses(self.fixture.verify(path, path, core=core, updater=updater),
                     "a summary over the input", "overwrite the input")

    def test_verify_rejects_malformed_not_applicable(self) -> None:
        for mode in ("na_missing", "na_bool", "na_string", "na_zero"):
            path, core, updater = self.split(mode=mode)
            result = self.fixture.verify(path, self.fixture.work / f"{mode}.json",
                                         core=core, updater=updater)
            self.refuses(result, f"a malformed {mode}", "equal positive")

    def test_verify_requires_and_rechecks_ownership(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        job, directory, run = self.fixture.run_part(path, "all")
        self.ok(run, "parallel run")
        part = json.loads((directory / ".compose-out/part.json").read_text())
        self.assertEqual(part["ownership"]["path"], "report.json.ownership.json")
        self.fixture.collect(job, directory)
        out = self.fixture.work / "verified.json"
        self.ok(self.fixture.verify(path, out, core=job), "parallel verify")
        # Отчёт уборки без привязки в part.json не принимается, даже если файл есть.
        collected = self.fixture.worker_state / "job-outputs" / job / ".compose-out"
        part_path = collected / "part.json"
        part = json.loads(part_path.read_text())
        part["ownership"] = None
        part_path.write_text(json.dumps(part, indent=1) + "\n")
        self.refuses(self.fixture.verify(path, out, core=job),
                     "an unbound ownership file", "ownership")
        self.restore(job)
        no_owner, _directory, run = self.fixture.run_part(
            path, "all", extra={"FAKE_E2E_NO_OWNERSHIP": "1"})
        self.assertNotEqual(run.returncode, 0)
        missing_part = json.loads((self.base / "jobs/personal" / no_owner /
                                   ".compose-out/part.json").read_text())
        self.assertIsNone(missing_part["ownership"])
        no_single, _directory, run = self.fixture.run_part(
            path, "all", jobs=1, extra={"FAKE_E2E_NO_OWNERSHIP": "1"})
        self.assertNotEqual(run.returncode, 0, "a single job without a ledger must fail")
        single, single_dir, run = self.fixture.run_part(path, "all", jobs=1)
        self.ok(run, "single job run")
        single_part = json.loads((single_dir / ".compose-out/part.json").read_text())
        self.assertIsNotNone(single_part["ownership"], "single jobs keep positive cleanup proof")
        single_report = json.loads((single_dir / ".compose-out/report.json").read_text())
        self.assertEqual(single_report["jobs"], 1)
        self.assertTrue(single_report["cleanup"]["ok"])
        self.fixture.collect(single, single_dir)
        self.ok(self.fixture.verify(path, self.fixture.work / "single.json", core=single),
                "single job verify with cleanup proof")
        broken, broken_dir, run = self.fixture.run_part(
            path, "all", jobs=1, extra={"FAKE_E2E_MODE": "cleanup_fail"})
        self.assertNotEqual(run.returncode, 0, "a failed single-job teardown must fail")
        broken_part = json.loads((broken_dir / ".compose-out/part.json").read_text())
        self.assertIsNone(broken_part["ownership"])
        self.assertNotEqual(broken_part["exit_code"], 0)

    def test_verify_rejects_a_downgraded_cleanup_proof(self) -> None:
        path, core, updater = self.split()
        target = self.fixture.work / "verified.json"
        collected = self.fixture.worker_state / "job-outputs" / core / ".compose-out"
        part_path = collected / "part.json"
        report_path = collected / "report.json"
        ownership_path = collected / "report.json.ownership.json"

        part = json.loads(part_path.read_text())
        part.pop("cleanup_required")
        part_path.write_text(json.dumps(part, indent=1) + "\n")
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a part without cleanup_required", "wrong fields")
        self.restore(core)

        collected = self.fixture.worker_state / "job-outputs" / core / ".compose-out"
        part_path = collected / "part.json"
        part = json.loads(part_path.read_text())
        part["cleanup_required"] = False
        part_path.write_text(json.dumps(part, indent=1) + "\n")
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a part with cleanup_required false", "does not require cleanup proof")
        self.restore(core)

        collected = self.fixture.worker_state / "job-outputs" / core / ".compose-out"
        part_path = collected / "part.json"
        report_path = collected / "report.json"
        ownership_path = collected / "report.json.ownership.json"
        report = json.loads(report_path.read_text())
        for key in ("jobs", "cleanup", "workers"):
            report.pop(key, None)
        data = json.dumps(report, indent=1).encode() + b"\n"
        report_path.write_bytes(data)
        ownership_path.unlink()
        part = json.loads(part_path.read_text())
        part["report"]["sha256"] = hashlib.sha256(data).hexdigest()
        part["ownership"] = None
        part_path.write_text(json.dumps(part, indent=1) + "\n")
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a stripped report and ledger with a matching hash",
                     "jobs, workers and cleanup proof")

    def test_verify_rejects_boolean_integer_fields(self) -> None:
        path, core, updater = self.split()
        target = self.fixture.work / "verified.json"
        for label, mutate, needle in (
                ("a boolean format",
                 lambda part: part.__setitem__("format", True), "wrong format"),
                ("boolean jobs",
                 lambda part: part.__setitem__("jobs", True), "bad --jobs"),
                ("a boolean attempt",
                 lambda part: part["job"].__setitem__("attempt", True), "bad attempt")):
            collected = self.fixture.worker_state / "job-outputs" / core / ".compose-out"
            part_path = collected / "part.json"
            part = json.loads(part_path.read_text())
            mutate(part)
            part_path.write_text(json.dumps(part, indent=1) + "\n")
            self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                         label, needle)
            self.restore(core)

    def test_verify_rejects_weak_or_mismatched_parallel_proof(self) -> None:
        path, core, updater = self.split()
        target = self.fixture.work / "verified.json"

        def kept(document):
            document["status"] = "kept"

        self.rewrite_ownership(core, kept)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a kept ownership", "not cleaned")
        self.restore(core)

        def empty(document):
            document.clear()

        self.rewrite_ownership(core, empty)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "an empty ownership", "wrong kind")
        self.restore(core)

        def wrong_jobs(document):
            document["jobs"] = 3

        self.rewrite_ownership(core, wrong_jobs)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a jobs mismatch", "jobs number")
        self.restore(core)

        def retained(document):
            document["retained"] = ["project"]

        self.rewrite_ownership(core, retained)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "retained resources", "retains")
        self.restore(core)

        def no_workers(report):
            report.pop("workers")

        self.rewrite(core, no_workers)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "a report without workers", "complete jobs, workers and cleanup")
        self.restore(core)

        def incomplete_worker(report):
            report["workers"][0]["complete"] = False

        self.rewrite(core, incomplete_worker)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "an incomplete worker", "did not complete")
        self.restore(core)

        def no_worker_entries(report):
            report["workers"] = []

        self.rewrite(core, no_worker_entries)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "an empty workers list", "no workers for its selected cases")
        self.restore(core)

        def other_cleanup(report):
            report["cleanup"] = {"ok": True, "errors": [], "remaining": {},
                                 "removed": {"projects": ["other"]}}

        self.rewrite(core, other_cleanup)
        self.refuses(self.fixture.verify(path, target, core=core, updater=updater),
                     "another report cleanup", "differs")

    def test_verify_compares_the_previous_release_of_both_parts(self) -> None:
        path, core, updater = self.split()
        part_path = (self.fixture.worker_state / "job-outputs" / updater /
                     ".compose-out/part.json")
        part = json.loads(part_path.read_text())
        part["previous_version"] = "1.70.0"
        part_path.write_text(json.dumps(part, indent=1) + "\n")
        result = self.fixture.verify(path, self.fixture.work / "verified.json",
                                     core=core, updater=updater)
        self.refuses(result, "different previous releases", "different previous releases")

    def test_verify_rejects_a_changed_case_list(self) -> None:
        path, core, updater = self.split()
        payload = json.loads(path.read_text())
        payload["matrix"][0], payload["matrix"][1] = payload["matrix"][1], payload["matrix"][0]
        path.write_text(json.dumps(payload, separators=(",", ":")) + "\n")
        result = self.fixture.verify(path, self.fixture.work / "verified.json",
                                     core=core, updater=updater)
        self.refuses(result, "a changed case list", "lists other cases")

    def test_run_refuses_keep_and_unknown_e2e_overrides(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        for extra in ({"E2E_KEEP": "1"}, {"E2E_TEST_OVERRIDE": "1"},
                      {"CANTERLOT_E2E_UNKNOWN": "1"}):
            _job, _directory, run = self.fixture.run_part(path, "core", extra=extra)
            self.refuses(run, f"a test override {sorted(extra)}", "test seam")
        override = {"CANTERLOT_E2E_SPEECH_MODEL_REPO": "ghcr.example/model"}
        _job, _directory, run = self.fixture.run_part(path, "core", extra=override)
        self.refuses(run, "a release speech model override", "speech model")
        rehearsal, rehearsal_result = self.fixture.input(version="9.9.9", rehearsal=True)
        self.ok(rehearsal_result, "rehearsal input")
        _job, directory, run = self.fixture.run_part(rehearsal, "core", extra=override)
        self.ok(run, "a rehearsal speech model override")
        part = json.loads((directory / ".compose-out/part.json").read_text())
        self.assertTrue(part["environment"]["speech_model_override"])
        _job, directory, run = self.fixture.run_part(path, "core",
                                                     extra={"E2E_TRACE": "1"})
        self.ok(run, "tracing")
        part = json.loads((directory / ".compose-out/part.json").read_text())
        self.assertEqual(part["environment"],
                         {"docker_api_version_set": False, "seams": [],
                          "speech_model_override": False})

    def test_verify_rejects_same_daemon_split(self) -> None:
        path, core, updater = self.split(daemon_core=HELPER_DAEMON,
                                         daemon_updater=HELPER_DAEMON)
        result = self.fixture.verify(path, self.fixture.work / "verified.json",
                                     core=core, updater=updater)
        self.refuses(result, "a same-daemon split", "same Docker daemon")

    def test_verify_rejects_outputs_inside_the_working_copy(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        job, directory, run = self.fixture.run_part(path, "all", daemon=HELPER_DAEMON)
        self.ok(run, "all run")
        inside = self.fixture.work / "job-outputs" / job
        shutil.copytree(directory / ".compose-out", inside / ".compose-out")
        config = self.fixture.work / "worker.toml"
        config.write_text('data_dir = "%s"\n' % self.fixture.work)
        result = self.fixture.run_runner(
            ["verify", "--input", str(path), "--from-job", job,
             "--out", str(self.fixture.work / "verified.json")],
            cwd=self.fixture.work, extra={"CANTERLOT_WORKER_CONFIG": str(config)})
        self.refuses(result, "outputs inside the working copy", "inside the working copy")

    # --- речь ---

    def test_drive_speech_wrapper_binds_image_under_clean_env(self) -> None:
        path, result = self.fixture.input()
        self.ok(result, "input")
        out = self.fixture.state / "drive-speech.txt"
        log = self.fixture.state / "drive-docker.json"
        job, directory, run = self.fixture.run_part(
            path, "core", path=self.restricted_path(),
            extra={"CANTERLOT_E2E_ESPEAK_IMAGE": SPEECH_IMAGE,
                   "FAKE_E2E_DRIVE_SPEECH": str(HERE / "drive.py"),
                   "FAKE_E2E_DRIVE_OUT": str(out),
                   "FAKE_DOCKER_RUN_LOG": str(log)})
        self.ok(run, "drive.synthesize_speech through the wrapper")
        self.assertTrue(out.is_file(), run.stderr)
        self.assertGreater(int(out.read_text()), 0)
        argv = json.loads(log.read_text())
        self.assertIn("--network", argv)
        self.assertEqual(argv[argv.index("--network") + 1], "none")
        self.assertIn(SPEECH_IMAGE, argv)
        part = json.loads((directory / ".compose-out/part.json").read_text())
        self.assertEqual(part["speech"], {"mode": "container", "image": SPEECH_IMAGE})

    def test_speech_helper_uses_stdout_and_refuses_bad_input(self) -> None:
        helper = self.fixture.root / "scripts/compose-e2e/runner-speech/espeak-ng.py"
        log = self.fixture.state / "speech.json"
        output = self.fixture.state / "clip.wav"
        env = self.fixture.env(extra={"CANTERLOT_E2E_ESPEAK_IMAGE": SPEECH_IMAGE,
                                      "FAKE_DOCKER_RUN_LOG": str(log),
                                      "FAKE_SPEECH_BYTES": "WAVDATA"})
        result = subprocess.run([sys.executable, "-B", str(helper), "-v", "ru",
                                 "-w", str(output), "привет"],
                                env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(output.read_bytes(), b"WAVDATA")
        argv = json.loads(log.read_text())
        self.assertIn("--network", argv)
        self.assertEqual(argv[argv.index("--network") + 1], "none")
        self.assertIn("--pull", argv)
        self.assertEqual(argv[argv.index("--pull") + 1], "never")
        self.assertIn(SPEECH_IMAGE, argv)
        self.assertIn("--stdout", argv)
        self.assertNotIn("-w", argv)
        self.assertIn("привет", argv)
        missing = subprocess.run([sys.executable, "-B", str(helper), "-w", str(output), "x"],
                                 env={**env, "CANTERLOT_E2E_ESPEAK_IMAGE": "latest"},
                                 capture_output=True, text=True, timeout=60)
        self.assertNotEqual(missing.returncode, 0)
        twice = subprocess.run([sys.executable, "-B", str(helper), "-w", str(output),
                                "-w", str(output), "x"], env=env, capture_output=True,
                               text=True, timeout=60)
        self.assertNotEqual(twice.returncode, 0)

    def test_speech_image_is_pinned(self) -> None:
        dockerfile = (HERE / "runner-speech/Dockerfile").read_text()
        self.assertIn("ARG DEBIAN_BASE", dockerfile)
        self.assertIn("espeak-ng", dockerfile)
        build = (HERE / "runner-speech/build.sh").read_text()
        self.assertIn("debian:trixie-slim@sha256:", build)
        self.assertIn('--build-arg "DEBIAN_BASE=$base"', build)


def pid_start(pid: int) -> str:
    return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19]


if __name__ == "__main__":
    unittest.main(verbosity=2)
