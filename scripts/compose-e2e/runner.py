#!/usr/bin/env python3
"""Раздельный прогон сквозной проверки compose-выпуска по задачам воркера.

Подкоманды и их точный интерфейс — в runner.md рядом. Коротко: input собирает
неизменяемый вход из чистого коммита и images.json, encode превращает его в одну строку
base64 для job_run, transfer доставляет ровно те образы по id, run выполняется внутри
задачи воркера (source на точный sha, lease gate, outputs .compose-out), verify читает
собранные задачи и выдаёт проверенную сводку для stage.

Ничего не публикует, не трогает теги и не ходит в сеть, кроме ssh-доставки в transfer.
"""
from __future__ import annotations

import argparse
import base64
import binascii
import datetime
import hashlib
import io
import json
import os
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import uuid
from pathlib import Path

FORMAT = 1
KIND_INPUT = "compose-e2e-input"
KIND_PART = "compose-e2e-part"
KIND_VERIFIED = "compose-e2e-verified"
KIND_OWNERSHIP = "canterlot-compose-e2e-ownership"
OWNERSHIP_VERSION = 1

IMAGES = ("hub", "web", "worker", "speech", "updater")
CORE, UPDATER = "core", "updater"
CORE_COUNT, UPDATER_COUNT = 20, 4
UPDATER_PREFIX = "updater_"

# Вход едет одной строкой в command line job_run (предел 64 КиБ на всю оболочку).
MAX_INPUT = 16384
MAX_INPUT_B64 = 24576
MAX_PART = 65536
MAX_REPORT = 4 * 1024 * 1024
MAX_OWNERSHIP = 1024 * 1024
MAX_BINDING = 4096
MAX_LOG = 4 * 1024 * 1024
MAX_LOGS = 32

EVIDENCE_FORMAT = 1
KIND_EVIDENCE = "compose-e2e-evidence"
EVIDENCE_DIR = "canterlot-compose-e2e"
EVIDENCE_JOB_KEYS = {"uuid", "attempt", "dir"}
EVIDENCE_KEYS = {"format", "kind", "job", "input_sha256", "sha", "version", "part",
                 "daemon", "created_at"}

SHA_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+$")
IMAGE_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
NAME_RE = re.compile(r"^[a-z][a-z0-9_]{0,63}$")
HOST_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
DAEMON_RE = re.compile(
    r"^(?:[0-9a-f]{32,64}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$")
ISO_RE = re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$")
BASE64_RE = re.compile(r"^[A-Za-z0-9+/]+={0,2}$")
JOB_RE = re.compile(
    r"^([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:-([2-9][0-9]*))?$")

INPUT_KEYS = {"format", "kind", "sha", "version", "prepare_id", "rehearsal", "matrix",
              "images", "previous_images"}
PART_KEYS = {"format", "kind", "job", "input_sha256", "sha", "version", "part", "jobs",
             "rehearsal", "matrix", "checkout", "images", "docker", "speech", "environment",
             "previous_version", "report", "ownership", "started_at", "finished_at",
             "duration_seconds", "exit_code", "temp_clean", "cleanup_required"}


class Problem(Exception):
    """Отказ с кодом выхода: 2 — вход или окружение небезопасны, 1 — прогон не прошёл."""

    def __init__(self, message: str, code: int = 2) -> None:
        super().__init__(message)
        self.code = code


def refuse(message: str, code: int = 2):
    raise Problem(message, code)


# --- мелкие помощники ---


def repo_root() -> Path:
    return Path(__file__).resolve().parents[2]


def utcnow() -> str:
    return datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ")


def command(argv, *, cwd=None, env=None, timeout=120, check=True):
    try:
        done = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True,
                              timeout=timeout)
    except FileNotFoundError:
        refuse(f"{argv[0]} is not installed")
    except subprocess.TimeoutExpired:
        refuse(f"{argv[0]} did not finish in {timeout}s", 1)
    if check and done.returncode != 0:
        detail = (done.stderr or done.stdout or "").strip().splitlines()
        refuse(f"{argv[0]} failed: {detail[0] if detail else 'exit ' + str(done.returncode)}", 1)
    return done


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def require_sha(text: str, what: str) -> str:
    if not isinstance(text, str) or not SHA_RE.fullmatch(text):
        refuse(f"{what} must be a full lowercase 40-hex sha")
    return text


def require_version(text: str, what: str) -> str:
    if not isinstance(text, str) or not VERSION_RE.fullmatch(text):
        refuse(f"{what} must be X.Y.Z")
    return text


def require_uuid(text: str, what: str) -> str:
    if not isinstance(text, str):
        refuse(f"{what} must be a UUID")
    try:
        canonical = str(uuid.UUID(text))
    except ValueError:
        refuse(f"{what} must be a UUID")
    if canonical != text:
        refuse(f"{what} must be a canonical lowercase UUID")
    return text


def require_image_id(text: str, what: str) -> str:
    if not isinstance(text, str) or not IMAGE_RE.fullmatch(text):
        refuse(f"{what} must be a sha256 image id")
    return text


def version_key(text: str) -> tuple[int, int, int]:
    return tuple(int(part) for part in text.split("."))  # type: ignore[return-value]


def read_bytes(path: Path, limit: int, what: str, *, nofollow: bool = False) -> bytes:
    flags = os.O_RDONLY | getattr(os, "O_CLOEXEC", 0)
    if nofollow:
        flags |= getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path, flags)
    except OSError as error:
        refuse(f"cannot open {what}: {error.strerror}")
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            refuse(f"{what} is not a regular file")
        if info.st_size > limit:
            refuse(f"{what} is larger than {limit} bytes")
        with os.fdopen(fd, "rb", closefd=False) as handle:
            data = handle.read(limit + 1)
    finally:
        os.close(fd)
    if len(data) > limit:
        refuse(f"{what} is larger than {limit} bytes")
    return data


def parse_json(data: bytes, what: str) -> dict:
    """JSON без двойных ключей: молча выбранный последний ключ скрыл бы подмену."""

    def pairs(items):
        seen = set()
        for key, value in items:
            if key in seen:
                refuse(f"{what} has a duplicate key {key!r}")
            seen.add(key)
        return dict(items)

    try:
        value = json.loads(data, object_pairs_hook=pairs)
    except Problem:
        raise
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        refuse(f"{what} is not JSON: {error}")
    if not isinstance(value, dict):
        refuse(f"{what} must be a JSON object")
    return value


def write_atomic(path: Path, data: bytes, *, mode: int = 0o644, exclusive: bool = False) -> None:
    parent = path.parent
    if not parent.is_dir() or parent.is_symlink():
        refuse(f"output directory {parent} does not exist or is a symlink")
    if exclusive and path.exists():
        refuse(f"{path} already exists; the input is immutable")
    fd, temporary = tempfile.mkstemp(prefix=path.name + ".tmp.", dir=parent)
    try:
        os.fchmod(fd, mode)
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary, path)
        dir_fd = os.open(parent, os.O_RDONLY)
        try:
            os.fsync(dir_fd)
        finally:
            os.close(dir_fd)
    finally:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass


def git(root: Path, *args: str, timeout=120, check=True) -> subprocess.CompletedProcess:
    return command(["git", "-C", str(root), *args], timeout=timeout, check=check)


def git_text(root: Path, *args: str) -> str:
    return git(root, *args).stdout.strip()


def checkout_versions(root: Path) -> tuple[str, str]:
    try:
        with (root / "Cargo.toml").open("rb") as handle:
            cargo = tomllib.load(handle)
        workspace = cargo.get("workspace", {}).get("package", {})
        cargo_version = workspace.get("version")
    except (OSError, tomllib.TOMLDecodeError):
        refuse("cannot read the workspace version from Cargo.toml")
    try:
        package = json.loads((root / "web/package.json").read_text())
        web_version = package.get("version")
    except (OSError, json.JSONDecodeError):
        refuse("cannot read the version from web/package.json")
    return require_version(cargo_version, "Cargo.toml version"), \
        require_version(web_version, "web/package.json version")


def check_clean_source(root: Path, sha: str, version: str | None) -> None:
    """До генерации вывода: ровно этот коммит, без изменений и неотслеживаемых файлов."""
    root = root.resolve()
    if not (root / ".git").exists():
        refuse(f"{root} has no .git")
    top = git_text(root, "rev-parse", "--show-toplevel")
    if not top or Path(top).resolve() != root:
        refuse(f"{root} is not the top of a git checkout")
    head = git_text(root, "rev-parse", "--verify", "HEAD")
    if head != sha:
        refuse(f"checkout HEAD is {head or 'unknown'}, the input names {sha}")
    status = git(root, "status", "--porcelain=v1", "--untracked-files=all",
                 "--ignored=no").stdout
    if status.strip():
        first = status.strip().splitlines()[0][:200]
        refuse(f"checkout is not clean: {first}")
    if git(root, "diff", "--quiet", check=False).returncode != 0:
        refuse("checkout has unstaged changes")
    if git(root, "diff", "--cached", "--quiet", check=False).returncode != 0:
        refuse("checkout has staged changes")
    if version is not None:
        cargo_version, web_version = checkout_versions(root)
        if cargo_version != version or web_version != version:
            refuse(f"checkout versions {cargo_version}/{web_version} differ from {version}")


def case_list(root: Path) -> list[str]:
    script = root / "scripts/compose-e2e/run.sh"
    if not script.is_file():
        refuse(f"{script} is missing")
    env = dict(os.environ)
    env["LC_ALL"] = "C"
    done = command(["bash", str(script), "--list"], cwd=root, env=env, timeout=120)
    names = done.stdout.splitlines()
    if not names:
        refuse("--list printed no cases")
    for name in names:
        if not NAME_RE.fullmatch(name):
            refuse(f"--list printed an invalid case name {name!r}")
    if len(set(names)) != len(names):
        refuse("--list printed duplicate case names")
    core = [name for name in names if not name.startswith(UPDATER_PREFIX)]
    updater = [name for name in names if name.startswith(UPDATER_PREFIX)]
    if len(core) != CORE_COUNT or len(updater) != UPDATER_COUNT:
        refuse(f"the matrix is {len(core)}+{len(updater)}, the runner expects "
               f"{CORE_COUNT}+{UPDATER_COUNT}; update the runner together with the case list")
    return names


def part_cases(matrix: list[str], part: str) -> list[str]:
    if part == "all":
        return list(matrix)
    if part == CORE:
        return [name for name in matrix if not name.startswith(UPDATER_PREFIX)]
    if part == UPDATER:
        return [name for name in matrix if name.startswith(UPDATER_PREFIX)]
    refuse(f"unknown part {part!r}")


def read_images(path: Path, what: str, *, previous: bool = False) -> dict:
    data = read_bytes(path, 65536, what)
    document = parse_json(data, what)
    expected = set(IMAGES)
    allowed = expected | ({"_updater"} if previous else set())
    if set(document) - allowed or expected - set(document):
        missing = sorted(expected - set(document))
        extra = sorted(set(document) - allowed)
        if previous and "updater" in missing:
            refuse("the previous release has no updater image, so the updater cases cannot "
                   "run; use the previous usual release path instead of the split runner")
        refuse(f"{what} must name exactly {', '.join(IMAGES)}"
               f" (missing: {', '.join(missing) or 'none'}; extra: {', '.join(extra) or 'none'})")
    if previous:
        flag = document.get("_updater")
        if flag is not None and not isinstance(flag, bool):
            refuse(f"{what} _updater must be a boolean")
        if flag is False:
            refuse("the previous release has no updater, so the updater cases cannot run; "
                   "use the previous usual release path instead of the split runner")
    result = {}
    for name in IMAGES:
        entry = document[name]
        if not isinstance(entry, dict) or "id" not in entry:
            refuse(f"{what} has no id for {name}")
        result[name] = {"id": require_image_id(entry["id"], f"{what} {name}")}
    return result


def validate_input(payload: dict, what: str) -> dict:
    if set(payload) != INPUT_KEYS:
        missing = sorted(INPUT_KEYS - set(payload))
        extra = sorted(set(payload) - INPUT_KEYS)
        refuse(f"{what} has the wrong fields (missing: {', '.join(missing) or 'none'}; "
               f"extra: {', '.join(extra) or 'none'})")
    if payload["format"] != FORMAT or payload["kind"] != KIND_INPUT:
        refuse(f"{what} is not a format {FORMAT} runner input")
    require_sha(payload["sha"], f"{what} sha")
    require_version(payload["version"], f"{what} version")
    require_uuid(payload["prepare_id"], f"{what} prepare-id")
    if not isinstance(payload["rehearsal"], bool):
        refuse(f"{what} rehearsal must be a boolean")
    matrix = payload["matrix"]
    if not isinstance(matrix, list) or not matrix:
        refuse(f"{what} has no matrix")
    seen = set()
    for name in matrix:
        if not isinstance(name, str) or not NAME_RE.fullmatch(name):
            refuse(f"{what} has an invalid case name {name!r}")
        if name in seen:
            refuse(f"{what} repeats case {name}")
        seen.add(name)
    core = [name for name in matrix if not name.startswith(UPDATER_PREFIX)]
    updater = [name for name in matrix if name.startswith(UPDATER_PREFIX)]
    if len(core) != CORE_COUNT or len(updater) != UPDATER_COUNT:
        refuse(f"{what} matrix is {len(core)}+{len(updater)}, expected "
               f"{CORE_COUNT}+{UPDATER_COUNT}")
    for key in ("images", "previous_images"):
        document = payload[key]
        if not isinstance(document, dict) or set(document) != set(IMAGES):
            refuse(f"{what} {key} must name exactly {', '.join(IMAGES)}")
        for name in IMAGES:
            entry = document[name]
            if not isinstance(entry, dict) or set(entry) != {"id"}:
                refuse(f"{what} {key} {name} must hold only an id")
            require_image_id(entry["id"], f"{what} {key} {name}")
    return payload


def read_input(path: Path) -> tuple[dict, bytes, str]:
    data = read_bytes(path, MAX_INPUT, "the input", nofollow=True)
    payload = validate_input(parse_json(data, "the input"), "the input")
    return payload, data, sha256_bytes(data)


# --- окружение задачи воркера ---


def job_identity(cwd: Path) -> tuple[str, int, str]:
    """UUID попытки и её номер из пути, который строит носитель или воркер."""
    parts = cwd.parts
    if len(parts) >= 4 and parts[-3] == "jobs" and parts[-2] in ("personal", "work"):
        pass
    elif len(parts) >= 4 and parts[-3] == ".canterlot-jobs":
        pass
    else:
        refuse("run must be invoked in <root>/jobs/<domain>/<job> or "
               "<repo parent>/.canterlot-jobs/<repo>/<job>")
    match = JOB_RE.fullmatch(parts[-1])
    if not match:
        refuse("the job directory name is not a canonical job id with an optional attempt")
    job, attempt_text = match.group(1), match.group(2)
    attempt = int(attempt_text) if attempt_text else 1
    if parts[-1] != job and parts[-1] != f"{job}-{attempt}":
        refuse("the job directory name is not canonical")
    return job, attempt, parts[-1]


def probe_docker() -> dict:
    if os.environ.get("DOCKER_API_VERSION"):
        refuse("DOCKER_API_VERSION is set; the runner never overrides the Docker API version")
    daemon = docker_daemon_id()
    try:
        server = json.loads(command(["docker", "version", "--format",
                                     "{{json .}}"]).stdout).get("Server") or {}
    except (json.JSONDecodeError, AttributeError):
        refuse("docker version returned unreadable JSON")
    server_version = server.get("Version")
    api_version = server.get("ApiVersion")
    if not isinstance(server_version, str) or not server_version \
            or not isinstance(api_version, str) or not api_version:
        refuse("docker version returned no server version or API version")
    compose = compose_version()
    return {"id": daemon, "server_version": server_version, "api_version": api_version,
            "compose_version": compose}


def inspect_images(ids: list[str]) -> dict:
    if not ids:
        return {}
    done = command(["docker", "image", "inspect", "--format", "{{json .}}", *ids], timeout=300)
    objects = {}
    for line in done.stdout.splitlines():
        if not line.strip():
            continue
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            refuse("docker image inspect returned unreadable JSON", 1)
        image_id = entry.get("Id")
        if not isinstance(image_id, str) or image_id not in ids:
            refuse("docker image inspect returned an image the runner did not ask for", 1)
        objects[image_id] = entry
    if set(objects) != set(ids):
        refuse(f"the Docker daemon has {len(objects)} of {len(ids)} exact images", 1)
    return objects


def image_labels(entry: dict) -> dict:
    labels = (entry.get("Config") or {}).get("Labels") or {}
    return labels if isinstance(labels, dict) else {}


def verify_images(payload: dict, *, labels: bool) -> tuple[dict, dict, str]:
    candidate = payload["images"]
    previous = payload["previous_images"]
    ids = sorted({entry["id"] for entry in candidate.values()}
                 | {entry["id"] for entry in previous.values()})
    objects = inspect_images(ids)
    for name in IMAGES:
        if objects[candidate[name]["id"]].get("Id") != candidate[name]["id"]:
            refuse(f"the candidate {name} image id changed", 1)
        if objects[previous[name]["id"]].get("Id") != previous[name]["id"]:
            refuse(f"the previous {name} image id changed", 1)
    previous_version = image_labels(objects[previous["hub"]["id"]]).get(
        "org.opencontainers.image.version")
    require_version(previous_version, "the previous release image version")
    seen_versions = {previous_version}
    for name in IMAGES:
        found = image_labels(objects[previous[name]["id"]]).get(
            "org.opencontainers.image.version")
        if found is None:
            continue
        require_version(found, f"the previous {name} image version")
        seen_versions.add(found)
    if len(seen_versions) != 1:
        refuse("the previous release image version labels differ: "
               + ", ".join(sorted(seen_versions)))
    if version_key(previous_version) >= version_key(payload["version"]):
        refuse(f"the previous release {previous_version} is not older than "
               f"{payload['version']}")
    if labels:
        for name in IMAGES:
            entry = objects[candidate[name]["id"]]
            found = image_labels(entry).get("org.opencontainers.image.version")
            if found != payload["version"]:
                refuse(f"the candidate {name} image version label is {found!r}, "
                       f"the checkout is {payload['version']}")
            revision = image_labels(entry).get("org.opencontainers.image.revision")
            if revision != payload["sha"]:
                refuse(f"the candidate {name} image revision is {revision!r}, "
                       f"the checkout is {payload['sha']}")
    return candidate, previous, previous_version


def prepare_speech(temp: Path) -> tuple[dict, dict]:
    """Системный espeak-ng или тот же движок из закреплённого контейнера, без сети."""
    system = shutil.which("espeak-ng")
    if system:
        return {"mode": "system", "image": None}, {}
    image = os.environ.get("CANTERLOT_E2E_ESPEAK_IMAGE", "")
    if not IMAGE_RE.fullmatch(image):
        refuse("espeak-ng is not installed and CANTERLOT_E2E_ESPEAK_IMAGE is not an exact "
               "image id; build scripts/compose-e2e/runner-speech and export it")
    inspect_images([image])
    helper = repo_root() / "scripts/compose-e2e/runner-speech/espeak-ng.py"
    if not helper.is_file():
        refuse(f"the speech helper {helper} is missing")
    bin_dir = temp / "bin"
    bin_dir.mkdir(mode=0o700)
    wrapper = bin_dir / "espeak-ng"
    # drive.run зовёт espeak-ng с clean_env() и выбрасывает CANTERLOT_*: проверенный id
    # образа должен быть зашит в саму обёртку, а не приходить из внешней среды.
    text = ("#!/bin/sh\n"
            f"CANTERLOT_E2E_ESPEAK_IMAGE={shlex.quote(image)}\n"
            "export CANTERLOT_E2E_ESPEAK_IMAGE\n"
            f"exec python3 -I {shlex.quote(str(helper))} \"$@\"\n")
    wrapper.write_text(text)
    wrapper.chmod(0o755)
    path = os.environ.get("PATH", "")
    return ({"mode": "container", "image": image},
            {"PATH": f"{bin_dir}:{path}", "CANTERLOT_E2E_ESPEAK_IMAGE": image})


def seam_environment() -> list[str]:
    """Известные швы тестов: их наличие в среде задачи делает результат непригодным."""
    allowed_e2e = {"E2E_TRACE", "E2E_NPM_CACHE"}
    allowed_runner = {"CANTERLOT_E2E_ESPEAK_IMAGE", "CANTERLOT_E2E_SPEECH_MODEL_REPO"}
    found = []
    for name in sorted(os.environ):
        if name.startswith("CANTERLOT_GATE_"):
            found.append(name)
        elif name.startswith("CANTERLOT_E2E_") and name not in allowed_runner:
            found.append(name)
        elif name.startswith("E2E_") and name not in allowed_e2e:
            found.append(name)
    return found


def docker_daemon_id() -> str:
    answer = command(["docker", "info", "--format", "{{.ID}}"]).stdout.strip()
    if DAEMON_RE.fullmatch(answer):
        return answer
    try:
        document = json.loads(command(["docker", "info", "--format", "{{json .}}"]).stdout)
    except (json.JSONDecodeError, Problem):
        document = {}
    answer = document.get("ID") if isinstance(document, dict) else None
    if isinstance(answer, str) and DAEMON_RE.fullmatch(answer):
        return answer
    refuse("docker info returned no daemon id")


def compose_version() -> str:
    done = command(["docker", "compose", "version", "--short"], check=False)
    answer = done.stdout.strip()
    if done.returncode == 0 and answer:
        return answer
    done = command(["docker", "compose", "version"], check=False)
    text = (done.stdout + done.stderr).strip()
    match = re.search(r"\b([0-9]+\.[0-9]+\.[0-9]+)\b", text)
    if done.returncode != 0 or not match:
        refuse("docker compose version is not available")
    return match.group(1)


# --- проверка отчёта ---


def check_report(data: bytes, payload: dict, selected: list[str]) -> tuple[dict, list[dict]]:
    report = parse_json(data, "the report")
    if report.get("ok") is not True:
        refuse("the report is not successful", 1)
    if report.get("allowed_skips") != []:
        refuse("the report allowed skips; a split release has no skips", 1)
    if report.get("selected") != selected:
        refuse("the report selected other or differently ordered cases", 1)
    if report.get("images") != payload["images"] or \
            report.get("previous_images") != payload["previous_images"]:
        refuse("the report checked other images than the input", 1)
    for seam in ("test_seams", "seams"):
        if report.get(seam):
            refuse(f"the report names a test seam ({seam})", 1)
    cases = report.get("cases")
    if not isinstance(cases, list):
        refuse("the report has no case list", 1)
    names = [entry.get("name") if isinstance(entry, dict) else None for entry in cases]
    if names != selected:
        refuse("the report cases differ from the selected matrix", 1)
    for entry in cases:
        if not isinstance(entry, dict) or not isinstance(entry.get("name"), str):
            refuse("the report has an unreadable case entry", 1)
        status = entry.get("status")
        if status not in ("passed", "not_applicable"):
            refuse(f"case {entry.get('name')} is {status!r}; a split release accepts only "
                   "passed or a justified not_applicable", 1)
        if status == "not_applicable":
            if entry.get("name") != "update_retry_after_failure":
                refuse(f"case {entry.get('name')} is not_applicable, which is not allowed", 1)
            if not isinstance(entry.get("reason"), str) or not entry["reason"].strip():
                refuse("update_retry_after_failure is not_applicable without a reason", 1)
    return report, cases


def check_not_applicable(cases: list[dict]) -> dict | None:
    by_name = {entry["name"]: entry for entry in cases}
    retry = by_name["update_retry_after_failure"]
    if retry.get("status") != "not_applicable":
        return None
    update = by_name["update_between_releases"]
    details = update.get("details")
    if update.get("status") != "passed" or not isinstance(details, dict) \
            or details.get("migration") is not False:
        refuse("update_retry_after_failure is not_applicable without a passed "
               "no-migration update_between_releases", 1)
    from_schema = details.get("from_schema")
    to_schema = details.get("to_schema")
    if type(from_schema) is not int or type(to_schema) is not int \
            or from_schema <= 0 or to_schema <= 0 or from_schema != to_schema:
        refuse("update_retry_after_failure is not_applicable without equal positive "
               "schema numbers in update_between_releases", 1)
    return {"name": "update_retry_after_failure", "reason": retry["reason"],
            "justified_by": {"case": "update_between_releases",
                             "migration": False,
                             "from_schema": from_schema,
                             "to_schema": to_schema}}


def check_cleanup(cleanup, what: str) -> None:
    """Уборка доказана только положительным отчётом, а не отсутствием ошибок."""
    if not isinstance(cleanup, dict):
        refuse(f"{what} has no cleanup object", 1)
    if cleanup.get("ok") is not True:
        refuse(f"{what} cleanup is not ok", 1)
    if cleanup.get("errors") != []:
        refuse(f"{what} cleanup lists errors", 1)
    if cleanup.get("remaining") != {}:
        refuse(f"{what} cleanup lists remaining resources", 1)
    if not isinstance(cleanup.get("removed"), dict):
        refuse(f"{what} cleanup has no removed map", 1)
    if cleanup.get("retained"):
        refuse(f"{what} cleanup retains resources", 1)


def check_parallel_report(report: dict, jobs: int) -> dict:
    """Каждый runner-отчёт обязан назвать задачи, завершённых рабочих и ту же уборку."""
    fields = {key: report.get(key, ...) for key in ("jobs", "cleanup", "workers")}
    if any(value is ... for value in fields.values()):
        refuse("the report has no complete jobs, workers and cleanup proof", 1)
    if type(fields["jobs"]) is not int or fields["jobs"] != jobs:
        refuse("the report jobs number differs from the requested --jobs", 1)
    check_cleanup(fields["cleanup"], "the report")
    workers = fields["workers"]
    if not isinstance(workers, list):
        refuse("the report has no workers array", 1)
    selected = report.get("selected")
    if selected and not workers:
        refuse("the report has no workers for its selected cases", 1)
    indexes = set()
    for position, worker in enumerate(workers):
        if not isinstance(worker, dict):
            refuse(f"the report worker {position} is not an object", 1)
        index = worker.get("index")
        if type(index) is not int or index < 0 or index in indexes:
            refuse(f"the report worker {position} has a bad index", 1)
        indexes.add(index)
        for key in ("group", "nonce"):
            if not isinstance(worker.get(key), str) or not worker[key]:
                refuse(f"the report worker {position} has no {key}", 1)
        cases = worker.get("cases")
        if not isinstance(cases, list) or not cases \
                or any(not isinstance(name, str) for name in cases):
            refuse(f"the report worker {position} has no case list", 1)
        if worker.get("complete") is not True:
            refuse(f"the report worker {position} did not complete", 1)
    if report.get("retained"):
        refuse("the report retains resources", 1)
    return fields["cleanup"]


def check_ownership(data: bytes, jobs: int, report_cleanup: dict | None) -> str:
    document = parse_json(data, "the ownership report")
    if document.get("kind") != KIND_OWNERSHIP:
        refuse("the ownership report has the wrong kind", 1)
    if type(document.get("version")) is not int \
            or document["version"] != OWNERSHIP_VERSION:
        refuse("the ownership report has the wrong version", 1)
    if document.get("status") != "cleaned":
        refuse("the ownership report is not cleaned", 1)
    if document.get("ok") is not True:
        refuse("the ownership report is not ok", 1)
    if type(document.get("jobs")) is not int or document["jobs"] != jobs:
        refuse("the ownership report jobs number differs from the requested --jobs", 1)
    if report_cleanup is None:
        refuse("the ownership report has no matching report cleanup", 1)
    check_cleanup(document.get("cleanup"), "the ownership report")
    if document["cleanup"] != report_cleanup:
        refuse("the ownership cleanup differs from the report cleanup", 1)
    if document.get("retained"):
        refuse("the ownership report retains resources", 1)
    return sha256_bytes(data)


# --- долговечный журнал уборки вне рабочей копии ---
#
# Задача воркера может быть отменена: носитель не соберёт `.compose-out`, а терминальная
# задача удалит и рабочую копию. Поэтому настоящие report/ownership живут в приватном
# каталоге состояния этой машины, привязанном к UUID/попытке задачи, входу и Docker-
# демону, а в `.compose-out` едут только их копии для сбора. После удаления копии
# `recover` находит журнал по тем же UUID/попытке и проверяет привязку до уборки.


def state_root() -> Path:
    """Каталог состояния пользователя: XDG_STATE_HOME или HOME/.local/state."""
    xdg = os.environ.get("XDG_STATE_HOME")
    if xdg:
        root = Path(xdg)
        if not root.is_absolute():
            refuse("XDG_STATE_HOME must be an absolute path")
        return root
    home = os.environ.get("HOME")
    if not home:
        try:
            home = str(Path.home())
        except RuntimeError:
            home = ""
    if not home or not Path(home).is_absolute():
        refuse("HOME must be an absolute path to keep the recovery ledger")
    return Path(home) / ".local" / "state"


def ensure_plain_directories(path: Path) -> None:
    """Создать недостающие каталоги и отвергнуть символическую ссылку в компоненте."""
    path = Path(path)
    if not path.is_absolute():
        refuse(f"{path} is not an absolute path")
    anchor = Path(path.anchor)
    current = anchor
    for part in path.relative_to(anchor).parts:
        current = current / part
        try:
            info = os.lstat(current)
        except FileNotFoundError:
            try:
                os.mkdir(current, 0o700)
            except OSError as error:
                refuse(f"cannot create {current}: {error.strerror}")
            info = os.lstat(current)
        if stat.S_ISLNK(info.st_mode):
            refuse(f"{current} is a symlink")
        if not stat.S_ISDIR(info.st_mode):
            refuse(f"{current} is not a directory")


def check_plain_directories(path: Path) -> None:
    """Только чтение: каждый компонент уже существует, обычный каталог и не ссылка."""
    path = Path(path)
    if not path.is_absolute():
        refuse(f"{path} is not an absolute path")
    anchor = Path(path.anchor)
    current = anchor
    for part in path.relative_to(anchor).parts:
        current = current / part
        try:
            info = os.lstat(current)
        except FileNotFoundError:
            refuse(f"{current} does not exist")
        if stat.S_ISLNK(info.st_mode):
            refuse(f"{current} is a symlink")
        if not stat.S_ISDIR(info.st_mode):
            refuse(f"{current} is not a directory")


def private_directory(path: Path, *, create: bool = False) -> None:
    """Свой каталог журнала: обычный, не ссылка, только этого пользователя и 0700."""
    path = Path(path)
    try:
        info = os.lstat(path)
    except FileNotFoundError:
        if not create:
            refuse(f"the recovery ledger {path} does not exist")
        try:
            os.mkdir(path, 0o700)
        except OSError as error:
            refuse(f"cannot create {path}: {error.strerror}")
        info = os.lstat(path)
    if stat.S_ISLNK(info.st_mode):
        refuse(f"{path} is a symlink")
    if not stat.S_ISDIR(info.st_mode):
        refuse(f"{path} is not a directory")
    if info.st_uid != os.geteuid():
        refuse(f"{path} is not owned by this user")
    if info.st_mode & 0o077:
        refuse(f"{path} is not a private directory")


def evidence_directory(job: str, attempt: int, *, create: bool,
                       forbidden: Path | None = None) -> Path:
    """Предсказуемый приватный каталог попытки: <state>/canterlot-compose-e2e/<uuid>/<n>."""
    base = state_root() / EVIDENCE_DIR
    if forbidden is not None:
        real = Path(os.path.realpath(base))
        if real == forbidden.resolve() or real.is_relative_to(forbidden.resolve()):
            refuse("the recovery ledger must be outside the job checkout")
    job_dir = base / job
    target = job_dir / str(attempt)
    if create:
        ensure_plain_directories(job_dir)
        private_directory(base)
        private_directory(job_dir)
        try:
            os.mkdir(target, 0o700)
        except FileExistsError:
            refuse(f"recovery evidence for job {job} attempt {attempt} already exists")
        except OSError as error:
            refuse(f"cannot create {target}: {error.strerror}")
        private_directory(target)
        return target
    for path in (base, job_dir, target):
        try:
            info = os.lstat(path)
        except FileNotFoundError:
            refuse(f"there is no recovery evidence for job {job} attempt {attempt}")
        if stat.S_ISLNK(info.st_mode):
            refuse(f"the recovery ledger {path} is a symlink")
        if not stat.S_ISDIR(info.st_mode):
            refuse(f"the recovery ledger {path} is not a directory")
    check_plain_directories(base)
    private_directory(base)
    private_directory(job_dir)
    private_directory(target)
    return target


def binding_document(job: str, attempt: int, directory: str, input_sha: str,
                     payload: dict, daemon: str, part: str) -> dict:
    return {"format": EVIDENCE_FORMAT, "kind": KIND_EVIDENCE,
            "job": {"uuid": job, "attempt": attempt, "dir": directory},
            "input_sha256": input_sha, "sha": payload["sha"], "version": payload["version"],
            "part": part, "daemon": daemon, "created_at": utcnow()}


def write_binding(directory: Path, document: dict) -> None:
    write_atomic(directory / "binding.json",
                 json.dumps(document, separators=(",", ":"), ensure_ascii=False).encode() + b"\n",
                 mode=0o600)


def read_binding(directory: Path, job: str, attempt: int, directory_name: str,
                 input_sha: str) -> dict:
    """Проверить привязку до явной уборки: задача, попытка, вход и демон те же."""
    data = read_bytes(directory / "binding.json", MAX_BINDING, "the recovery binding",
                      nofollow=True)
    document = parse_json(data, "the recovery binding")
    if set(document) != EVIDENCE_KEYS:
        refuse("the recovery binding has the wrong fields")
    if document["format"] != EVIDENCE_FORMAT or document["kind"] != KIND_EVIDENCE:
        refuse("the recovery binding has the wrong format")
    identity = document["job"]
    if not isinstance(identity, dict) or set(identity) != EVIDENCE_JOB_KEYS:
        refuse("the recovery binding has no job identity")
    if identity != {"uuid": job, "attempt": attempt, "dir": directory_name}:
        refuse("the recovery binding belongs to another job or attempt")
    if document["input_sha256"] != input_sha:
        refuse("the recovery ledger belongs to another input")
    require_sha(document["sha"], "the recovery binding sha")
    require_version(document["version"], "the recovery binding version")
    if document["part"] not in (CORE, UPDATER, "all"):
        refuse("the recovery binding has an unknown part")
    if not isinstance(document["daemon"], str) or not DAEMON_RE.fullmatch(document["daemon"]):
        refuse("the recovery binding has no Docker daemon id")
    if not isinstance(document["created_at"], str) or not ISO_RE.fullmatch(document["created_at"]):
        refuse("the recovery binding has no creation time")
    return document


def collect_evidence(out: Path, evidence: Path) -> list[str]:
    """Скопировать в .compose-out только обычные report/ownership и журналы ошибок."""
    problems = []
    for name, limit in (("report.json", MAX_REPORT),
                        ("report.json.ownership.json", MAX_OWNERSHIP)):
        source = evidence / name
        try:
            info = os.lstat(source)
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(info.st_mode) or not stat.S_ISREG(info.st_mode):
            problems.append(f"{name} is not a regular file")
            continue
        if info.st_size > limit:
            problems.append(f"{name} is larger than {limit} bytes")
            continue
        try:
            data = read_bytes(source, limit, name, nofollow=True)
        except Problem as error:
            problems.append(str(error))
            continue
        write_atomic(out / name, data, mode=0o644)
    logs = evidence / "report-logs"
    try:
        info = os.lstat(logs)
    except FileNotFoundError:
        return problems
    if stat.S_ISLNK(info.st_mode) or not stat.S_ISDIR(info.st_mode):
        problems.append("the failure logs are not a plain directory")
        return problems
    destination = out / "report-logs"
    destination.mkdir(mode=0o700)
    for count, name in enumerate(sorted(os.listdir(logs))):
        if count >= MAX_LOGS:
            problems.append(f"there are more than {MAX_LOGS} failure logs")
            break
        source = logs / name
        try:
            meta = os.lstat(source)
        except OSError as error:
            problems.append(f"the failure log {name}: {error.strerror}")
            continue
        if stat.S_ISLNK(meta.st_mode) or not stat.S_ISREG(meta.st_mode):
            problems.append(f"the failure log {name} is not a regular file")
            continue
        if meta.st_size > MAX_LOG:
            problems.append(f"the failure log {name} is larger than {MAX_LOG} bytes")
            continue
        try:
            data = read_bytes(source, MAX_LOG, f"the failure log {name}", nofollow=True)
        except Problem as error:
            problems.append(str(error))
            continue
        write_atomic(destination / name, data, mode=0o644)
    return problems


# --- запись и чтение частей ---


def part_evidence(payload: dict, selected: list[str], job: str, attempt: int,
                  directory: str, jobs: int, docker: dict, speech: dict, environment: dict,
                  previous_version: str) -> dict:
    return {"format": FORMAT, "kind": KIND_PART,
            "job": {"uuid": job, "attempt": attempt, "dir": directory},
            "input_sha256": "", "sha": payload["sha"], "version": payload["version"],
            "part": "", "jobs": jobs, "rehearsal": payload["rehearsal"],
            "matrix": {"list": payload["matrix"], "selected": selected},
            "checkout": {"head": payload["sha"], "clean": True, "toplevel": True},
            "images": {"candidate": payload["images"], "previous": payload["previous_images"],
                       "after": {}},
            "docker": docker, "speech": speech, "environment": environment,
            "previous_version": previous_version,
            "report": None, "ownership": None, "started_at": utcnow(), "finished_at": utcnow(),
            "duration_seconds": 0.0, "exit_code": 1, "temp_clean": True,
            "cleanup_required": True}


def read_part(outputs_root: Path, job: str, expected_part: str, payload: dict,
              input_sha: str, flag_rehearsal: bool, cwd: Path) -> tuple[dict, list[dict], dict]:
    job = require_uuid(job, "the job id")
    root_real = Path(os.path.realpath(outputs_root))
    path = outputs_root / job
    real = Path(os.path.realpath(path))
    if real.name != job or real.parent != root_real:
        refuse(f"job {job} is not a directory of the job outputs root")
    if path.is_symlink():
        refuse(f"the job directory of {job} is a symlink")
    if not real.is_dir():
        refuse(f"there are no collected outputs for job {job}")
    if real == cwd.resolve() or real.is_relative_to(cwd.resolve()):
        refuse(f"the outputs of job {job} lie inside the working copy")
    collected = real / ".compose-out"
    if collected.is_symlink() or not collected.is_dir():
        refuse(f"job {job} collected no .compose-out directory or it is a symlink")
    if Path(os.path.realpath(collected)) != collected:
        refuse(f"the .compose-out directory of job {job} goes through a symlink")
    for dirpath, dirnames, filenames in os.walk(collected, followlinks=False):
        for name in dirnames + filenames:
            item = Path(dirpath) / name
            info = os.lstat(item)
            if stat.S_ISLNK(info.st_mode):
                refuse(f"the outputs of job {job} contain a symlink")
            if name in dirnames and not stat.S_ISDIR(info.st_mode):
                refuse(f"the outputs of job {job} contain an unusual directory")
            if name in filenames and not stat.S_ISREG(info.st_mode):
                refuse(f"the outputs of job {job} contain an unusual file")
    part_bytes = read_bytes(collected / "part.json", MAX_PART, f"the part record of job {job}",
                            nofollow=True)
    part = parse_json(part_bytes, f"the part record of job {job}")
    if set(part) != PART_KEYS:
        missing = sorted(PART_KEYS - set(part))
        extra = sorted(set(part) - PART_KEYS)
        refuse(f"the part record of job {job} has the wrong fields (missing: "
               f"{', '.join(missing) or 'none'}; extra: {', '.join(extra) or 'none'})")
    if type(part["format"]) is not int or part["format"] != FORMAT \
            or part["kind"] != KIND_PART:
        refuse(f"the part record of job {job} has the wrong format")
    if part["cleanup_required"] is not True:
        refuse(f"the part record of job {job} does not require cleanup proof")
    job_info = part["job"]
    if not isinstance(job_info, dict) or set(job_info) != {"uuid", "attempt", "dir"}:
        refuse(f"the part record of job {job} has no job identity")
    if job_info["uuid"] != job:
        refuse(f"the part record of job {job} names another job")
    attempt = job_info["attempt"]
    if type(attempt) is not int or attempt < 1:
        refuse(f"the part record of job {job} has a bad attempt")
    want_dir = job if attempt == 1 else f"{job}-{attempt}"
    if job_info["dir"] != want_dir:
        refuse(f"the part record of job {job} has an inconsistent attempt directory")
    if part["input_sha256"] != input_sha:
        refuse(f"job {job} ran another input file")
    if part["sha"] != payload["sha"] or part["version"] != payload["version"]:
        refuse(f"job {job} ran another commit or version")
    if part["rehearsal"] is not payload["rehearsal"] or \
            part["rehearsal"] is not flag_rehearsal:
        refuse(f"job {job} rehearsal flag does not match the request")
    if part["part"] != expected_part:
        refuse(f"job {job} is part {part['part']!r}, expected {expected_part!r}")
    if type(part["jobs"]) is not int or not 1 <= part["jobs"] <= 4:
        refuse(f"job {job} has a bad --jobs value")
    matrix = part["matrix"]
    if not isinstance(matrix, dict) or set(matrix) != {"list", "selected"}:
        refuse(f"job {job} has no matrix")
    if matrix["list"] != payload["matrix"]:
        refuse(f"job {job} ran another case list than the input")
    selected = part_cases(payload["matrix"], expected_part)
    if matrix["selected"] != selected:
        refuse(f"job {job} selected other cases than its part")
    checkout = part["checkout"]
    if not isinstance(checkout, dict) or set(checkout) != {"head", "clean", "toplevel"} \
            or checkout != {"head": payload["sha"], "clean": True, "toplevel": True}:
        refuse(f"job {job} did not prove a clean checkout of the input commit")
    images = part["images"]
    if not isinstance(images, dict) or set(images) != {"candidate", "previous", "after"} \
            or not isinstance(images["after"], dict) \
            or set(images["after"]) != {"candidate", "previous"}:
        refuse(f"job {job} has no image evidence")
    for key in ("candidate", "previous"):
        if images.get(key) != payload["images" if key == "candidate"
                                        else "previous_images"]:
            refuse(f"job {job} ran other {key} images than the input")
        if images["after"].get(key) != images[key]:
            refuse(f"job {job} saw the {key} image ids change during the run")
    docker = part["docker"]
    if not isinstance(docker, dict) or set(docker) != {"id", "server_version", "api_version",
                                                       "compose_version"}:
        refuse(f"job {job} has no Docker evidence")
    if not isinstance(docker["id"], str) or not DAEMON_RE.fullmatch(docker["id"]):
        refuse(f"job {job} has no Docker daemon id")
    for key in ("server_version", "api_version", "compose_version"):
        if not isinstance(docker[key], str) or not docker[key] or len(docker[key]) > 64:
            refuse(f"job {job} has a bad Docker {key}")
    speech = part["speech"]
    if not isinstance(speech, dict) or set(speech) != {"mode", "image"}:
        refuse(f"job {job} has no speech evidence")
    if speech["mode"] == "container":
        require_image_id(speech["image"], f"job {job} speech image")
    elif speech["mode"] == "system" and speech["image"] is None:
        pass
    elif speech["mode"] == "unused" and speech["image"] is None \
            and "dictation_live_and_final" not in selected:
        pass
    else:
        refuse(f"job {job} has an unknown speech mode")
    environment = part["environment"]
    if not isinstance(environment, dict) \
            or set(environment) != {"docker_api_version_set", "seams",
                                    "speech_model_override"} \
            or environment.get("docker_api_version_set") is not False \
            or environment.get("seams") != [] \
            or not isinstance(environment.get("speech_model_override"), bool):
        refuse(f"job {job} ran with a test seam or a Docker API override")
    if not payload["rehearsal"] and environment["speech_model_override"]:
        refuse(f"job {job} overrode the speech model repository")
    require_version(part["previous_version"], f"job {job} previous version")
    if not payload["rehearsal"] and \
            version_key(part["previous_version"]) >= version_key(payload["version"]):
        refuse(f"job {job} did not use an older previous release")
    if part["exit_code"] != 0 or part["temp_clean"] is not True:
        refuse(f"job {job} did not finish cleanly")
    for key in ("started_at", "finished_at"):
        if not isinstance(part[key], str) or not ISO_RE.fullmatch(part[key]):
            refuse(f"job {job} has a bad {key}")
    if not isinstance(part["duration_seconds"], (int, float)) or part["duration_seconds"] < 0:
        refuse(f"job {job} has a bad duration")
    report_info = part["report"]
    if not isinstance(report_info, dict) or set(report_info) != {"path", "sha256"} \
            or report_info["path"] != "report.json":
        refuse(f"job {job} did not name its report")
    report_path = collected / report_info["path"]
    report_bytes = read_bytes(report_path, MAX_REPORT, f"the report of job {job}",
                              nofollow=True)
    if sha256_bytes(report_bytes) != report_info["sha256"]:
        refuse(f"the report of job {job} changed after the run")
    report_doc, cases = check_report(report_bytes, payload, selected)
    ownership_info = part["ownership"]
    ownership_path = collected / "report.json.ownership.json"
    ownership_present = ownership_path.exists() or ownership_path.is_symlink()
    report_cleanup = check_parallel_report(report_doc, part["jobs"])
    ownership = None
    if ownership_info is None:
        refuse(f"job {job} did not produce the required ownership report")
    else:
        if not isinstance(ownership_info, dict) \
                or set(ownership_info) != {"path", "sha256"} \
                or ownership_info["path"] != "report.json.ownership.json":
            refuse(f"job {job} did not name its ownership report")
        if not ownership_present or ownership_path.is_symlink():
            refuse(f"job {job} has no ordinary bound ownership report")
        ownership = check_ownership(read_bytes(ownership_path, MAX_OWNERSHIP,
                                               f"the ownership report of job {job}",
                                               nofollow=True),
                                    part["jobs"], report_cleanup)
        if ownership != ownership_info["sha256"]:
            refuse(f"the ownership report of job {job} changed after the run")
    evidence = {"uuid": job, "attempt": attempt, "dir": job_info["dir"],
                "part": expected_part, "daemon": docker["id"],
                "docker": {key: docker[key] for key in ("server_version", "api_version",
                                                        "compose_version")},
                "part_sha256": sha256_bytes(part_bytes),
                "report_sha256": report_info["sha256"], "ownership_sha256": ownership,
                "previous_version": part["previous_version"],
                "started_at": part["started_at"], "finished_at": part["finished_at"],
                "duration_seconds": part["duration_seconds"], "jobs": part["jobs"],
                "speech": part["speech"]}
    return part, cases, evidence


# --- подкоманды ---


def check_input_output(out: Path, root: Path) -> None:
    """Вход можно писать вне копии или только в игнорируемый каталог подготовки."""
    root_real = root.resolve()
    given = Path(os.path.abspath(out))
    if out.is_symlink():
        refuse("the input must not be a symlink")
    resolved = out.resolve()
    try:
        relative = given.relative_to(root_real)
    except ValueError:
        if resolved.is_relative_to(root_real):
            refuse("the input path goes through a symlink into the checkout")
        return
    deploy = Path(".superpowers") / "deploy"
    if relative == deploy or not relative.is_relative_to(deploy):
        refuse("the input must be outside the checkout or under .superpowers/deploy")
    current = root_real
    for part in relative.parts[:-1]:
        current = current / part
        if current.is_symlink():
            refuse("the input path goes through a symlink")
        if not current.is_dir():
            refuse(f"the input directory {current} does not exist")
    name = str(relative)
    if git(root, "ls-files", "--", name).stdout.strip():
        refuse("the input path is tracked by git")
    if git(root, "check-ignore", "-q", "--", name, check=False).returncode != 0:
        refuse("the input path is not ignored by git")


def cmd_input(args) -> int:
    root = repo_root()
    out = Path(args.out)
    for source in (args.images, args.previous_images):
        if out.resolve() == Path(source).resolve():
            refuse("the input must not overwrite an images file")
    sha = require_sha(args.sha, "--sha")
    version = require_version(args.version, "--version")
    prepare = require_uuid(args.prepare_id, "--prepare-id")
    check_input_output(out, root)
    check_clean_source(root, sha, None if args.rehearsal else version)
    matrix = case_list(root)
    images = read_images(args.images, "the candidate images")
    previous = read_images(args.previous_images, "the previous images", previous=True)
    payload = {"format": FORMAT, "kind": KIND_INPUT, "sha": sha, "version": version,
               "prepare_id": prepare, "rehearsal": bool(args.rehearsal),
               "matrix": matrix, "images": images, "previous_images": previous}
    validate_input(payload, "the input")
    raw = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode() + b"\n"
    if len(raw) > MAX_INPUT:
        refuse(f"the input is {len(raw)} bytes, the limit is {MAX_INPUT}")
    write_atomic(Path(args.out), raw, mode=0o644, exclusive=True)
    print(f"compose-e2e runner: input written to {args.out} "
          f"({sha256_bytes(raw)}; {len(matrix)} cases, {CORE_COUNT}+{UPDATER_COUNT}; "
          f"rehearsal={str(bool(args.rehearsal)).lower()})")
    return 0


def cmd_encode(args) -> int:
    _payload, raw, _sha = read_input(Path(args.input))
    encoded = base64.b64encode(raw).decode("ascii")
    if len(encoded) > MAX_INPUT_B64:
        refuse(f"the encoded input is {len(encoded)} bytes, the limit is {MAX_INPUT_B64}")
    print(encoded)
    return 0


class StreamFailure(Exception):
    """Поток образов не разобрался; после этого оба процесса всё равно надо погасить."""


def scrub_ref_annotations(value) -> None:
    """Убрать из OCI index имена ссылок: загрузка не должна вернуть теги по ним."""
    if isinstance(value, dict):
        for key, item in list(value.items()):
            if key == "annotations" and isinstance(item, dict):
                for name in list(item):
                    if name in ("org.opencontainers.image.ref.name",
                                "io.containerd.image.name",
                                "io.containerd.image.ref.name") \
                            or name.endswith(".ref.name"):
                        del item[name]
                if not item:
                    del value[key]
            else:
                scrub_ref_annotations(item)
    elif isinstance(value, list):
        for item in value:
            scrub_ref_annotations(item)


def close_quietly(stream) -> None:
    if stream is not None:
        try:
            stream.close()
        except OSError:
            pass


def reap(process: subprocess.Popen) -> int:
    """Дождаться процесса, но не ждать вечно процесс, застрявший на закрытом канале."""
    try:
        return process.wait(timeout=30)
    except subprocess.TimeoutExpired:
        process.kill()
        try:
            return process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            return -9


def add_json_member(archive: tarfile.TarFile, name: str, value) -> None:
    data = json.dumps(value, separators=(",", ":")).encode()
    info = tarfile.TarInfo(name)
    info.size = len(data)
    info.mtime = int(datetime.datetime.now(datetime.UTC).timestamp())
    archive.addfile(info, io.BytesIO(data))


def remote_daemon_id(host: str) -> str:
    answer = command(["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", host,
                      "docker info --format {{.ID}}"], timeout=60,
                     check=False).stdout.strip()
    if DAEMON_RE.fullmatch(answer):
        return answer
    answer = command(["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", host,
                      "docker info --format {{json .}}"], timeout=60,
                     check=False).stdout.strip()
    try:
        document = json.loads(answer)
    except json.JSONDecodeError:
        document = {}
    answer = document.get("ID") if isinstance(document, dict) else None
    if isinstance(answer, str) and DAEMON_RE.fullmatch(answer):
        return answer
    refuse("the destination daemon returned no id; is Docker reachable there?")


def cmd_transfer(args) -> int:
    if os.environ.get("DOCKER_API_VERSION"):
        refuse("DOCKER_API_VERSION is set; the runner never overrides the Docker API version")
    payload, _raw, _sha = read_input(Path(args.input))
    host = args.host
    if not HOST_RE.fullmatch(host):
        refuse("--host must be a plain SSH alias from the operator configuration")
    local = docker_daemon_id()
    probe = command(["ssh", "-G", host], timeout=15, check=False)
    if probe.returncode != 0 or not re.search(r"(?m)^hostname ", probe.stdout):
        refuse(f"ssh alias {host} is not configured")
    remote = remote_daemon_id(host)
    if remote == local:
        refuse("the destination daemon is the local one; split parts must use different "
               "Docker daemons")
    ids = []
    for key in ("images", "previous_images"):
        for name in IMAGES:
            image = payload[key][name]["id"]
            if image not in ids:
                ids.append(image)
    inspect_images(ids)
    save_errors = tempfile.TemporaryFile()
    save = subprocess.Popen(["docker", "save", *ids], stdout=subprocess.PIPE,
                            stderr=save_errors)
    # Docker 29.9.3 не понимает `-i -`: образы приходят на stdin самой команды.
    load_command = shlex.join(["docker", "image", "load"])
    load = subprocess.Popen(["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", host,
                             load_command], stdin=subprocess.PIPE)
    failure = None
    held = {}
    try:
        with tarfile.open(fileobj=load.stdin, mode="w|") as out:
            with tarfile.open(fileobj=save.stdout, mode="r|") as source:
                for member in source:
                    if member.name in ("manifest.json", "index.json", "repositories"):
                        if member.name != "repositories":
                            held[member.name] = source.extractfile(member).read()
                        continue
                    body = source.extractfile(member)
                    out.addfile(member, body)
            if "manifest.json" not in held:
                raise StreamFailure("docker save produced no manifest")
            manifest = json.loads(held["manifest.json"])
            if not isinstance(manifest, list):
                raise StreamFailure("docker save produced an unexpected manifest")
            for entry in manifest:
                if not isinstance(entry, dict):
                    raise StreamFailure("docker save produced an unexpected manifest")
                # Загрузка по id не должна вернуть теги: чужой тег на той стороне
                # переназначился бы на этот образ.
                entry["RepoTags"] = None
            add_json_member(out, "manifest.json", manifest)
            if "index.json" in held:
                index = json.loads(held["index.json"])
                if not isinstance(index, dict):
                    raise StreamFailure("docker save produced an unexpected OCI index")
                scrub_ref_annotations(index)
                add_json_member(out, "index.json", index)
    except (BrokenPipeError, OSError, tarfile.TarError, StreamFailure,
            json.JSONDecodeError) as error:
        failure = f"the image stream broke: {error}"
    finally:
        # Закрыть оба конца до ожидания: иначе docker save может остаться на полном
        # канале, а docker load — на недочитанном stdin, и wait() повиснет.
        close_quietly(load.stdin)
        close_quietly(save.stdout)
        save_code = reap(save)
        load_code = reap(load)
    save_errors.seek(0)
    save_err = save_errors.read().decode(errors="replace").strip()
    save_errors.close()
    if load_code != 0:
        refuse(f"docker image load on {host} failed with {load_code}", 1)
    if save_code != 0:
        refuse(f"docker save failed: {save_err.splitlines()[0] if save_err else save_code}", 1)
    if failure:
        refuse(failure, 1)
    remote_inspect = shlex.join(["docker", "image", "inspect", "--format", "{{json .}}", *ids])
    answer = command(["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", host,
                      remote_inspect], timeout=300)
    found = set()
    for line in answer.stdout.splitlines():
        if not line.strip():
            continue
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            refuse("the destination returned unreadable image data", 1)
        if entry.get("Id") in ids:
            found.add(entry["Id"])
    missing = [image for image in ids if image not in found]
    if missing:
        refuse(f"the destination has {len(ids) - len(missing)} of {len(ids)} images; "
               f"first missing {missing[0]}", 1)
    print(f"compose-e2e runner: transferred {len(ids)} exact images to {host} "
          f"(local daemon {local}, destination {remote})")
    return 0


def cmd_run(args) -> int:
    encoded = args.input_b64
    if not isinstance(encoded, str) or not BASE64_RE.fullmatch(encoded) or len(encoded) % 4:
        refuse("--input-b64 is not one base64 line")
    if len(encoded) > MAX_INPUT_B64:
        refuse(f"--input-b64 is {len(encoded)} bytes, the limit is {MAX_INPUT_B64}")
    try:
        raw = base64.b64decode(encoded, validate=True)
    except (binascii.Error, ValueError):
        refuse("--input-b64 is not valid base64")
    if len(raw) > MAX_INPUT:
        refuse(f"the decoded input is {len(raw)} bytes, the limit is {MAX_INPUT}")
    if sha256_bytes(raw) != args.input_sha256:
        refuse("--input-sha256 does not match the decoded input")
    payload = validate_input(parse_json(raw, "the input"), "the input")
    root = repo_root()
    cwd = Path.cwd().resolve()
    if cwd != root.resolve():
        refuse("run must be invoked from the root of the job checkout")
    job, attempt, directory = job_identity(cwd)
    out = root / ".compose-out"
    if out.exists() or out.is_symlink():
        refuse(".compose-out already exists in this job")
    check_clean_source(root, payload["sha"],
                       None if payload["rehearsal"] else payload["version"])
    matrix = case_list(root)
    if matrix != payload["matrix"]:
        refuse("the staged checkout lists other cases than the input")
    selected = part_cases(matrix, args.part)
    if not 1 <= args.jobs <= 4:
        refuse("--jobs must be 1..4")
    if os.environ.get("DOCKER_API_VERSION"):
        refuse("DOCKER_API_VERSION is set; the runner never overrides the Docker API version")
    seams = seam_environment()
    if seams:
        refuse(f"test seam environment is set: {', '.join(seams)}")
    speech_override = bool(os.environ.get("CANTERLOT_E2E_SPEECH_MODEL_REPO"))
    if speech_override and not payload["rehearsal"]:
        refuse("CANTERLOT_E2E_SPEECH_MODEL_REPO overrides the speech model that was "
               "actually verified; a release run must use the default model")
    docker = probe_docker()
    _candidate, _previous, previous_version = verify_images(
        payload, labels=not payload["rehearsal"])
    input_sha = sha256_bytes(raw)
    ledger = evidence_directory(job, attempt, create=True, forbidden=root)
    write_binding(ledger, binding_document(job, attempt, directory, input_sha, payload,
                                           docker["id"], args.part))
    temp = Path(tempfile.mkdtemp(prefix="compose-e2e-runner."))
    os.chmod(temp, 0o700)
    code = 1
    evidence = None
    try:
        images_file = temp / "images.json"
        previous_file = temp / "previous-images.json"
        images_file.write_text(json.dumps(payload["images"], sort_keys=True) + "\n")
        previous_file.write_text(json.dumps(payload["previous_images"], sort_keys=True) + "\n")
        if "dictation_live_and_final" in selected:
            speech, extra_env = prepare_speech(temp)
        else:
            speech, extra_env = {"mode": "unused", "image": None}, {}
        environment = {"docker_api_version_set": False, "seams": [],
                       "speech_model_override": speech_override}
        report_path = ledger / "report.json"
        child_tmp = ledger / "tmp"
        child_tmp.mkdir(mode=0o700)
        out.mkdir(mode=0o700)
        evidence = part_evidence(payload, selected, job, attempt, directory, args.jobs,
                                 docker, speech, environment, previous_version)
        started = datetime.datetime.now(datetime.UTC)
        argv = ["bash", str(root / "scripts/compose-e2e/run.sh"),
                "--images", str(images_file), "--previous-images", str(previous_file),
                "--report", str(report_path), "--jobs", str(args.jobs),
                "--require-cleanup"]
        for name in selected:
            argv += ["--case", name]
        child_env = dict(os.environ)
        child_env.update(extra_env)
        child_env["LC_ALL"] = "C"
        # Рабочие каталоги и заголовок владения остаются рядом с журналом: явная уборка
        # после отмены проверяет тот же tmpdir, а не случайный /tmp следующей сессии.
        child_env["TMPDIR"] = str(child_tmp)
        try:
            code = subprocess.run(argv, cwd=root, env=child_env).returncode
        except KeyboardInterrupt:
            code = 130
        except OSError as error:
            print(f"compose-e2e runner: cannot start the end-to-end check: {error}",
                  file=sys.stderr)
            code = 1
        finally:
            finished = datetime.datetime.now(datetime.UTC)
    finally:
        shutil.rmtree(temp, ignore_errors=True)
        temp_clean = not temp.exists()
    if evidence is None:
        shutil.rmtree(out, ignore_errors=True)
        return 1
    evidence["started_at"] = started.strftime("%Y-%m-%dT%H:%M:%SZ")
    evidence["finished_at"] = finished.strftime("%Y-%m-%dT%H:%M:%SZ")
    evidence["duration_seconds"] = round((finished - started).total_seconds(), 1)
    evidence["temp_clean"] = temp_clean
    if not temp_clean:
        code = code or 1
    evidence["part"] = args.part
    evidence["input_sha256"] = input_sha
    try:
        after_candidate, after_previous, _ = verify_images(payload, labels=False)
        evidence["images"]["after"] = {"candidate": after_candidate,
                                       "previous": after_previous}
    except Problem as error:
        print(f"compose-e2e runner: cannot re-check the images: {error}", file=sys.stderr)
        evidence["images"]["after"] = {}
        code = code or 1
    report_doc = None
    if not report_path.is_file() or report_path.is_symlink():
        print("compose-e2e runner: the run produced no regular report", file=sys.stderr)
        code = code or 1
        evidence["report"] = None
    else:
        report_bytes = read_bytes(report_path, MAX_REPORT, "the report", nofollow=True)
        evidence["report"] = {"path": "report.json",
                              "sha256": sha256_bytes(report_bytes)}
        try:
            report_doc, _cases = check_report(report_bytes, payload, selected)
        except Problem as error:
            print(f"compose-e2e runner: {error}", file=sys.stderr)
            code = code or 1
    ownership_path = ledger / "report.json.ownership.json"
    ownership_present = ownership_path.exists() or ownership_path.is_symlink()
    ownership_info = None
    report_cleanup = None
    if report_doc is not None:
        try:
            report_cleanup = check_parallel_report(report_doc, evidence["jobs"])
        except Problem as error:
            print(f"compose-e2e runner: {error}", file=sys.stderr)
            code = code or 1
    if ownership_present:
        if ownership_path.is_symlink():
            print("compose-e2e runner: the ownership report is a symlink", file=sys.stderr)
            code = code or 1
        else:
            try:
                ownership_bytes = read_bytes(ownership_path, MAX_OWNERSHIP,
                                             "the ownership report", nofollow=True)
                ownership_info = {"path": ownership_path.name,
                                  "sha256": check_ownership(ownership_bytes,
                                                            evidence["jobs"],
                                                            report_cleanup)}
            except Problem as error:
                print(f"compose-e2e runner: {error}", file=sys.stderr)
                code = code or 1
    else:
        # Runner всегда просит положительную уборку, даже при --jobs 1: без журнала
        # владения отмена или сбой уборки остались бы без доказательства.
        print("compose-e2e runner: the run produced no ownership ledger",
              file=sys.stderr)
        code = code or 1
    if not ownership_present and report_cleanup is not None:
        print("compose-e2e runner: the report has cleanup proof without an "
              "ownership report", file=sys.stderr)
        code = code or 1
    evidence["ownership"] = ownership_info
    evidence["exit_code"] = 0 if code == 0 else (code or 1)
    for problem in collect_evidence(out, ledger):
        print(f"compose-e2e runner: cannot collect the recovery evidence: {problem}",
              file=sys.stderr)
        code = code or 1
        evidence["exit_code"] = code or 1
    write_atomic(out / "part.json",
                 json.dumps(evidence, indent=1, ensure_ascii=False).encode() + b"\n",
                 mode=0o600)
    return evidence["exit_code"] if code != 0 else 0


def outputs_root() -> Path:
    config = os.environ.get("CANTERLOT_WORKER_CONFIG") \
        or os.path.expanduser("~/.config/canterlot/worker.toml")
    try:
        with open(config, "rb") as handle:
            settings = tomllib.load(handle)
    except (OSError, tomllib.TOMLDecodeError) as error:
        refuse(f"cannot read the worker config {config}: {type(error).__name__}")
    data = settings.get("data_dir")
    if not isinstance(data, str) or not os.path.isabs(data):
        refuse(f"{config} has no absolute data_dir")
    return Path(data) / "job-outputs"


def cmd_verify(args) -> int:
    input_path = Path(args.input)
    out_path = Path(args.out)
    if out_path.resolve() == input_path.resolve():
        refuse("the summary must not overwrite the input")
    payload, _raw, input_sha = read_input(input_path)
    flag = bool(args.rehearsal)
    if payload["rehearsal"] is not flag:
        refuse("--rehearsal must match the input; a rehearsal never verifies a release run")
    check_clean_source(repo_root(), payload["sha"], None if flag else payload["version"])
    matrix = case_list(repo_root())
    if matrix != payload["matrix"]:
        refuse("the checkout lists other cases than the input")
    outputs = outputs_root()
    cwd = Path.cwd()
    if args.updater_job:
        mode = "split"
        parts = [(CORE, args.from_job), (UPDATER, args.updater_job)]
    else:
        mode = "all"
        parts = [("all", args.from_job)]
    evidence = {}
    cases: list[dict] = []
    for part, job in parts:
        _record, part_cases_list, item = read_part(outputs, job, part, payload, input_sha,
                                                   flag, cwd)
        evidence[part] = item
        cases.extend(part_cases_list)
    if mode == "split":
        if evidence[CORE]["daemon"] == evidence[UPDATER]["daemon"]:
            refuse("both parts ran on the same Docker daemon; the updater part belongs "
                   "to a compatible local daemon")
        if evidence[CORE]["previous_version"] != evidence[UPDATER]["previous_version"]:
            refuse("the parts ran different previous releases")
    order = {name: index for index, name in enumerate(payload["matrix"])}
    cases.sort(key=lambda entry: order[entry["name"]])
    names = [entry["name"] for entry in cases]
    if names != payload["matrix"]:
        refuse("the parts together do not cover the matrix exactly once")
    justified = check_not_applicable(cases)
    matrix = {"list": payload["matrix"],
              CORE: [name for name in payload["matrix"] if not name.startswith(UPDATER_PREFIX)],
              UPDATER: [name for name in payload["matrix"] if name.startswith(UPDATER_PREFIX)]}
    summary = {
        "format": FORMAT,
        "kind": KIND_VERIFIED,
        "release_eligible": not flag,
        "rehearsal": flag,
        "sha": payload["sha"],
        "version": payload["version"],
        "prepare_id": payload["prepare_id"],
        "input_sha256": input_sha,
        "mode": mode,
        "matrix": matrix,
        "jobs": evidence,
        "cases": [{"name": entry["name"], "status": entry["status"]} for entry in cases],
        "not_applicable": [justified] if justified else [],
        "images": {"candidate": payload["images"],
                   "previous": payload["previous_images"]},
    }
    if out_path.resolve().is_relative_to(outputs.resolve()):
        refuse("the summary must not be written into the job outputs")
    raw = json.dumps(summary, indent=1, ensure_ascii=False).encode() + b"\n"
    write_atomic(out_path, raw, mode=0o644)
    print(f"compose-e2e runner: verified {payload['sha'][:12]} {payload['version']} "
          f"({mode}, {len(cases)} cases, rehearsal={str(flag).lower()}); "
          f"summary {args.out} ({sha256_bytes(raw)})")
    return 0


def cmd_recover(args) -> int:
    """Проверить или убрать только журнал отменённой задачи runner'а.

    Привязка проверяется до уборки: та же задача, попытка, вход и Docker-демон. Сами
    ресурсы и живые процессы проверяет общий `run.sh --check-ownership`/`--recover`.
    """
    if os.environ.get("DOCKER_API_VERSION"):
        refuse("DOCKER_API_VERSION is set; the runner never overrides the Docker API version")
    payload = None
    if args.input is not None:
        payload, _raw, input_sha = read_input(args.input)
    else:
        input_sha = args.input_sha256
        if not isinstance(input_sha, str) or not SHA256_RE.fullmatch(input_sha):
            refuse("--input-sha256 must be a full lowercase 64-hex sha256")
    job = require_uuid(args.job, "--job")
    if args.attempt < 1:
        refuse("--attempt must be positive")
    directory = job if args.attempt == 1 else f"{job}-{args.attempt}"
    ledger = evidence_directory(job, args.attempt, create=False)
    binding = read_binding(ledger, job, args.attempt, directory, input_sha)
    if payload is not None and (binding["sha"] != payload["sha"]
                                or binding["version"] != payload["version"]):
        refuse("the recovery binding names another commit or version")
    daemon = docker_daemon_id()
    if daemon != binding["daemon"]:
        refuse("the recovery ledger belongs to another Docker daemon")
    ownership = ledger / "report.json.ownership.json"
    try:
        ownership_meta = os.lstat(ownership)
    except FileNotFoundError:
        refuse(f"there is no usable ownership ledger for job {job} attempt {args.attempt}")
    if stat.S_ISLNK(ownership_meta.st_mode) or not stat.S_ISREG(ownership_meta.st_mode):
        refuse(f"there is no usable ownership ledger for job {job} attempt {args.attempt}")
    child_tmp = ledger / "tmp"
    if child_tmp.is_symlink() or (child_tmp.exists() and not child_tmp.is_dir()):
        refuse(f"the recovery temporary path {child_tmp} is not a plain directory")
    env = dict(os.environ)
    env["LC_ALL"] = "C"
    env["TMPDIR"] = str(child_tmp)
    argv = ["bash", str(repo_root() / "scripts/compose-e2e/run.sh"),
            "--report", str(ledger / "report.json"),
            "--check-ownership" if args.check else "--recover"]
    done = command(argv, cwd=repo_root(), env=env, timeout=3600, check=False)
    sys.stdout.write(done.stdout)
    sys.stderr.write(done.stderr)
    return done.returncode


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="scripts/compose-e2e/runner.sh",
        description="Split the compose end-to-end check into worker jobs and verify them.")
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("input", help="write the immutable runner input")
    p.add_argument("--sha", required=True)
    p.add_argument("--version", required=True)
    p.add_argument("--prepare-id", required=True)
    p.add_argument("--images", required=True, type=Path)
    p.add_argument("--previous-images", required=True, type=Path)
    p.add_argument("--out", required=True, type=Path)
    p.add_argument("--rehearsal", action="store_true")
    p.set_defaults(function=cmd_input)

    p = sub.add_parser("transfer", help="deliver exactly these images to a runner alias")
    p.add_argument("--input", required=True, type=Path)
    p.add_argument("--host", required=True)
    p.set_defaults(function=cmd_transfer)

    p = sub.add_parser("encode", help="print the input as one base64 line")
    p.add_argument("--input", required=True, type=Path)
    p.set_defaults(function=cmd_encode)

    p = sub.add_parser("run", help="run one part inside a worker job")
    p.add_argument("--input-b64", required=True)
    p.add_argument("--input-sha256", required=True)
    p.add_argument("--part", required=True, choices=(CORE, UPDATER, "all"))
    p.add_argument("--jobs", type=int, default=1)
    p.set_defaults(function=cmd_run)

    p = sub.add_parser("verify", help="read job outputs and write the verified summary")
    p.add_argument("--input", required=True, type=Path)
    p.add_argument("--from-job", required=True)
    p.add_argument("--updater-job")
    p.add_argument("--out", required=True, type=Path)
    p.add_argument("--rehearsal", action="store_true")
    p.set_defaults(function=cmd_verify)

    p = sub.add_parser("recover", help="check or clean only a runner job recovery ledger")
    source = p.add_mutually_exclusive_group(required=True)
    source.add_argument("--input", type=Path)
    source.add_argument("--input-sha256")
    p.add_argument("--job", required=True)
    p.add_argument("--attempt", type=int, default=1)
    p.add_argument("--check", action="store_true",
                   help="only verify that the ledger owns no remaining resources")
    p.set_defaults(function=cmd_recover)

    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    try:
        return args.function(args)
    except Problem as error:
        print(f"compose-e2e runner: {error}", file=sys.stderr)
        return error.code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
