"""Владение docker-ресурсами параллельного прогона сквозной проверки compose.

Параллельный режим запускает несколько процессов, каждый со своим nonce. Имена
проектов, реестра, томов и тегов выводятся только из nonce, а файл
`<report>.ownership.json` пишется до создания первого ресурса. Если прогон убили
(SIGKILL не даёт выполнить `finally`), по этому файлу можно проверить и убрать ровно
свои ресурсы: заголовок строго проверяется, чужие имена и пути отвергаются до
любого удаления.

Docker-объекты ищутся только точными фильтрами меток (их разбирает сам демон) и
точными именами helper'ов; строки `Labels` из `docker ps` не разбираются, потому что
значение метки может содержать запятую. Теги локального реестра привязаны к nonce и
удаляются только пока указывают на записанный id образа.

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
IMAGE_ID = re.compile(r"^sha256:[0-9a-f]{64}$")
ONE_OFF_SUFFIXES = ("peek", "chown", "updater-call", "restore")
RESULT_TOKEN = re.compile(r"^[0-9a-f]{16}$")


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


def process_start(pid):
    """Поле starttime из /proc/<pid>/stat или None: PID без него может быть чужим."""
    try:
        text = Path(f"/proc/{int(pid)}/stat").read_text()
        return text.rsplit(")", 1)[1].split()[19]
    except (OSError, ValueError, IndexError):
        return None


def process_alive(pid, started=None):
    """Живой процесс с тем же starttime; без starttime проверка только по PID."""
    if not isinstance(pid, int) or pid <= 0:
        return False
    current = process_start(pid)
    if current is None:
        return False
    return started is None or str(started) == current


def active_processes(data):
    """Перечислить parent/worker, которые ещё работают; уборка при них запрещена."""
    active = []
    parent = data.get("parent") or {}
    if process_alive(parent.get("pid"), parent.get("pid_start")):
        active.append("parent")
    for worker in data.get("workers") or []:
        if process_alive(worker.get("pid"), worker.get("pid_start")):
            active.append(worker.get("index"))
    return active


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


class LifetimeLock:
    """Неблокирующая блокировка каталога отчёта на всё время прогона.

    Отдельного файла нет: flock висит на inode каталога, поэтому `.compose-out`
    не пополняется неубранными lock-файлами. Пока родитель или уборщик держит
    блокировку, второй запуск и `--recover` отказывают.
    """

    def __init__(self, directory):
        self.path = Path(directory)
        self.descriptor = None

    def acquire(self):
        if self.descriptor is not None:
            return True
        try:
            descriptor = os.open(self.path, os.O_RDONLY)
        except OSError as error:
            raise OwnershipError(f"cannot open {self.path}: {error}") from error
        try:
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(descriptor)
            return False
        self.descriptor = descriptor
        return True

    def close(self):
        if self.descriptor is not None:
            os.close(self.descriptor)
            self.descriptor = None


def new_header(*, report, base_nonce, jobs, images_sha256, previous_images_sha256, tmpdir):
    """Заголовок до создания ресурсов: nonce, общий каталог и будущий helper."""
    base_nonce = str(base_nonce)
    if NONCE.fullmatch(base_nonce) is None:
        raise OwnershipError(f"unsafe nonce: {base_nonce!r}")
    if not 1 <= int(jobs) <= 4:
        raise OwnershipError(f"jobs out of range: {jobs!r}")
    tmpdir = Path(tmpdir).resolve()
    pid = os.getpid()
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
            "pid": pid,
            "pid_start": process_start(pid),
            "work": str(tmpdir / f"aio-test-e2e.{base_nonce}.shared"),
            "lock_container": f"{LOCK_PREFIX}{base_nonce}-previous",
        },
        "workers": [],
        "resources": [],
        "cleanup": None,
    }


def new_worker(data, *, index, nonce, group, work, ports, registry_port, subnets, result=None):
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
        "result": None if result is None else str(result),
        "ports": ports,
        "registry_port": registry_port,
        "subnets": subnets,
        "cases": [],
        "pid": None,
        "pid_start": None,
    }


def add_worker(data, worker):
    if any(item["index"] == worker["index"] for item in data["workers"]):
        raise OwnershipError(f"duplicate worker index {worker['index']}")
    data["workers"].append(worker)
    return worker


def set_worker_runtime(data, index, pid, pid_start):
    worker = next((item for item in data["workers"] if item["index"] == index), None)
    if worker is None:
        raise OwnershipError(f"unknown worker {index}")
    worker["pid"] = int(pid)
    worker["pid_start"] = None if pid_start is None else str(pid_start)


def _tag_belongs(worker, name):
    if TAG.fullmatch(name) is None:
        return False
    if not name.startswith(f"127.0.0.1:{worker['registry_port']}/canterlot-"):
        return False
    tag = name.rsplit(":", 1)[1]
    return tag.endswith("-" + worker["nonce"])


def register_resource(data, worker_index, kind, name, image_id=None):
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
        image_id = None
    elif kind == "tag":
        if not _tag_belongs(worker, name):
            raise OwnershipError(f"tag {name!r} does not belong to worker {worker_index}")
        if not isinstance(image_id, str) or IMAGE_ID.fullmatch(image_id) is None:
            raise OwnershipError(f"tag {name!r} has no exact image id")
    else:
        raise OwnershipError(f"unknown resource kind {kind!r}")
    if any(item["worker"] == worker_index and item["kind"] == kind and item["name"] == name
           for item in data["resources"]):
        existing = next(item for item in data["resources"]
                        if item["worker"] == worker_index and item["kind"] == kind
                        and item["name"] == name)
        if kind == "tag" and existing.get("id") != image_id:
            raise OwnershipError(f"tag {name!r} was registered with another image id")
        return
    entry = {"worker": worker_index, "kind": kind, "name": name}
    if kind == "tag":
        entry["id"] = image_id
    data["resources"].append(entry)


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


def _check_result(path, report, nonce, index):
    if path is None:
        return
    path = Path(path)
    if not path.is_absolute() or path.parent.resolve() != Path(report).parent.resolve():
        raise OwnershipError(f"worker result is outside the report directory: {path}")
    prefix = f".{Path(report).name}.{nonce}.worker-{index}."
    middle = path.name[len(prefix):-len(".json")] if (
        path.name.startswith(prefix) and path.name.endswith(".json")) else ""
    if RESULT_TOKEN.fullmatch(middle) is None:
        raise OwnershipError(f"worker result does not name this run and worker: {path}")
    if path.is_symlink() or (path.exists() and not path.is_file()):
        raise OwnershipError(f"worker result is not a plain file: {path}")


def validate(data, tmpdir=None):
    """Проверить весь заголовок; любое расхождение — отказ до удаления."""
    if not isinstance(data, dict) or data.get("version") != VERSION or data.get("kind") != KIND:
        raise OwnershipError("not an ownership file of this version")
    base = data.get("base_nonce")
    if not isinstance(base, str) or NONCE.fullmatch(base) is None:
        raise OwnershipError("unsafe base nonce")
    report = data.get("report")
    if not isinstance(report, str) or not Path(report).is_absolute():
        raise OwnershipError("report path is not absolute")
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
            raise OwnershipError(f"worker {index} has bad or reused ports: {worker_ports!r}")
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
            raise OwnershipError(f"worker {index} has bad or reused subnets: {worker_subnets!r}")
        subnets.update(worker_subnets)
        cases = worker.get("cases")
        if not isinstance(cases, list) or not cases or any(
                not isinstance(name, str) or CASE.fullmatch(name) is None for name in cases):
            raise OwnershipError(f"worker {index} has bad cases: {cases!r}")
        _check_work(worker.get("work"), nonce, stored, f"aio-test-e2e.{nonce}.work")
        _check_result(worker.get("result"), report, nonce, index)
        pid = worker.get("pid")
        if pid is not None and (not isinstance(pid, int) or pid <= 0):
            raise OwnershipError(f"worker {index} has a bad pid: {pid!r}")
    parent = data.get("parent")
    if not isinstance(parent, dict):
        raise OwnershipError("no parent in the ownership file")
    if not isinstance(parent.get("pid"), int) or parent.get("pid") <= 0:
        raise OwnershipError("parent has no pid")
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
            if not isinstance(name, str) or not _tag_belongs(worker, name):
                raise OwnershipError(f"foreign tag in the ownership file: {name!r}")
            if not isinstance(item.get("id"), str) or IMAGE_ID.fullmatch(item["id"]) is None:
                raise OwnershipError(f"tag {name!r} has no exact image id")
        elif name != worker["registry" if item["kind"] == "registry" else "registry_volume"]:
            raise OwnershipError(f"foreign {item['kind']} in the ownership file: {name!r}")
    return data


def docker_run(args):
    return subprocess.run([str(arg) for arg in args], capture_output=True, text=True,
                          errors="replace", env={**os.environ, "LC_ALL": "C"})


def _docker(run, args, *, check=False):
    done = run(args)
    if check and done.returncode != 0:
        raise OwnershipError(f"{' '.join(str(arg) for arg in args[:4])}…: "
                             f"{(done.stderr or done.stdout).strip()[:800]}")
    return done


def _container_names(run):
    """{id: имя} из `docker ps`; метки не читаются и на запятые не делятся."""
    done = _docker(run, ["docker", "ps", "-a", "--format", "{{.ID}}|{{.Names}}"], check=True)
    out = {}
    for line in done.stdout.splitlines():
        if not line.strip():
            continue
        identifier, _, names = line.partition("|")
        name = names.split(",", 1)[0].strip()
        if identifier and name:
            out[identifier.strip()] = name
    return out


def _image_id(run, ref):
    done = _docker(run, ["docker", "image", "inspect", "--format", "{{.Id}}", ref], check=False)
    if done.returncode != 0:
        return None
    value = done.stdout.strip()
    if IMAGE_ID.fullmatch(value) is None:
        raise OwnershipError(f"docker reported a strange image id for {ref}: {value!r}")
    return value


def _exact_container_names(data):
    names = [data["parent"]["lock_container"]]
    for worker in data["workers"]:
        names.append(worker["registry"])
        names.append(f"{worker['lock_prefix']}-previous")
        for suffix in ONE_OFF_SUFFIXES:
            names.append(f"{worker['project']}-{suffix}")
    return names


def scan(data, run=docker_run):
    """Найти только свои ресурсы: точные фильтры меток и точные имена helper'ов."""
    validate(data)
    workers = data["workers"]
    projects = {worker["project"] for worker in workers}
    found = {"containers": [], "volumes": [], "networks": [], "tags": [], "work": []}
    names = _container_names(run)
    by_name = {name: identifier for identifier, name in names.items()}
    identifiers = set()
    for project in sorted(projects):
        for label in ("com.docker.compose.project", "io.github.fenicu.canterlot.update-project"):
            done = _docker(run, ["docker", "ps", "-aq", "--filter", f"label={label}={project}"],
                           check=True)
            identifiers.update(done.stdout.split())
    for name in _exact_container_names(data):
        if name in by_name:
            identifiers.add(by_name[name])
    found["containers"] = [{"id": identifier, "name": names.get(identifier, "")}
                           for identifier in sorted(identifiers)]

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
        if item["kind"] == "tag" and _image_id(run, item["name"]) is not None:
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
    for item in data["resources"]:
        if item["kind"] != "tag":
            continue
        current = _image_id(run, item["name"])
        if current is None:
            continue
        if current != item["id"]:
            errors.append(f"tag {item['name']} points to {current}, expected {item['id']}; "
                          "refusing to remove a foreign or repointed tag")
            continue
        done = _docker(run, ["docker", "rmi", item["name"]], check=False)
        if done.returncode != 0 and (done.stderr or "").strip():
            errors.append(f"tag {item['name']}: {(done.stderr or done.stdout).strip()[:300]}")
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
    """Файл владения. Пишет только родитель под LifetimeLock; запись атомарна."""

    def __init__(self, path):
        self.path = Path(path)

    def exists(self):
        return self.path.is_file()

    def create(self, data, *, replace=False):
        if self.path.exists() and not replace:
            raise OwnershipError(f"ownership file already exists: {self.path}")
        atomic_write_json(self.path, data)
        return data

    def read(self):
        try:
            return json.loads(self.path.read_text())
        except (OSError, ValueError) as error:
            raise OwnershipError(f"cannot read {self.path}: {error}") from error

    def update(self, mutate):
        data = self.read()
        mutate(data)
        atomic_write_json(self.path, data)
        return data

    def set_status(self, status, **extra):
        def apply(data):
            data["status"] = status
            data.update(extra)

        return self.update(apply)

    def add_worker(self, worker, resources=()):
        def apply(data):
            add_worker(data, worker)
            for kind, name, image_id in resources:
                register_resource(data, worker["index"], kind, name, image_id=image_id)

        return self.update(apply)

    def register(self, worker_index, kind, name, image_id=None):
        return self.update(lambda data: register_resource(
            data, worker_index, kind, name, image_id=image_id))
