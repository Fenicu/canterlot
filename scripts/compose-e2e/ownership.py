"""Владение docker-ресурсами параллельного прогона сквозной проверки compose.

Параллельный режим запускает несколько процессов, каждый со своим nonce. Имена
проектов, реестра, томов и тегов выводятся только из nonce, а файл
`<report>.ownership.json` пишется до создания первого ресурса. Если прогон убили
(SIGKILL не даёт выполнить `finally`), по этому файлу можно проверить и убрать ровно
свои ресурсы: заголовок строго проверяется, чужие имена и пути отвергаются до
любого удаления.

Только stdlib. Docker здесь — внешняя команда; тесты подменяют её функцией.
"""

import datetime
import fcntl
import json
import os
import re
import shutil
import socket
import subprocess
import tempfile
from contextlib import contextmanager
from pathlib import Path

KIND = "canterlot-compose-e2e-ownership"
VERSION = 1
PROJECT_PREFIX = "aio-test-e2e-"
LOCK_PREFIX = "aio-test-e2e-locks-"
REGISTRY_PREFIX = "e2e536-"
NONCE = re.compile(r"^[0-9a-f]{12,32}$")
GROUP = re.compile(r"^[a-z][a-z0-9-]{0,30}$")
CASE = re.compile(r"^[a-z][a-z0-9_]*$")
TAG = re.compile(r"^127\.0\.0\.1:[0-9]{1,5}/canterlot-[a-z0-9-]+:[A-Za-z0-9_.-]+$")
SUBNET = re.compile(r"^172\.30\.(2[0-2][0-9])\.0/24$")


class OwnershipError(Exception):
    pass


def path_for(report):
    """Файл владения лежит рядом с отчётом: `<report>.ownership.json`."""
    report = Path(report)
    return report.with_name(report.name + ".ownership.json")


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def allocate_ports(count, exclude=()):
    """Свободные порты, не повторяющиеся и не входящие в exclude."""
    excluded = set(exclude)
    found = []
    for _ in range(count * 40):
        port = free_port()
        if port in excluded or port in found:
            continue
        found.append(port)
        if len(found) == count:
            return found
    raise OwnershipError(f"cannot allocate {count} free local ports")


def atomic_write_json(path, data):
    """Атомарная запись JSON с правами 0644; временный файл — рядом."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    descriptor, temporary = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            handle.write(json.dumps(data, indent=1, ensure_ascii=False) + "\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(temporary, 0o644)
        os.replace(temporary, path)
    except BaseException:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
        raise


def new_header(*, report, base_nonce, jobs, images_sha256, previous_images_sha256, tmpdir):
    """Заголовок до создания ресурсов: nonce, общий каталог и будущий helper."""
    base_nonce = str(base_nonce)
    if NONCE.fullmatch(base_nonce) is None:
        raise OwnershipError(f"unsafe nonce: {base_nonce!r}")
    if not 1 <= int(jobs) <= 4:
        raise OwnershipError(f"jobs out of range: {jobs!r}")
    tmpdir = Path(tmpdir).resolve()
    return {
        "version": VERSION,
        "kind": KIND,
        "status": "running",
        "report": str(Path(report).resolve()),
        "base_nonce": base_nonce,
        "jobs": int(jobs),
        "images_sha256": str(images_sha256),
        "previous_images_sha256": None if previous_images_sha256 is None else str(previous_images_sha256),
        "started_at": datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "tmpdir": str(tmpdir),
        "parent": {
            "pid": os.getpid(),
            "work": str(tmpdir / f"aio-test-e2e.{base_nonce}.shared"),
            "lock_container": f"{LOCK_PREFIX}{base_nonce}-previous",
        },
        "workers": [],
        "resources": [],
        "cleanup": None,
    }


def new_worker(data, *, index, nonce, group, work, ports, registry_port, subnets):
    """Описание одного процесса: всё выводится из его nonce, а не из имени группы."""
    base = data["base_nonce"]
    if NONCE.fullmatch(str(nonce)) is None or not str(nonce).startswith(base):
        raise OwnershipError(f"worker nonce does not derive from {base}: {nonce!r}")
    if GROUP.fullmatch(str(group)) is None:
        raise OwnershipError(f"unsafe stack name: {group!r}")
    work = Path(work)
    if not work.is_absolute():
        raise OwnershipError(f"work path is not absolute: {work}")
    ports = [int(port) for port in ports]
    if not ports or any(not 1 <= port <= 65535 for port in ports) or len(set(ports)) != len(ports):
        raise OwnershipError(f"bad worker ports: {ports}")
    registry_port = int(registry_port)
    if not 1 <= registry_port <= 65535 or registry_port in ports:
        raise OwnershipError(f"bad registry port: {registry_port}")
    subnets = [str(subnet) for subnet in subnets]
    if any(SUBNET.fullmatch(subnet) is None for subnet in subnets):
        raise OwnershipError(f"bad subnets: {subnets}")
    return {
        "index": int(index),
        "nonce": str(nonce),
        "group": str(group),
        "project": f"{PROJECT_PREFIX}{nonce}-{group}",
        "registry": f"{REGISTRY_PREFIX}{nonce}-registry",
        "registry_volume": f"{REGISTRY_PREFIX}{nonce}-registry-data",
        "lock_prefix": f"{LOCK_PREFIX}{nonce}",
        "work": str(work),
        "ports": ports,
        "registry_port": registry_port,
        "subnets": subnets,
        "cases": [],
    }


def add_worker(data, worker):
    if any(item["index"] == worker["index"] for item in data["workers"]):
        raise OwnershipError(f"duplicate worker index {worker['index']}")
    data["workers"].append(worker)
    return worker


def register_resource(data, worker_index, kind, name):
    """Записать ресурс до его создания; повторная регистрация того же допустима."""
    worker = next((item for item in data["workers"] if item["index"] == worker_index), None)
    if worker is None:
        raise OwnershipError(f"unknown worker {worker_index}")
    name = str(name)
    expected = {
        "registry": worker["registry"],
        "registry-volume": worker["registry_volume"],
    }
    if kind in expected:
        if name != expected[kind]:
            raise OwnershipError(f"{kind} {name!r} does not belong to worker {worker_index}")
    elif kind == "tag":
        if (TAG.fullmatch(name) is None
                or not name.startswith(f"127.0.0.1:{worker['registry_port']}/canterlot-")):
            raise OwnershipError(f"tag {name!r} does not belong to worker {worker_index}")
    else:
        raise OwnershipError(f"unknown resource kind {kind!r}")
    if any(item["worker"] == worker_index and item["kind"] == kind and item["name"] == name
           for item in data["resources"]):
        return
    data["resources"].append({"worker": worker_index, "kind": kind, "name": name})


def _work_entries(data):
    entries = [(data["parent"]["work"], data["base_nonce"])]
    for worker in data["workers"]:
        entries.append((worker["work"], worker["nonce"]))
    return entries


def _check_work(path, nonce, tmpdir, expected_name):
    path = Path(path)
    if not path.is_absolute():
        raise OwnershipError(f"work path is not absolute: {path}")
    if path.parent.resolve() != Path(tmpdir).resolve():
        raise OwnershipError(f"work path is outside the private temporary directory: {path}")
    if path.name != expected_name or nonce not in path.name:
        raise OwnershipError(f"work path does not name this run: {path}")
    if path.is_symlink():
        raise OwnershipError(f"work path is a symlink: {path}")
    if not path.exists():
        return
    if not path.is_dir():
        raise OwnershipError(f"work path is not a directory: {path}")
    marker = path / ".ownership-nonce"
    if marker.is_symlink() or not marker.is_file():
        raise OwnershipError(f"work directory has no ownership marker: {path}")
    if marker.read_text().strip() != nonce:
        raise OwnershipError(f"work directory belongs to another run: {path}")


def validate(data, tmpdir=None):
    """Проверить весь заголовок; любое расхождение — отказ до удаления."""
    if not isinstance(data, dict) or data.get("version") != VERSION or data.get("kind") != KIND:
        raise OwnershipError("not an ownership file of this version")
    base = data.get("base_nonce")
    if not isinstance(base, str) or NONCE.fullmatch(base) is None:
        raise OwnershipError("unsafe base nonce")
    stored = Path(str(data.get("tmpdir", ""))).resolve()
    if tmpdir is not None and stored != Path(tmpdir).resolve():
        raise OwnershipError(f"ownership belongs to another temporary directory: {stored}")
    workers = data.get("workers")
    if not isinstance(workers, list):
        raise OwnershipError("no workers in the ownership file")
    indexes, nonces, ports, subnets = set(), set(), set(), set()
    for worker in workers:
        if not isinstance(worker, dict):
            raise OwnershipError("malformed worker")
        index = worker.get("index")
        if not isinstance(index, int) or index < 0 or index in indexes:
            raise OwnershipError(f"bad worker index: {index!r}")
        indexes.add(index)
        nonce = worker.get("nonce")
        if nonce != f"{base}{index:02d}" or NONCE.fullmatch(str(nonce)) is None:
            raise OwnershipError(f"worker nonce does not derive from the base: {nonce!r}")
        if nonce in nonces:
            raise OwnershipError(f"duplicate worker nonce: {nonce}")
        nonces.add(nonce)
        group = worker.get("group")
        if not isinstance(group, str) or GROUP.fullmatch(group) is None:
            raise OwnershipError(f"unsafe stack name: {group!r}")
        exact = {
            "project": f"{PROJECT_PREFIX}{nonce}-{group}",
            "registry": f"{REGISTRY_PREFIX}{nonce}-registry",
            "registry_volume": f"{REGISTRY_PREFIX}{nonce}-registry-data",
            "lock_prefix": f"{LOCK_PREFIX}{nonce}",
        }
        for key, value in exact.items():
            if worker.get(key) != value:
                raise OwnershipError(f"worker {index} has a foreign {key}: {worker.get(key)!r}")
        worker_ports = worker.get("ports")
        if (not isinstance(worker_ports, list) or not worker_ports
                or any(not isinstance(port, int) or not 1 <= port <= 65535 for port in worker_ports)
                or len(set(worker_ports)) != len(worker_ports)
                or ports.intersection(worker_ports)):
            raise OwnershipError(f"worker {index} has bad ports: {worker_ports!r}")
        ports.update(worker_ports)
        registry_port = worker.get("registry_port")
        if (not isinstance(registry_port, int) or not 1 <= registry_port <= 65535
                or registry_port in ports or registry_port in worker_ports):
            raise OwnershipError(f"worker {index} has a bad registry port: {registry_port!r}")
        ports.add(registry_port)
        worker_subnets = worker.get("subnets")
        if (not isinstance(worker_subnets, list)
                or any(not isinstance(item, str) or SUBNET.fullmatch(item) is None
                       for item in worker_subnets)
                or len(set(worker_subnets)) != len(worker_subnets)
                or subnets.intersection(worker_subnets)):
            raise OwnershipError(f"worker {index} has bad subnets: {worker_subnets!r}")
        subnets.update(worker_subnets)
        cases = worker.get("cases")
        if not isinstance(cases, list) or not cases or any(
                not isinstance(name, str) or CASE.fullmatch(name) is None for name in cases):
            raise OwnershipError(f"worker {index} has bad cases: {cases!r}")
        _check_work(worker.get("work"), nonce, stored, f"aio-test-e2e.{nonce}.work")
    parent = data.get("parent")
    if not isinstance(parent, dict):
        raise OwnershipError("no parent in the ownership file")
    if parent.get("lock_container") != f"{LOCK_PREFIX}{base}-previous":
        raise OwnershipError("parent helper does not derive from the base nonce")
    _check_work(parent.get("work"), base, stored, f"aio-test-e2e.{base}.shared")
    resources = data.get("resources")
    if not isinstance(resources, list):
        raise OwnershipError("no resources list")
    for item in resources:
        if not isinstance(item, dict) or item.get("kind") not in ("registry", "registry-volume", "tag"):
            raise OwnershipError(f"malformed resource: {item!r}")
        worker = next((entry for entry in workers if entry["index"] == item.get("worker")), None)
        if worker is None:
            raise OwnershipError(f"resource names an unknown worker: {item!r}")
        name = item.get("name")
        if item["kind"] == "tag":
            if (not isinstance(name, str) or TAG.fullmatch(name) is None
                    or not name.startswith(f"127.0.0.1:{worker['registry_port']}/canterlot-")):
                raise OwnershipError(f"foreign tag in the ownership file: {name!r}")
        elif name != worker["registry" if item["kind"] == "registry" else "registry_volume"]:
            raise OwnershipError(f"foreign {item['kind']} in the ownership file: {name!r}")
    return data


def docker_run(args):
    done = subprocess.run([str(arg) for arg in args], capture_output=True, text=True,
                          errors="replace", env={**os.environ, "LC_ALL": "C"})
    return done


def _docker(run, args, *, check=False):
    done = run(args)
    if check and done.returncode != 0:
        raise OwnershipError(f"{' '.join(str(arg) for arg in args[:4])}…: "
                             f"{(done.stderr or done.stdout).strip()[:800]}")
    return done


def _labels(text):
    out = {}
    for part in (text or "").split(","):
        if "=" in part:
            key, value = part.split("=", 1)
            out[key] = value
    return out


def scan(data, run=docker_run):
    """Найти только свои ресурсы; заголовок уже проверен."""
    validate(data)
    workers = data["workers"]
    projects = {worker["project"] for worker in workers}
    names = set()
    for worker in workers:
        names.add(worker["registry"])
        names.add(worker["lock_prefix"])
        names.add(data["parent"]["lock_container"])
    found = {"containers": [], "volumes": [], "networks": [], "tags": [], "work": []}
    seen = set()

    done = _docker(run, ["docker", "ps", "-a", "--format", "{{json .}}"], check=True)
    for line in done.stdout.splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        labels = _labels(row.get("Labels"))
        container_names = [name for name in (row.get("Names") or "").split(",") if name]
        owned = (labels.get("com.docker.compose.project") in projects
                 or labels.get("io.github.fenicu.canterlot.update-project") in projects)
        for name in container_names:
            if (name in names or name.startswith(worker["project"] + "-")
                    or any(name.startswith(item["lock_prefix"]) for item in workers)):
                owned = True
        if owned and row.get("ID") not in seen:
            seen.add(row.get("ID"))
            found["containers"].append({"id": row.get("ID"), "name": container_names[0] if container_names else ""})

    for project in sorted(projects):
        done = _docker(run, ["docker", "volume", "ls", "-q", "--filter",
                             f"label=com.docker.compose.project={project}"], check=True)
        for name in done.stdout.split():
            if name not in found["volumes"]:
                found["volumes"].append(name)
        done = _docker(run, ["docker", "network", "ls", "-q", "--filter",
                             f"label=com.docker.compose.project={project}"], check=True)
        for name in done.stdout.split():
            if name not in found["networks"]:
                found["networks"].append(name)
    for worker in workers:
        if _docker(run, ["docker", "volume", "inspect", worker["registry_volume"]],
                   check=False).returncode == 0 and worker["registry_volume"] not in found["volumes"]:
            found["volumes"].append(worker["registry_volume"])
    for item in data["resources"]:
        if item["kind"] == "tag" and _docker(run, ["docker", "image", "inspect", item["name"]],
                                             check=False).returncode == 0:
            if item["name"] not in found["tags"]:
                found["tags"].append(item["name"])
    for path, _nonce in _work_entries(data):
        if Path(path).exists():
            found["work"].append(path)
    return found


def remove_work(path, nonce):
    """Удалить каталог прогона только при совпадении маркера и отсутствии ссылки."""
    path = Path(path)
    if not path.exists():
        return
    if path.is_symlink() or not path.is_dir():
        raise OwnershipError(f"refusing to remove a non-directory work path: {path}")
    marker = path / ".ownership-nonce"
    if marker.is_symlink() or not marker.is_file() or marker.read_text().strip() != nonce:
        raise OwnershipError(f"refusing to remove a work directory of another run: {path}")
    shutil.rmtree(path)
    if path.exists():
        raise OwnershipError(f"work directory is still present: {path}")


def cleanup(data, run=docker_run):
    """Убрать свои ресурсы и доказать, что после этого ничего не осталось."""
    validate(data)
    errors = []
    found = scan(data, run=run)
    for container in found["containers"]:
        done = _docker(run, ["docker", "rm", "-f", container["id"]], check=False)
        if done.returncode != 0 and (done.stderr or "").strip():
            errors.append(f"container {container['name']} ({container['id']}): "
                          f"{(done.stderr or done.stdout).strip()[:300]}")
    for volume in found["volumes"]:
        done = _docker(run, ["docker", "volume", "rm", volume], check=False)
        if done.returncode != 0 and (done.stderr or "").strip():
            errors.append(f"volume {volume}: {(done.stderr or done.stdout).strip()[:300]}")
    for network in found["networks"]:
        done = _docker(run, ["docker", "network", "rm", network], check=False)
        if done.returncode != 0 and (done.stderr or "").strip():
            errors.append(f"network {network}: {(done.stderr or done.stdout).strip()[:300]}")
    for tag in found["tags"]:
        done = _docker(run, ["docker", "rmi", tag], check=False)
        if done.returncode != 0 and (done.stderr or "").strip():
            errors.append(f"tag {tag}: {(done.stderr or done.stdout).strip()[:300]}")
    for path, nonce in _work_entries(data):
        try:
            remove_work(path, nonce)
        except (OSError, OwnershipError) as error:
            errors.append(f"work directory {path}: {error}")
    left = scan(data, run=run)
    for container in left["containers"]:
        errors.append(f"container {container['name']} ({container['id']}) is still present")
    for volume in left["volumes"]:
        errors.append(f"volume {volume} is still present")
    for network in left["networks"]:
        errors.append(f"network {network} is still present")
    for tag in left["tags"]:
        errors.append(f"tag {tag} is still present")
    for path in left["work"]:
        errors.append(f"work directory {path} is still present")
    return {
        "ok": not errors,
        "removed": {key: len(value) for key, value in found.items()},
        "errors": errors[:50],
        "remaining": {key: value for key, value in left.items() if value},
    }


class Ownership:
    """Файл владения с блокировкой: обновления из нескольких процессов не теряются."""

    def __init__(self, path):
        self.path = Path(path)
        self.lock = self.path.with_name(self.path.name + ".lock")

    def exists(self):
        return self.path.is_file()

    @contextmanager
    def _locked(self):
        self.path.parent.mkdir(parents=True, exist_ok=True)
        descriptor = os.open(self.lock, os.O_CREAT | os.O_RDWR, 0o644)
        try:
            fcntl.flock(descriptor, fcntl.LOCK_EX)
            yield
        finally:
            fcntl.flock(descriptor, fcntl.LOCK_UN)
            os.close(descriptor)

    def create(self, data, *, replace=False):
        with self._locked():
            if self.path.exists() and not replace:
                raise OwnershipError(f"ownership file already exists: {self.path}")
            atomic_write_json(self.path, data)
        return data

    def release(self):
        """Убрать файл блокировки после завершённой уборки (сам файл владения остаётся)."""
        try:
            self.lock.unlink()
        except FileNotFoundError:
            pass

    def read(self):
        with self._locked():
            try:
                return json.loads(self.path.read_text())
            except (OSError, ValueError) as error:
                raise OwnershipError(f"cannot read {self.path}: {error}") from error

    def update(self, mutate):
        with self._locked():
            try:
                data = json.loads(self.path.read_text())
            except (OSError, ValueError) as error:
                raise OwnershipError(f"cannot read {self.path}: {error}") from error
            mutate(data)
            atomic_write_json(self.path, data)
            return data

    def set_status(self, status, **extra):
        def apply(data):
            data["status"] = status
            data.update(extra)

        return self.update(apply)

    def add_worker(self, worker):
        return self.update(lambda data: add_worker(data, worker))

    def register(self, worker_index, kind, name):
        return self.update(lambda data: register_resource(data, worker_index, kind, name))
