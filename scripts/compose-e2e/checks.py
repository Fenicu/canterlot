#!/usr/bin/env python3
"""Сквозная проверка compose-установки: случаи, прогон и отчёт (запуск — run.sh).

Каждый случай получает свежий или общий стенд (drive.Stack) и утверждает исход; пропуск
никогда не засчитывается как успех, а «неприменимо» (not_applicable) — случаю нечего
проверять на этой паре выпусков — провалом не считается. Стенд гасится после последнего случая, которому он
нужен. `E2E_KEEP=1` оставляет стенды и рабочий каталог для разбора.
"""

import argparse
import datetime
import fcntl
import hashlib
import json
import multiprocessing
import multiprocessing.connection
import os
import re
import secrets
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
import traceback
import urllib.error
import urllib.request
from collections import deque
from pathlib import Path

import drive as d
import ownership as own
from drive import ApiError, Failure, check, wait_for

NPM_CACHE = Path(os.environ.get("E2E_NPM_CACHE") or "/tmp/aio-test-npm-cache")
SPEECH_REPO = os.environ.get("CANTERLOT_E2E_SPEECH_MODEL_REPO") or "ghcr.io/fenicu/canterlot-speech-model"
DICTATION_TEXT = "Привет. Это проверка диктовки. Сегодня хорошая погода, и мы проверяем распознавание речи."
TOOL_IMAGE = re.search(r"image: (python:\S+)", (d.HERE / "compose.test.yaml").read_text()).group(1)
POSTGRES_IMAGE = re.search(r'postgres_image="(postgres:[^"]+)"',
                           (d.REPO / "scripts/compose/render.sh").read_text()).group(1)
RELEASE_FILES = ("compose.yaml", "compose.grpc.yaml", "compose.sandbox.yaml", "compose.updater.yaml")
# Всё, что сервер выпусков показывает и отдаёт; прочие файлы в каталог не попадают.
RELEASE_PUBLIC = (*RELEASE_FILES, "env.example", "SHA256SUMS")
# Случаи обновления по кнопке: общий стенд, локальный сервер выпусков и локальный реестр.
UPDATER_CASES = (
    "updater_between_releases",
    "updater_restores_on_init_failure",
    "updater_no_restore_after_migrations",
    "updater_cross_version",
)
PINS = {
    d.HARNESS_OF[cli["name"]]: cli["version"]
    for cli in json.loads((d.REPO / "cli/cli-manifest.json").read_text())["clis"]
}
SCHEMA = max(
    int(path.name.split("_", 1)[0]) for path in (d.REPO / "crates/canterlot-hub/migrations").glob("*.sql")
)
# Параллельный режим: порты и подсети выдаёт родитель до запуска процесса, поэтому
# соседние стенды не выбирают одно и то же. Стенду нужно три порта, реестру — один;
# запас покрывает повторную подготовку. Подсетей на процесс — две (один стенд), и после
# успешной группы они возвращаются в общий пул: свободных /24 всего тридцать.
STACK_PORTS = 6
WORKER_SUBNETS = 2
CHILD_STOP_GRACE = 2.0


class Skip(Exception):
    pass


class NotApplicable(Exception):
    """Проверять нечего: этой паре выпусков случай не нужен. Успеху прогона не мешает."""


def version_key(text):
    match = re.fullmatch(r"v?([0-9]+)\.([0-9]+)\.([0-9]+)", text)
    check(match is not None, f"not a canonical version: {text!r}")
    return tuple(int(part) for part in match.groups())


def next_version(text):
    major, minor, patch = version_key(text)
    return f"{major}.{minor}.{patch + 1}"


def header_version(path):
    first = Path(path).read_text().splitlines()[:1]
    match = re.match(r"# canterlot ([0-9]+\.[0-9]+\.[0-9]+):", first[0]) if first else None
    return match.group(1) if match else None


def write_public(path, text):
    """Записать известный публичный файл, не трогая права и ссылки на его месте.

    Временный файл создаётся рядом и заменяет путь целиком: символическая ссылка не
    разыменовывается, а режим 0644 получает только новая копия проверки.
    """
    path = Path(path)
    descriptor, temporary = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            handle.write(text)
        os.chmod(temporary, 0o644)
        os.replace(temporary, path)
    except BaseException:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
        raise


def publish_release(source, destination):
    """Собрать публичную проекцию только известных файлов выпуска."""
    source, destination = Path(source), Path(destination)
    if source == destination:
        raise Failure(f"public release source and destination are the same: {source}")
    if destination.exists():
        if destination.is_symlink() or not destination.is_dir() or any(destination.iterdir()):
            raise Failure(f"public release directory is not empty: {destination}")
    else:
        destination.mkdir(parents=True)
    os.chmod(destination, 0o755)
    for name in RELEASE_PUBLIC:
        path = source / name
        if path.is_symlink() or not path.is_file():
            raise Failure(f"release file is missing or a symlink: {path}")
        write_public(destination / name, path.read_text())


def write_sums(directory):
    """SHA256SUMS ровно по четырём файлам выпуска, как их проверяет обновлялка."""
    lines = []
    for name in RELEASE_FILES:
        digest = hashlib.sha256((Path(directory) / name).read_bytes()).hexdigest()
        lines.append(f"{digest}  {name}\n")
    write_public(Path(directory) / "SHA256SUMS", "".join(lines))


def render_release(ctx, images, out, version, *, release):
    """Файлы выпуска из того же render.sh, что и настоящий: id или digest образов."""
    out = Path(out)
    private = out.with_name(f"{out.name}.private")
    if private.exists():
        shutil.rmtree(private)
    args = [str(d.REPO / "scripts/compose/render.sh"), "--images", str(images), "--out", str(private),
            "--version", version, "--speech-model-repo", SPEECH_REPO]
    if release:
        args += ["--release", "--registry", ctx.registry_address()]
    d.run(args)
    write_sums(private)
    publish_release(private, out)
    shutil.rmtree(private)


def break_before_migrations(directory):
    """Цель отказывает на разборе окружения: init выйдет 3 до миграций и без попытки."""
    path = Path(directory) / "compose.yaml"
    text = path.read_text()
    pattern = r"(?m)^(\s*)CANTERLOT_RELEASE_CHECK: \$\{CANTERLOT_RELEASE_CHECK:-on\}$"
    edited, count = re.subn(pattern, r"\1CANTERLOT_RELEASE_CHECK: maybe", text, count=1)
    check(count == 1, "the release compose.yaml no longer sets CANTERLOT_RELEASE_CHECK for init")
    write_public(path, edited)
    write_sums(directory)


def break_after_migrations(directory):
    """init отработает миграции и упадёт кодом 1: исход липкий, отката быть не должно.

    Перед подстроенным отказом оболочка печатает метку только после успешного bootstrap:
    один код 1 не отличает подстроенный отказ от настоящего отказа цели.
    """
    path = Path(directory) / "compose.yaml"
    text = path.read_text()
    old = '    command: ["canterlot-hub", "bootstrap", "run"]'
    new = f'    command: ["sh", "-c", {json.dumps(AFTER_MIGRATIONS_COMMAND)}]'
    check(old in text, "the release compose.yaml no longer starts init with bootstrap run")
    write_public(path, text.replace(old, new, 1))
    write_sums(directory)


# Метка в журнале init цели доказывает, что bootstrap завершился успешно, и только
# затем оболочка вышла кодом 1. Настоящий отказ bootstrap метки не печатает.
BOOTSTRAP_OK_MARKER = "E2E-BOOTSTRAP-OK-BEFORE-INJECTED-FAILURE"
AFTER_MIGRATIONS_SHELL = (
    "canterlot-hub bootstrap run; rc=$?; "
    f"if [ $rc -eq 0 ]; then echo {BOOTSTRAP_OK_MARKER}; exit 1; fi; exit $rc"
)
# `$$` оставляет compose один `$`: оболочка контейнера получает `$?` и `$rc`.
AFTER_MIGRATIONS_COMMAND = AFTER_MIGRATIONS_SHELL.replace("$", "$$")


def check_bootstrap_proof(text, where):
    """Отказ цели доказан успешным bootstrap, а не одним лишь кодом выхода."""
    check(BOOTSTRAP_OK_MARKER in text,
          f"{where}: the target init has no proof of a successful bootstrap "
          f"({BOOTSTRAP_OK_MARKER}); its failure may be real:\n{text[-2000:]}")


def fresh_init_logs(stack, before_id):
    """Журнал init именно этого прогона, а не оставшегося от прошлой попытки.

    `compose ps` не различает два контейнера службы, поэтому берутся все контейнеры
    проекта по меткам и выбирается запущенный позже всех; прежний id отвергается.
    """
    ids = d.run(["docker", "ps", "-aq", "--no-trunc",
                 "--filter", f"label=com.docker.compose.project={stack.project}",
                 "--filter", "label=com.docker.compose.service=init"]).stdout.split()
    started = [
        (d.run(["docker", "inspect", "--format", "{{.State.StartedAt}}", container]).stdout.strip(), container)
        for container in ids
    ]
    check(started, f"there is no init container in {stack.project}")
    _, chosen = max(started)
    check(chosen != before_id, "the failed update reused the previous init container")
    done = d.run(["docker", "logs", chosen], check_status=False)
    return done.stdout + done.stderr


def _require_plain_file(path, what):
    """Только обычный файл без ссылок: `docker cp` мог принести симлинк образа."""
    meta = Path(path).lstat()
    check(stat.S_ISREG(meta.st_mode) and not stat.S_ISLNK(meta.st_mode),
          f"{what} is not a regular file: {path}")
    check(meta.st_nlink == 1, f"{what} is a hardlink: {path}")


def extract_cli_locks(image, destination, *, name, before_create=None):
    """Lock-файлы CLI из образа воркера выпуска, а не из mutable-тега.

    Контейнер только создаётся и не запускается: из образа по неизменяемому id
    копируются лишь манифест и перечисленные в нём lock-файлы. Каждый lock сверяется
    с версией пакета из манифеста: в проекцию попадает только проверенный набор.
    """
    check(re.fullmatch(r"sha256:[0-9a-f]{64}", image) is not None,
          f"the worker image is not an immutable sha256 id: {image}")
    destination = Path(destination)
    container = f"aio-test-e2e-locks-{name}"
    scratch = destination.parent / f".{destination.name}.cli-manifest.json"
    if before_create is not None:
        # Имя регистрируется во владении до `docker create`: после SIGKILL останется
        # след, по которому уборка найдёт именно свой контейнер.
        before_create(container)
    d.run(["docker", "create", "--name", container, image])
    try:
        manifest = None
        for path in ("/usr/share/canterlot/cli/cli-manifest.json",
                     "/usr/share/canterlot/cli-manifest.json"):
            if d.run(["docker", "cp", f"{container}:{path}", str(scratch)],
                     check_status=False).returncode == 0:
                _require_plain_file(scratch, f"image {image}: {path}")
                try:
                    manifest = json.loads(scratch.read_text())
                except (OSError, ValueError) as error:
                    raise Failure(f"image {image}: {path} is not a manifest: {error}") from error
                break
        check(manifest is not None, f"image {image} has no CLI manifest")
        clis = manifest.get("clis") if isinstance(manifest, dict) else None
        check(isinstance(clis, list) and clis, f"image {image} has no pinned CLIs")
        entries = []
        for cli in clis:
            check(isinstance(cli, dict), f"image {image}: malformed CLI entry")
            package, version, lock = cli.get("package"), cli.get("version"), cli.get("lock")
            match = re.fullmatch(r"locks/([A-Za-z0-9._-]+)/package-lock\.json", lock or "")
            check(match is not None and match.group(1) not in (".", ".."),
                  f"image {image}: unexpected CLI lock path {lock!r}")
            check(isinstance(package, str) and isinstance(version, str),
                  f"image {image}: {lock} has no package and version in the manifest")
            entries.append((match.group(1), lock, package, version))
        if destination.exists():
            check(destination.is_dir() and not destination.is_symlink()
                  and not any(destination.iterdir()),
                  f"the lock directory is not empty: {destination}")
        else:
            destination.mkdir(parents=True)
        for directory, lock, package, version in entries:
            target = destination / directory / "package-lock.json"
            target.parent.mkdir(parents=True, exist_ok=True)
            d.run(["docker", "cp", f"{container}:/usr/share/canterlot/{lock}", str(target)])
            _require_plain_file(target, f"image {image}: {lock}")
            try:
                pinned = json.loads(target.read_text())
            except (OSError, ValueError) as error:
                raise Failure(f"image {image}: {lock} is not a lock file: {error}") from error
            entry = (pinned.get("packages") or {}).get(f"node_modules/{package}")
            check(isinstance(entry, dict) and entry.get("version") == version,
                  f"image {image}: {lock} does not pin {package} {version}")
    finally:
        d.run(["docker", "rm", "-f", container], check_status=False)
        try:
            scratch.unlink()
        except FileNotFoundError:
            pass
    return destination


def make_updater_inputs_readable(directory, inputs=None):
    """Доступ updater'а к сгенерированным входам установки, без рекурсивного chmod.

    Каталог получает traverse; файлы выпуска — 0644 (helper сохраняет режим при
    замене), `.env` и оверлеи — чтение через ACL для uid 0, `.env` без группы и
    «остальных». Ссылки и hardlink'и отвергаются, остальное не трогается.
    """
    if inputs is None:
        return d.make_install_inputs_readable(directory)
    return d.make_install_inputs_readable(directory, inputs)


def repository_digest(ref, digests):
    """Digest именно этого репозитория: `RepoDigests` может начинаться с чужого.

    Образ, пришедший из другого реестра, хранит несколько `repo@sha256:…`; первый
    элемент не доказывает, что запушен нужный тег. Совпадение ищется по точному
    репозиторию без тега и должно быть единственным.
    """
    repository = ref.rsplit(":", 1)[0]
    check(isinstance(digests, list), f"{ref} has no readable RepoDigests: {digests!r}")
    matches = [item for item in digests
               if isinstance(item, str)
               and re.fullmatch(re.escape(repository) + r"@sha256:[0-9a-f]{64}", item)]
    check(len(matches) == 1,
          f"{ref} has {len(matches)} digests for {repository} in RepoDigests: {digests}")
    return matches[0].split("@", 1)[1]


def image_version(images, name="hub"):
    data = json.loads(Path(images).read_text())
    image = (data.get(name) or {}).get("id")
    check(image, f"no {name} image id in {images}")
    text = d.run(["docker", "image", "inspect", "--format",
                  '{{index .Config.Labels "org.opencontainers.image.version"}}', image]).stdout.strip()
    check(text, f"image {image} has no release version label")
    return text


def project_npm(locks, public, cache=None):
    """Наполнить общий кэш и собрать публичную проекцию под блокировкой.

    Кэш общий для прогонов и параллельных процессов. Без блокировки два процесса
    одновременно писали бы один `.part`, а проверка integrity увидела бы чужой хвост.
    """
    cache = Path(cache or NPM_CACHE)
    cache.mkdir(parents=True, exist_ok=True)
    descriptor = os.open(cache / ".e2e-lock", os.O_CREAT | os.O_RDWR, 0o644)
    try:
        fcntl.flock(descriptor, fcntl.LOCK_EX)
        args = [str(d.HERE / "npm-cache.sh"), "--cache", str(cache)]
        for lock in locks:
            args += ["--locks", str(lock)]
        if public is not None:
            args += ["--public", str(public)]
        subprocess.run(args, check=True)
    finally:
        fcntl.flock(descriptor, fcntl.LOCK_UN)
        os.close(descriptor)


class Releases:
    """Два выпуска в каталоге, который раздаёт release-server: v1 — файлы, v2 — цель."""

    def __init__(self, ctx, stack, previous, candidate):
        self.ctx = ctx
        self.stack = stack
        self.previous = previous
        self.candidate = candidate
        self.v1 = image_version(previous)
        self.v2 = image_version(candidate)
        check(version_key(self.v2) > version_key(self.v1),
              f"the candidate {self.v2} is not newer than the previous release {self.v1}")
        self.root = stack.releases
        self.root.mkdir(parents=True, exist_ok=True)
        os.chmod(self.root, 0o755)
        self.dir1 = self.root / f"v{self.v1}"
        self.dir2 = self.root / f"v{self.v2}"
        published = ctx.publish_images(json.loads(Path(candidate).read_text()), self.v2)
        self.candidate_files = stack.root / "candidate-images.json"
        self.candidate_files.write_text(json.dumps(published))
        render_release(ctx, previous, self.dir1, self.v1, release=False)
        render_release(ctx, self.candidate_files, self.dir2, self.v2, release=True)
        self.asset_digests = published
        self.latest(self.v2)

    def latest(self, version):
        """Последний выпуск, о котором сервер расскажет хабу."""
        write_public(self.root / "latest", f"v{version}\n")

    def normal(self):
        """Починенная цель: те же файлы выпуска без подстроенного отказа."""
        shutil.rmtree(self.dir2)
        render_release(self.ctx, self.candidate_files, self.dir2, self.v2, release=True)
        self.latest(self.v2)

    def break_before_migrations(self):
        break_before_migrations(self.dir2)

    def break_after_migrations(self):
        break_after_migrations(self.dir2)



def image_id_of(ref):
    """Текущий id тега или None; тег без точного id считается чужим и не трогается."""
    done = d.run(["docker", "image", "inspect", "--format", "{{.Id}}", ref], check_status=False)
    if done.returncode != 0:
        return None
    value = done.stdout.strip()
    check(re.fullmatch(r"sha256:[0-9a-f]{64}", value) is not None,
          f"docker reported a strange image id for {ref}: {value!r}")
    return value


class Context:
    def __init__(self, images, previous, *, shared=None, nonce=None, work=None, ports=None,
                 registry_port=None, subnets=None, declared_stacks=None, ownership=None,
                 worker_index=None):
        self.images = images
        self.previous = previous
        self.run_id = nonce or str(os.getpid())
        # В параллельном режиме каталог уже зарегистрирован во владении: создаём его
        # только здесь и помечаем nonce, чтобы уборка не тронула чужой каталог.
        if work is None:
            self.work = Path(tempfile.mkdtemp(prefix="aio-test-e2e.",
                                              dir=os.environ.get("TMPDIR") or "/tmp"))
            os.chmod(self.work, 0o755)
        else:
            self.work = Path(work)
            check(not self.work.exists(), f"work directory already exists: {self.work}")
            self.work.mkdir(parents=True)
            os.chmod(self.work, 0o755)
            (self.work / ".ownership-nonce").write_text(f"{self.run_id}\n")
        self.uid = os.getuid() or 1000
        self.gid = os.getgid() or 1000
        self.npm_cache = NPM_CACHE
        self.npm_registry = self.work / "npm-registry"
        self.tool_image = TOOL_IMAGE
        self.stacks = {}
        self.broken = {}
        self.used = []
        self.speech_ref = None
        self.speech_reason = None
        self._prepared = False
        # Скрипты для контейнеров от 65534 лежат отдельно: файлы рабочей копии могли
        # достаться от git под umask 077 и были бы нечитаемы в только-читаемом mount.
        self.scripts = None
        # Локальный реестр: та же роль, что у настоящего при публикации выпуска.
        self.registry = None
        self.registry_port = None
        self.registry_port_hint = registry_port
        self.registry_data = None
        self.published = {}
        self.created_tags = []
        self._previous_locks = None
        self.shared = shared
        self.ownership = ownership
        self.worker_index = worker_index
        self.ports = list(ports or [])
        self.subnets = list(subnets or [])
        self.declared_stacks = None if declared_stacks is None else set(declared_stacks)
        self.cleanup_errors = []

    def allocate_port(self):
        """Порт из выданного родителем набора; без набора — свободный сейчас."""
        if not self.ports:
            if self.ownership is not None:
                raise Failure("the preallocated port budget of this worker is exhausted")
            return d.free_port()
        port = self.ports.pop(0)
        with socket.socket() as sock:
            try:
                sock.bind(("127.0.0.1", port))
            except OSError as error:
                raise Failure(f"the preallocated port {port} is busy: {error}") from error
        return port

    def allocate_subnets(self, count):
        if not self.subnets:
            if self.ownership is not None:
                raise Failure("the preallocated subnet budget of this worker is exhausted")
            return d.free_subnets(count)
        check(len(self.subnets) >= count, "not enough preallocated test subnets")
        # Во владении подсеть записана как 172.30.N.0/24, а render.sh ждёт третий октет.
        return [self.subnets.pop(0).removesuffix(".0/24") for _ in range(count)]

    def _owned(self, kind, name, image_id=None):
        """Проверить, что родитель записал ресурс до запуска этого процесса."""
        if self.ownership is None or self.worker_index is None:
            return
        data = self.ownership.read()
        item = next((entry for entry in data.get("resources", [])
                     if entry.get("worker") == self.worker_index
                     and entry.get("kind") == kind and entry.get("name") == name), None)
        check(item is not None, f"{kind} {name} was not registered before the worker started")
        if image_id is not None:
            check(item.get("id") == image_id,
                  f"{kind} {name} was registered for {item.get('id')}, not {image_id}")

    def prepare(self):
        """Реестр npm, образы модели и заглушки — один раз перед первым стендом."""
        if self._prepared:
            return
        self.scripts_dir()
        if self.shared is not None:
            # Родитель уже наполнил кэш и собрал публичную проекцию: процесс только
            # читает её. Общий кэш не удаляется и не меняется.
            self.npm_registry = Path(self.shared["npm_public"])
            self._previous_locks = self.shared.get("previous_locks")
            self.speech_ref = self.shared.get("speech_ref")
            self.speech_reason = self.shared.get("speech_reason")
            self._prepared = True
            return
        if not d.image_present(self.tool_image):
            d.run(["docker", "pull", self.tool_image], timeout=1800)
        # Образ базы общий для всех стендов; случаи обновления не тянут его через пул.
        if not d.image_present(POSTGRES_IMAGE):
            done = d.run(["docker", "pull", POSTGRES_IMAGE], check_status=False, timeout=1800)
            check(done.returncode == 0,
                  f"cannot pull {POSTGRES_IMAGE}: {(done.stderr or done.stdout)[-500:]}")
        locks = [str(d.REPO / "cli/locks")]
        if self.previous is not None:
            locks.append(str(self.previous_cli_locks()))
        project_npm(locks, self.npm_registry)
        ref = f"{SPEECH_REPO}:{d.DEFAULT_MODEL}"
        if d.image_present(ref) or d.run(["docker", "pull", ref], check_status=False, timeout=1800).returncode == 0:
            self.speech_ref = ref
        else:
            self.speech_reason = f"speech model image {ref} is not available"
        self._prepared = True

    def previous_cli_locks(self):
        """CLI прежнего выпуска: его воркер ставит именно свои закреплённые версии.

        Набор берётся из образа прежнего воркера по неизменяемому id: tags меняются, а
        lock-файлы кандидата не содержат архивов, которых у кандидата уже нет.
        """
        if self._previous_locks is None and self.shared is not None:
            self._previous_locks = self.shared.get("previous_locks")
            check(self._previous_locks, "shared preparation has no previous CLI locks")
        if self._previous_locks is None:
            images = json.loads(Path(self.previous).read_text())
            image = (images.get("worker") or {}).get("id")
            check(image, f"no worker image id in {self.previous}")
            self._previous_locks = extract_cli_locks(
                image, self.work / "previous-cli", name=f"{self.run_id}-previous")
        return self._previous_locks

    def scripts_dir(self):
        """Публичная копия серверных скриптов для mount в контейнеры от 65534."""
        if self.scripts is None:
            directory = self.work / "e2e-scripts"
            directory.mkdir(mode=0o755, exist_ok=True)
            directory.chmod(0o755)
            for name in ("stub.py", "release-server.py"):
                target = directory / name
                shutil.copyfile(d.HERE / name, target)
                target.chmod(0o644)
            self.scripts = directory
        return self.scripts

    def registry_address(self):
        self.start_registry()
        return f"127.0.0.1:{self.registry_port}"

    def start_registry(self):
        """Одноразовый реестр на 127.0.0.1: docker daemon разрешает его без TLS."""
        if self.registry is not None:
            return
        self.prepare()
        self.registry_port = (self.registry_port_hint if self.registry_port_hint is not None
                              else self.allocate_port())
        name = f"e2e536-{self.run_id}-registry"
        data = f"{name}-data"
        self._owned("registry", name)
        self._owned("registry-volume", data)
        d.run(["docker", "run", "-d", "--name", name,
               "-p", f"127.0.0.1:{self.registry_port}:5000",
               "-v", f"{data}:/var/lib/registry", "registry:2"], timeout=900)
        self.registry = name
        self.registry_data = data

        def ready():
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with opener.open(f"http://127.0.0.1:{self.registry_port}/v2/", timeout=3) as reply:
                return reply.status == 200

        wait_for("the local image registry", ready, 120)

    def publish_images(self, images, version):
        """Пушит образы выпуска в локальный реестр: файлы получают repo@sha256:…, как в выпуске."""
        if version in self.published:
            return self.published[version]
        self.start_registry()
        published = {}
        for name, entry in sorted(images.items()):
            if not isinstance(entry, dict) or not entry.get("id"):
                continue
            # Тег привязан к nonce прогона: чужой/старый тег не перезаписывается, а
            # render получает digest и от тега не зависит.
            ref = f"127.0.0.1:{self.registry_port}/canterlot-{name}:{version}-{self.run_id}"
            self._owned("tag", ref, entry["id"])
            existing = image_id_of(ref)
            check(existing is None, f"refusing to replace an existing tag {ref} ({existing})")
            d.run(["docker", "tag", entry["id"], ref])
            current = image_id_of(ref)
            check(current == entry["id"],
                  f"{ref} points to {current}, expected {entry['id']} before the push")
            self.created_tags.append({"ref": ref, "id": entry["id"]})
            d.run(["docker", "push", ref], timeout=3600)
            raw = d.run(["docker", "image", "inspect", "--format",
                         "{{json .RepoDigests}}", ref]).stdout.strip()
            try:
                digests = json.loads(raw or "[]")
            except ValueError as error:
                raise Failure(f"{ref} has unreadable RepoDigests: {raw[:300]!r}") from error
            published[name] = {"id": entry["id"], "digest": repository_digest(ref, digests)}
        self.published[version] = published
        return published

    def render(self, images, out, version=None):
        args = [str(d.REPO / "scripts/compose/render.sh"), "--images", str(images), "--out", str(out),
                "--speech-model-repo", SPEECH_REPO]
        if version:
            args += ["--version", version]
        d.run(args)

    def stack(self, name, factory):
        """Общий стенд по имени; неудачная подготовка не повторяется для каждого случая."""
        if name in self.broken:
            raise Failure(f"stack {name} failed to start: {self.broken[name]}")
        if name not in self.stacks:
            try:
                self.prepare()
                factory()
            except Exception as error:
                self.broken[name] = f"{type(error).__name__}: {str(error)[:1500]}"
                raise
        stack = self.stacks[name]
        if stack not in self.used:
            self.used.append(stack)
        return stack

    def new_stack(self, name, images=None, **kwargs):
        if self.declared_stacks is not None:
            check(name in self.declared_stacks,
                  f"stack {name} was not declared in the ownership file before the run")
        stack = d.Stack(self, name, images or self.images, **kwargs)
        # Запоминается до запуска: упавший стенд тоже гасится и отдаёт журналы.
        self.stacks[name] = stack
        self.used.append(stack)
        stack.prepare()
        return stack

    def drop(self, name):
        stack = self.stacks.pop(name, None)
        if stack is None or os.environ.get("E2E_KEEP") == "1":
            return
        try:
            stack.down(volumes=True)
            if stack.projects.exists():
                stack.chown_projects(os.getuid(), os.getgid())
        except Exception as error:
            self.cleanup_errors.append(f"{stack.project}: {error}")
            print(f"compose-e2e: cleanup of {stack.project} failed: {error}", file=sys.stderr)

    def close(self):
        for name in list(self.stacks):
            self.drop(name)
        if os.environ.get("E2E_KEEP") == "1":
            print(f"compose-e2e: stacks and files are kept in {self.work}")
            return
        if self.registry:
            d.run(["docker", "rm", "-f", self.registry], check_status=False)
            d.run(["docker", "volume", "rm", self.registry_data], check_status=False)
        for item in self.created_tags:
            ref, expected = item["ref"], item["id"]
            current = image_id_of(ref)
            if current is None:
                continue
            if current != expected:
                self.cleanup_errors.append(
                    f"tag {ref} points to {current}, expected {expected}")
                print(f"compose-e2e: refusing to remove repointed tag {ref}", file=sys.stderr)
                continue
            d.run(["docker", "rmi", ref], check_status=False)
        if self.ownership is not None:
            # Под параллельным прогоном каталог удаляется только со своим маркером:
            # подменённый путь оставляем родителю, который откажет и не тронет чужое.
            try:
                own.remove_work(self.work, self.run_id)
            except (OSError, own.OwnershipError) as error:
                self.cleanup_errors.append(f"{self.work}: {error}")
                print(f"compose-e2e: cannot remove {self.work}: {error}", file=sys.stderr)
        else:
            shutil.rmtree(self.work, ignore_errors=True)
        if self.ownership is not None and self.cleanup_errors:
            raise Failure("cleanup failed: " + "; ".join(self.cleanup_errors)[:1500])


# --- общий стенд ---


def wait_first_report(stack, timeout=120):
    """Дождаться зафиксированного первого отчёта машины.

    До отчёта карточка уже available, но worker_version пуста, а харнессов нет.
    worker_version и строки харнессов пишутся одной транзакцией отчёта, поэтому
    непустая worker_version доказывает, что первый снимок уже сохранён.
    """
    wait_for("the worker's first machine report",
             lambda: stack.machine().get("worker_version"), timeout, 2)


def main_stack(ctx):
    def start():
        stack = ctx.new_stack("main")
        stack.up(timeout=900)
        stack.wait_hub()
        # Вход по ссылке из журнала init: её саму проверяет signin_link.
        stack.read_init_link()
        stack.signed_in_with_init_link = stack.api.sign_in(stack.init_link)
        check(stack.signed_in_with_init_link == 200,
              f"sign-in with the init link: HTTP {stack.signed_in_with_init_link}")
        stack.wait_worker()
        wait_first_report(stack)
        stack.initial_versions = stack.installed_versions()
        stack.configure_clis()

    return ctx.stack("main", start)


CASES = {}


def case(name, stack=None):
    def register(function):
        CASES[name] = (function, stack)
        return function

    return register


def schema_version(stack):
    return int(stack.scalar("select max(version) from _sqlx_migrations where success"))


def identity(stack):
    return stack.scalar("select installation_id || ' ' || restore_generation from installation")


def executions(stack, conversation):
    return stack.sql(
        "select state, coalesce(outcome, '') from executions "
        f"where conversation_id = '{conversation}' order by generation"
    )


def no_supervisor_died(stack):
    count = stack.scalar("select count(*) from executions where outcome = 'supervisor_died'")
    check(count == "0", f"{count} executions ended with supervisor_died")


def service_exit(stack, service):
    row = stack.containers()[service]
    return row["State"], row["ExitCode"]


# --- случаи ---


@case("fresh_bootstrap", "main")
def fresh_bootstrap(ctx):
    stack = main_stack(ctx)
    services = ["secrets", "init", "worker-init"] + (["speech-model"] if stack.dictation else [])
    for service in services:
        check(service_exit(stack, service) == ("exited", 0), f"{service}: {service_exit(stack, service)}")
    init = stack.logs("init")
    check("state=Fresh" in init, f"init did not classify a fresh install:\n{init[-1500:]}")
    check("bootstrap failed" not in init, f"init reported a failure:\n{init[-1500:]}")
    counts = stack.sql("select (select count(*) from installation), (select count(*) from owners), "
                       "(select count(*) from machines), "
                       "(select count(*) from machines where slot = 'aio-worker')")[0]
    check(counts == ["1", "1", "1", "1"], f"installation, owners, machines, aio-worker: {counts}")
    check(schema_version(stack) == SCHEMA, f"schema {schema_version(stack)}, repository has {SCHEMA}")
    status, _, headers = stack.api.raw("GET", "/")
    check(status == 200 and "text/html" in headers.get("content-type", ""), f"PWA index: {status}")
    csp = headers.get("content-security-policy") or ""
    check(f"ws://localhost:{stack.port}" in csp, f"CSP does not allow the WebSocket origin: {csp[:300]}")
    config = stack.api.call("GET", "/api/v1/config")
    check(config["deployment"] == "compose", f"deployment: {config['deployment']}")
    check(stack.initial_versions == PINS, f"installed CLIs {stack.initial_versions}, release pins {PINS}")
    machine = stack.machine()
    check(machine["availability"] == "available", f"worker: {machine['availability']}")
    if stack.dictation:
        wait_for("speech healthy", lambda: stack.inspect("speech", "{{.State.Health.Status}}") == "healthy", 180, 3)
    return {"version": config["version"], "schema": SCHEMA, "clis": stack.initial_versions}


@case("signin_link", "main")
def signin_link(ctx):
    stack = main_stack(ctx)
    lines = stack.read_init_link()
    check(len(lines) == 1, f"init printed {len(lines)} sign-in lines")
    check(stack.init_link.startswith(stack.origin + "/"), f"link origin differs from {stack.origin}")
    check(stack.signed_in_with_init_link == 200, f"the init link signed in with {stack.signed_in_with_init_link}")
    reused = d.Api(stack.origin).sign_in(stack.init_link)
    check(reused >= 400, f"the one-time link worked twice: HTTP {reused}")
    check(stack.init_line.endswith(d.RECOVERY_COMMAND),
          f"the printed command differs: {stack.init_line.split('run: ')[-1]}")
    fresh = d.Api(stack.origin)
    status = fresh.sign_in(stack.recovery_link())
    check(status == 200, f"link from the printed command: HTTP {status}")
    me = fresh.call("GET", "/api/v1/me")
    check(me["login"] == "owner", f"owner login: {me['login']}")
    return {"reuse_status": reused}


@case("proxy_ok_worker_egress_blocked", "main")
def proxy_ok_worker_egress_blocked(ctx):
    stack = main_stack(ctx)
    status, _, _ = stack.api.raw("GET", "/api/v1/me", headers={
        "x-canterlot-proxy": "forged", "x-forwarded-for": "203.0.113.9", "remote-user": "intruder"})
    check(status == 200, f"a request through Caddy with forged proxy headers: HTTP {status}")
    check(d.Api(stack.origin).raw("GET", "/api/v1/me")[0] == 401, "an anonymous request was not refused")

    def curl(target):
        done = stack.exec("worker", f"curl -sS -o /dev/null -m 8 --noproxy '*' -w '%{{http_code}}' {target}",
                          check_status=False)
        return done.returncode, done.stdout.strip(), done.stderr.strip()

    code, status, error = curl("http://stub:8090/healthz")
    check(code == 0 and status == "200", f"control request to the stub failed: {code} {status} {error}")
    blocked = {}
    for target in ("https://registry.npmjs.org/", "https://api.anthropic.com/", "http://1.1.1.1/",
                   "postgres:5432"):
        code, status, error = curl(target)
        check(code != 0, f"the worker reached {target}: {status}")
        blocked[target] = (error.splitlines() or [str(code)])[0][:120]
    code, status, error = curl("http://hub:8080/api/v1/me")
    check(code == 0 and status in ("401", "403"), f"hub:8080 bypassing Caddy: {code} {status} {error}")
    networks = json.loads(stack.inspect("worker", "{{json .NetworkSettings.Networks}}"))
    check(list(networks) == [f"{stack.project}_core"], f"worker networks: {list(networks)}")
    return {"blocked": blocked}


def stub_requests(stack):
    """Записи заглушки о запросах моделей: по одной на ход."""
    return [json.loads(line) for line in stack.logs("stub").splitlines() if line.startswith('{"turn"')]


def one_turn(harness, path):
    def run(ctx):
        stack = main_stack(ctx)
        seen = len(stub_requests(stack))
        conversation = stack.new_conversation(harness, f"turn {harness}")
        stack.turn(conversation, "msg-BRAVO", "ANSWER-BRAVO", 240)
        new = stub_requests(stack)[seen:]
        check(any(entry["turn"].endswith(path) for entry in new), f"the stub got no new {path} request")

    return run


case("turn_claude", "main")(one_turn("claude_code", "/messages"))
case("turn_codex", "main")(one_turn("codex", "/responses"))
@case("turn_opencode", "main")
def turn_opencode(ctx):
    one_turn("opencode", "/chat/completions")(ctx)
    # Известная граница: провайдер владельца, не opencode-go, в каталог compose не попадает.
    catalog = [m["id"] for m in main_stack(ctx).harness("opencode")["models"]]
    return {"owner_provider_in_catalog": any(m.startswith("fake/") for m in catalog)}
case("turn_pi", "main")(one_turn("pi", "/chat/completions"))


def tool_call(tool, arguments):
    return f"CALL[{tool}]{json.dumps(arguments)}ENDCALL"


@case("isolated_accept", "main")
def isolated_accept(ctx):
    stack = main_stack(ctx)
    parent = stack.new_conversation("claude_code", "isolated parent", permission_mode="bypass")
    stack.turn(parent, "msg-ECHO " + tool_call(
        "ToolSearch", {"query": "select:mcp__canterlot__session_spawn"}), "TOOLRESULT", 240)
    stack.say(parent, "msg-JULIETT " + tool_call(".*session_spawn", {
        "harness": "claude_code", "model": "haiku", "brief": "msg-KILO", "isolated": True,
        "title": "isolated child", "subscribe": False}))

    def child():
        items = stack.api.call("GET", "/api/v1/conversations?limit=50")["items"]
        return next((c["id"] for c in items if c["title"] == "isolated child"), None)

    try:
        conversation = wait_for("the spawned child session", child, 180)
    except Failure as error:
        raise Failure(f"{error}\n{stack.brief(parent)}")
    stack.expect(conversation, "ANSWER-KILO", 240)
    detail = stack.detail(conversation)
    worktree = detail["worktree"]
    check(worktree and worktree["state"] != "removed", f"child has no worktree: {worktree}")
    stack.turn(conversation, "msg-LIMA " + tool_call("Bash", {"command": (
        "pwd; echo x > isolated.txt; git add isolated.txt; "
        "git -c user.name=e2e -c user.email=e2e@example.invalid commit -qm isolated-commit; "
        "git log --oneline -1")}), "isolated-commit", 240)
    stack.api.call("POST", f"/api/v1/conversations/{conversation}/accept", {"force": False})
    wait_for("the worktree to be removed",
             lambda: stack.detail(conversation)["worktree"]["state"] == "removed", 180, 2)
    check(stack.detail(conversation)["accepted"], "the child is not marked accepted")
    listing = stack.sh("cd /workspace/repo && git worktree list && git log --all --format=%s")
    check("isolated-commit" in listing, f"the commit is gone after accept:\n{listing}")
    check(worktree["path"] not in listing, f"the worktree is still registered:\n{listing}")
    return {"branch": worktree["branch"]}


@case("codex_read_only_refused", "main")
def codex_read_only_refused(ctx):
    stack = main_stack(ctx)
    wait_for("the Codex sandbox verdict", lambda: stack.harness("codex").get("sandbox_unavailable"), 180, 3)
    codex = stack.harness("codex")
    check("read_only" not in codex["permission_modes"], f"modes offered: {codex['permission_modes']}")

    def refused(method, path, body=None):
        try:
            stack.api.call(method, path, body)
        except ApiError as error:
            check(error.status == 409 and error.code == "codex_sandbox_unavailable",
                  f"{path}: {error.status} {error.body}")
            message = error.body["error"].get("message", "")
            check("Песочница Codex" in message, f"no Russian reason: {message}")
            return message
        raise Failure(f"{method} {path} was accepted without a Codex sandbox")

    message = refused("POST", "/api/v1/conversations", {
        "machine_id": stack.machine()["id"], "harness": "codex", "model": d.MODELS["codex"], "effort": "low",
        "workdir": "/workspace/repo", "title": "read only", "start": True, "permission_mode": "read_only"})
    conversation = stack.new_conversation("codex", "side parent", permission_mode="bypass")
    stack.turn(conversation, "msg-BRAVO", "ANSWER-BRAVO", 240)
    refused("POST", f"/api/v1/conversations/{conversation}/side")
    return {"reason": codex["sandbox_unavailable"], "message": message}


@case("dictation_live_and_final", "main")
def dictation_live_and_final(ctx):
    ctx.prepare()
    if ctx.speech_ref is None:
        raise Skip(ctx.speech_reason)
    if not d.have_espeak():
        raise Skip("espeak-ng is not installed to synthesize the test clip")
    stack = main_stack(ctx)

    def warm():
        stack.api.call("POST", "/api/v1/dictation/warm")
        status = stack.api.call("GET", "/api/v1/dictation/status")
        return status if status["available"] and status["engine"] == "warm" else None

    status = wait_for("a warm dictation engine", warm, 420, 5)
    check(status["mode"] == "cpu", f"dictation mode: {status}")
    pcm = d.synthesize_speech(DICTATION_TEXT)
    started = time.monotonic()
    result = stack.dictate(pcm)
    elapsed = time.monotonic() - started
    check(result["error"] is None, f"dictation error: {result['error']}")
    live = [text for text in result["texts"] if text]
    check(live, f"no live text updates; states {result['states']}")
    final = (result["final"] or {}).get("text", "").strip()
    check(final and result["final"]["reason"] == "finish", f"final: {result['final']}")
    check(re.search(r"[а-яё]{3}", final.lower()), f"final text is not Russian speech: {final!r}")
    return {"clip_seconds": round(len(pcm) / 32000, 1), "elapsed_seconds": round(elapsed, 1),
            "live_updates": len(live), "final": final}


def busy_turn(stack, title):
    """Сессия с одним законченным ходом и вторым, застрявшим у провайдера."""
    conversation = stack.new_conversation("claude_code", title, permission_mode="bypass")
    stack.turn(conversation, "msg-BRAVO", "ANSWER-BRAVO", 240)
    slow = lambda: sum(1 for entry in stub_requests(stack) if entry["nap"] == 600)
    before = slow()
    stack.say(conversation, "msg-WHISKEY NAP=600")
    wait_for("the stub to receive the slow request", lambda: slow() > before, 120)
    stack.wait_state(conversation, "working", timeout=60)
    return conversation


def ended_by_shutdown(stack, conversation):
    wait_for("the execution outcome to reach the hub",
             lambda: executions(stack, conversation)[-1][1] != "", 120, 2)
    state, outcome = executions(stack, conversation)[-1]
    check(outcome == "machine_shutdown", f"execution ended {state}/{outcome}, not machine_shutdown")


def wakes_again(stack, conversation):
    stack.turn(conversation, "msg-NOVEMBER", "ANSWER-NOVEMBER", 240)
    check("ANSWER-BRAVO" in stack.blocks(conversation), "earlier history is lost")


@case("worker_restart_mid_turn", "main")
def worker_restart_mid_turn(ctx):
    stack = main_stack(ctx)
    runner = stack.new_conversation("opencode", "long job", permission_mode="bypass")
    stack.turn(runner, "msg-UNIFORM " + tool_call("canterlot_job_run", {
        "title": "long", "shell": "sleep 600", "workdir": "/workspace/repo", "wait_seconds": 0}),
        "TOOLRESULT", 240)
    job = wait_for("the in-place job to run", lambda: stack.scalar(
        "select id from jobs where title = 'long' and state = 'running' order by created_at desc limit 1"), 120)
    conversation = busy_turn(stack, "restart mid-turn")
    started = time.monotonic()
    stack.compose("restart", "worker", timeout=300)
    stopped_in = time.monotonic() - started
    stack.wait_worker(300)
    ended_by_shutdown(stack, conversation)
    wait_for("the job outcome", lambda: stack.scalar(f"select state from jobs where id = '{job}'") != "running", 120, 2)
    row = stack.sql(f"select state, coalesce(end_reason, '') from jobs where id = '{job}'")[0]
    check(row == ["failed", "machine_shutdown"], f"in-place job ended {row}")
    no_supervisor_died(stack)
    logs = stack.logs("worker")
    check("container_drained" in logs, f"the worker did not drain:\n{logs[-1500:]}")
    wakes_again(stack, conversation)
    return {"restart_seconds": round(stopped_in, 1)}


@case("compose_down_with_hub", "main")
def compose_down_with_hub(ctx):
    stack = main_stack(ctx)
    conversation = busy_turn(stack, "down mid-turn")
    before = identity(stack)
    # `down` в два шага: между остановкой всех служб разом и удалением видно, чем кончил воркер.
    started = time.monotonic()
    stack.compose("stop", "--timeout", "60", timeout=300)
    stopped_in = time.monotonic() - started
    check(service_exit(stack, "worker") == ("exited", 0), f"worker: {service_exit(stack, 'worker')}")
    logs = stack.logs("worker")
    check("container_drained" in logs, f"the worker did not drain while the hub stopped:\n{logs[-1500:]}")
    check(stopped_in < 55, f"the stack stopped in {stopped_in:.0f}s: something used up the grace period")
    stack.down()
    stack.up(timeout=600)
    stack.wait_hub()
    stack.wait_worker(600)
    check(stack.api.call("GET", "/api/v1/me")["login"] == "owner", "the session cookie did not survive")
    check(identity(stack) == before, "installation identity changed")
    check(stack.scalar("select count(*) from machines") == "1", "a second machine appeared")
    init = stack.logs("init")
    check("state=Consistent" in init and "bootstrap failed" not in init, f"init rerun:\n{init[-1500:]}")
    check(d.SIGNIN_PREFIX.strip() in init, "no password or passkey yet, so init must print a new sign-in link")
    ended_by_shutdown(stack, conversation)
    no_supervisor_died(stack)
    wakes_again(stack, conversation)
    return {"stop_seconds": round(stopped_in, 1)}


def login_facts(stack):
    return {
        "codex": stack.sh("codex login status 2>&1"),
        "files": stack.sh("cd /home/canterlot && sha256sum .codex/auth.json .claude/settings.json "
                          ".pi/agent/models.json .config/opencode/opencode.json"),
    }


@case("restart_keeps_logins", "main")
def restart_keeps_logins(ctx):
    stack = main_stack(ctx)
    sessions = {}
    for harness in ("claude_code", "codex"):
        sessions[harness] = stack.new_conversation(harness, f"kept {harness}")
        stack.turn(sessions[harness], "msg-BRAVO", "ANSWER-BRAVO", 240)
    before = login_facts(stack)
    check("API key" in before["codex"], f"codex login status: {before['codex']}")
    history = {h: [i.get("id") or i.get("block_id") for i in stack.history(c)] for h, c in sessions.items()}
    stack.compose("restart", timeout=600)
    stack.wait_hub()
    stack.wait_worker(600)
    after = login_facts(stack)
    check(after == before, f"logins changed: {before} -> {after}")
    for harness, conversation in sessions.items():
        kept = [i.get("id") or i.get("block_id") for i in stack.history(conversation)]
        check(kept[: len(history[harness])] == history[harness], f"{harness}: history changed after restart")
        stack.turn(conversation, "msg-OSCAR", "ANSWER-OSCAR", 240)
    no_supervisor_died(stack)


@case("uid_change", "main")
def uid_change(ctx):
    stack = main_stack(ctx)
    other = 1001 if ctx.uid != 1001 else 1002
    kept = stack.new_conversation("codex", "before uid change")
    stack.turn(kept, "msg-BRAVO", "ANSWER-BRAVO", 240)
    before = login_facts(stack)

    def switch(uid, gid, word):
        stack.uid, stack.gid = uid, gid
        stack.chown_projects(uid, gid)
        stack.write_env()
        stack.up(timeout=600)
        stack.wait_hub()
        stack.wait_worker(600)
        check(stack.sh("id -u; id -g").split() == [str(uid), str(gid)], "worker runs as another user")
        probe = stack.exec(
            "worker", f"cd /workspace/repo && git status --porcelain && echo {word} > uid-{word}.txt "
            "&& rm uid-" + word + ".txt && stat -c %u:%g . && stat -c %u:%g /home/canterlot", check_status=False)
        text = probe.stdout + probe.stderr
        check(probe.returncode == 0 and "dubious ownership" not in text, f"projects as uid {uid}: {text}")
        check(text.split()[-2:] == [f"{uid}:{gid}"] * 2, f"owners of the repo and worker-home: {text}")
        token = stack.read_volume("worker-conf", "stat -c %u /v/token")
        check(token == str(uid), f"worker-conf token belongs to uid {token}")
        check(login_facts(stack) == before, "logins in worker-home are not readable as before")
        stack.turn(kept, f"msg-{word}", f"ANSWER-{word}", 240)
        fresh = stack.new_conversation("pi", f"as uid {uid}")
        stack.turn(fresh, "msg-LIMA", "ANSWER-LIMA", 240)

    switch(other, other, "HOTEL")
    switch(ctx.uid, ctx.gid, "INDIA")
    no_supervisor_died(stack)
    return {"uids": [ctx.uid, other, ctx.uid]}


@case("offline_first_start", "offline")
def offline_first_start(ctx):
    def start():
        # Реестр не отвечает: так выглядит первый запуск без сети.
        stack = ctx.new_stack("offline", extra_env={"E2E_NPM_REGISTRY": "http://127.0.0.1:9/"})
        stack.up(timeout=900)

    stack = ctx.stack("offline", start)
    stack.wait_hub()
    stack.sign_in()
    wait_for("web to answer", lambda: stack.api.raw("GET", "/")[0] == 200, 60)
    if stack.dictation:
        wait_for("speech healthy", lambda: stack.inspect("speech", "{{.State.Health.Status}}") == "healthy", 180, 3)
    stack.wait_worker(900)
    wait_first_report(stack)
    logs = stack.logs("worker")
    for name in d.HARNESS_OF:
        check(f"{name} is not installed; restart the worker to retry" in logs, f"no retry hint for {name}")
    machine = stack.machine()
    shown = {h["id"]: h.get("installed_version") for h in machine["harnesses"]}
    missing = {h["id"]: h.get("error") for h in machine.get("missing_harnesses", [])}
    check(not any(shown.values()), f"CLIs installed without a registry: {shown}")
    failed = logs.count("install failed")
    time.sleep(45)
    check(stack.inspect("worker", "{{.RestartCount}} {{.State.Status}}") == "0 running", "the worker restarts")
    later = stack.logs("worker").count("install failed")
    check(failed == later == len(d.HARNESS_OF), f"installs are retried in a loop: {failed}, then {later}")
    # Сеть вернулась: повтор — пересоздание воркера.
    stack.extra_env = {}
    stack.write_env()
    stack.up("worker", timeout=600)
    wait_for("the CLIs after the registry is back", lambda: stack.installed_versions() == PINS, 900, 5)
    # Требование проверяется последним, чтобы отказ по нему не скрывал остального.
    check(set(missing) == set(PINS) and all(missing.values()),
          "everything else holds (hub, web and speech came up, no loop, retry hint in the worker log, "
          f"CLIs install once the registry is back), but the machine card offline listed {sorted(missing) or 'no'} "
          "CLIs as not installed with an error instead of all four (spec T5, Review Focus 4)")


def hub_only(ctx, name, **kwargs):
    def start():
        stack = ctx.new_stack(name, dictation=False, **kwargs)
        stack.up("hub", timeout=900)
        wait_for("hub healthy", lambda: stack.inspect("hub", "{{.State.Health.Status}}") == "healthy", 180, 2)

    return ctx.stack(name, start)


def failure_lines(text):
    return [line for line in text.splitlines() if "bootstrap failed" in line]


def lose_volume(stack, volume):
    stack.down()
    d.run(["docker", "volume", "rm", stack.volume(volume)])
    done = stack.up("hub", check_status=False, timeout=600)
    check(done.returncode != 0, f"the stack started without volume {volume}")


@case("partial_loss_hub_etc", "loss-etc")
def partial_loss_hub_etc(ctx):
    stack = hub_only(ctx, "loss-etc")
    before = identity(stack)
    machines = stack.sql("select id, name from machines")
    lose_volume(stack, "hub-etc")
    check(service_exit(stack, "init")[1] != 0, f"init: {service_exit(stack, 'init')}")
    lines = failure_lines(stack.logs("init"))
    check(len(lines) == 1, f"expected one failure line, got {lines}")
    for part in ("db_without_manifest", "hub-etc", "docs/deploy/compose.md#restore"):
        check(part in lines[0], f"the line does not mention {part}: {lines[0]}")
    check(identity(stack) == before, "installation identity changed")
    check(stack.sql("select id, name from machines") == machines, "machines changed")
    check(stack.read_volume("hub-etc", "find /v -type f | wc -l") == "0", "init wrote into the lost volume")
    return {"line": lines[0].strip()}


@case("partial_loss_pg_secret", "loss-secret")
def partial_loss_pg_secret(ctx):
    stack = hub_only(ctx, "loss-secret")
    manifest = stack.read_volume("hub-etc", "sha256sum /v/manifest/installation.toml /v/hub/tls/ca.crt")
    lose_volume(stack, "pg-secret")
    check(service_exit(stack, "secrets")[1] != 0, f"secrets: {service_exit(stack, 'secrets')}")
    lines = failure_lines(stack.logs("secrets", "init"))
    check(len(lines) == 1, f"expected one failure line, got {lines}")
    for part in ("secret_missing_pg", "pg-secret", "docs/deploy/compose.md#restore"):
        check(part in lines[0], f"the line does not mention {part}: {lines[0]}")
    check(stack.read_volume("pg-secret", "find /v -type f | wc -l") == "0", "a new password was generated")
    check(stack.read_volume("hub-etc", "sha256sum /v/manifest/installation.toml /v/hub/tls/ca.crt") == manifest,
          "the manifest or CA changed")
    return {"line": lines[0].strip()}


@case("origin_change", "origin")
def origin_change(ctx):
    def start():
        stack = ctx.new_stack("origin")
        stack.up(timeout=900)

    stack = ctx.stack("origin", start)
    stack.wait_hub()
    stack.sign_in()
    # Владелец только с ключом входа (Review Focus 5): без этого init печатает ссылку на
    # каждом запуске и смена адреса ничего не доказала бы. Ключ — строка в базе: init
    # смотрит лишь на её наличие.
    stack.sql("insert into owner_passkeys (id, owner_id, credential_id, passkey, name) "
              "select gen_random_uuid(), id, '\\x00'::bytea, '{}'::jsonb, 'e2e' from owners")
    again = stack.compose("run", "--rm", "-T", "init", timeout=300)
    check(d.SIGNIN_PREFIX not in again.stdout + again.stderr,
          "init printed a link to a passkey owner although the origin did not change")
    before = identity(stack)
    hub_before = stack.inspect("hub", "{{.Id}}")

    old = stack.origin
    # Меняется только CANTERLOT_ORIGIN; TLS off допускает localhost и 127.0.0.1.
    stack.origin = f"http://127.0.0.1:{stack.port}"
    stack.write_env()
    stack.up(timeout=600)
    lines = stack.read_init_link()
    check(len(lines) == 1 and stack.init_link.startswith(stack.origin + "/"),
          f"init printed {len(lines)} sign-in lines for {stack.origin} (was {old})")
    check(identity(stack) == before, "installation identity changed")
    stack.api = d.Api(stack.origin)
    stack.wait_hub()
    status = stack.api.sign_in(stack.init_link)
    if status == 200:
        return {"hub_recreated": stack.inspect("hub", "{{.Id}}") != hub_before}
    # Для отчёта: прежний ли это процесс хаба и помогает ли его пересоздание.
    kept = stack.inspect("hub", "{{.Id}}") == hub_before
    stack.up("--force-recreate", "--no-deps", "hub", timeout=600)
    stack.wait_hub()
    wait_for("hub healthy", lambda: stack.inspect("hub", "{{.State.Health.Status}}") == "healthy", 180, 2)
    after = d.Api(stack.origin).sign_in(stack.init_link)
    raise Failure(
        f"init printed a fresh link for {stack.origin}, but the running hub answered it with HTTP {status}"
        f" (hub container {'was not recreated by `up -d`' if kept else 'was recreated'}); after"
        f" `up -d --force-recreate hub` the same link gives HTTP {after}")


# --- обновление ---


def update_migrates(previous, candidate):
    """Есть ли миграция между схемой прежнего выпуска и схемой кандидата."""
    check(candidate >= previous,
          f"the candidate schema {candidate} is lower than the previous release schema {previous}: "
          "an update cannot downgrade the database")
    return candidate > previous


def check_target_schema(migrates, before_schema, after_schema, candidate, where):
    """Схема после подстроенного отказа и повтора — ровно схема кандидата.

    Направление проверки выбирает ожидаемая миграция, а не фактический результат:
    пара выпусков на одной схеме — законная, мигрировать в ней нечего.
    """
    check(after_schema == candidate,
          f"{where}: schema {before_schema} -> {after_schema}, the candidate is {candidate}")
    if migrates:
        check(after_schema > before_schema,
              f"{where}: the expected migration did not run: schema {before_schema} -> {after_schema}")
    else:
        check(after_schema == before_schema,
              f"{where}: the schema changed without a migration: {before_schema} -> {after_schema}")


def backup_dumps(stack):
    return stack.read_volume("backups", "cd /v && ls -1 | grep '^pre-' || true").split()


def backup_attempt_file(stack):
    """attempt.json как есть; None — файла нет."""
    text = stack.read_volume("backups", "if [ -e /v/attempt.json ]; then echo =; cat /v/attempt.json; fi")
    return text or None


def check_no_backup_change(dumps_before, attempt_before, dumps_after, attempt_after, where):
    """Без миграции bootstrap не снимает дамп и не заводит или не меняет attempt.json."""
    check(dumps_after == dumps_before,
          f"{where}: an update without a migration changed the dumps: {dumps_before} -> {dumps_after}")
    check(attempt_after == attempt_before,
          f"{where}: attempt.json changed without a migration: {attempt_before} -> {attempt_after}")


def verify_dump(ctx, stack, name, schema):
    """Дамп читается целиком и снят со схемы прежнего выпуска."""
    image = json.loads(Path(ctx.images).read_text())["hub"]["id"]
    done = d.run(["docker", "run", "--rm", "--network", "none", "--user", "0:0",
                  "--name", f"{stack.project}-restore", "-v", f"{stack.volume('backups')}:/b:ro",
                  image, "sh", "-c",
                  f"pg_restore --list /b/{name} >/dev/null && pg_restore -f /dev/null /b/{name} && "
                  f"pg_restore --data-only -t _sqlx_migrations -f - /b/{name}"]).stdout
    versions = [int(line.split("\t")[0]) for line in done.splitlines() if re.match(r"^\d+\t", line)]
    check(versions and max(versions) == schema,
          f"dump {name} holds schema {max(versions, default=None)}, expected {schema}")


class Update:
    """Стенд на файлах прежнего выпуска и переход на кандидата командами из PWA."""

    def __init__(self, ctx, name):
        if ctx.previous is None:
            raise Skip("no previous release")
        self.ctx = ctx
        self.stack = ctx.stack(name, lambda: self.start(name))
        self.worker_before = self.stack.worker_before

    def start(self, name):
        stack = self.ctx.new_stack(name, self.ctx.previous)
        stack.up("web", timeout=900)
        stack.wait_hub()
        stack.sign_in()
        # Прежний выпуск мог ещё не раздавать воркеру конфиг: тогда воркер не запускается.
        stack.worker_before = stack.read_volume("worker-conf", "test -f /v/worker.toml && echo yes || echo no") == "yes"
        if stack.worker_before:
            stack.up(timeout=900)
            stack.wait_worker()
            stack.configure_clis()

    def remember(self):
        stack = self.stack
        self.schema = schema_version(stack)
        self.identity = identity(stack)
        self.version = stack.api.call("GET", "/api/v1/config")["version"]
        stack.api.call("POST", "/api/v1/memory", {
            "level": "domain", "domain": "personal", "kind": "reference", "subject": "e2e marker",
            "body": "written before the update"})
        if self.worker_before:
            self.conversation = stack.new_conversation("pi", "before update")
            stack.turn(self.conversation, "msg-BRAVO", "ANSWER-BRAVO", 240)

    def command(self):
        """Команды обновления, которые PWA показывает владельцу, с файлами из каталога."""
        release = self.stack.root / "release"
        if not release.exists():
            self.ctx.render(self.ctx.images, release)
            sums = "".join(
                f"{hashlib.sha256((release / n).read_bytes()).hexdigest()}  {n}\n"
                for n in ("compose.yaml", "compose.grpc.yaml", "compose.sandbox.yaml",
                          "compose.updater.yaml"))
            (release / "SHA256SUMS").write_text(sums)
        version = self.version
        script = d.run(["node", "--input-type=module", "-e",
                        f"import {{composeUpdateCommand}} from {json.dumps(str(d.REPO / 'web/src/lib/updates/compose.ts'))};"
                        f"process.stdout.write(composeUpdateCommand({json.dumps(version)}, {json.dumps(version)}))"]).stdout
        # Выпуск ещё не опубликован: файлы берутся из каталога, а образы уже локальные.
        script, urls = re.subn(r"(?m)^url=.*$", f"url=file://{release}/v$V", script)
        script, pulls = re.subn(r"(?m)^docker compose pull &&\n", "", script)
        check(urls == 1 and pulls == 1, f"the update command changed shape:\n{script}")
        target = release / f"v{version}"
        if not target.exists():
            target.symlink_to(release)
        return script

    def run(self):
        script = self.command()
        started = time.monotonic()
        done = subprocess.run(["bash", "-c", script], cwd=self.stack.dir, env=d.clean_env(),
                              capture_output=True, text=True, timeout=900)
        if os.environ.get("E2E_TRACE") == "1":
            print(f"update command {self.stack.name}: {time.monotonic() - started:.1f}s, exit {done.returncode}",
                  flush=True)
        return done

    def dumps(self):
        return backup_dumps(self.stack)

    def attempt(self):
        return json.loads(self.stack.read_volume("backups", "cat /v/attempt.json"))

    def attempt_file(self):
        """attempt.json как есть; None — файла нет."""
        return backup_attempt_file(self.stack)

    def check_candidate_images(self):
        """Без миграции схема не отличает кандидата от прежнего выпуска: отличают образы."""
        images = json.loads(Path(self.ctx.images).read_text())
        for service in ("hub", "web") + (("worker",) if self.worker_before else ()):
            running = self.stack.inspect(service, "{{.Image}}")
            check(running == images[service]["id"],
                  f"{service} runs {running} after the update, the candidate image is {images[service]['id']}")

    def verify_dump(self, name):
        """Дамп читается целиком и снят со схемы прежнего выпуска."""
        verify_dump(self.ctx, self.stack, name, self.schema)

    def finished(self):
        """Хаб на схеме кандидата, прежние данные на месте, воркер работает."""
        stack = self.stack
        stack.wait_hub()
        schema = schema_version(stack)
        check(schema == SCHEMA, f"schema went {self.schema} -> {schema}; the repository has {SCHEMA}")
        check(identity(stack) == self.identity, "installation identity changed")
        check(stack.api.call("GET", "/api/v1/me")["login"] == "owner", "the session cookie did not survive")
        items = stack.api.call("GET", "/api/v1/memory?domain=personal")["items"]
        check(any(i["subject"] == "e2e marker" for i in items), "the data written before the update is gone")
        stack.wait_worker()
        if not self.worker_before:
            stack.configure_clis()
        if self.worker_before:
            stack.turn(self.conversation, "msg-NOVEMBER", "ANSWER-NOVEMBER", 240)
        else:
            fresh = stack.new_conversation("pi", "after update")
            stack.turn(fresh, "msg-NOVEMBER", "ANSWER-NOVEMBER", 240)
        kept = list(stack.dir.glob("compose.yaml.*.prev"))
        check(kept, "the previous compose files were not kept as *.prev")
        return schema


@case("update_between_releases", "update")
def update_between_releases(ctx):
    update = Update(ctx, "update")
    update.remember()
    migrates = update_migrates(update.schema, SCHEMA)
    dumps_before, attempt_before = update.dumps(), update.attempt_file()
    done = update.run()
    check(done.returncode == 0, f"update commands failed:\n{(done.stdout + done.stderr)[-3000:]}")
    schema = update.finished()
    dumps = update.dumps()
    if not migrates:
        # Нечего мигрировать — bootstrap не снимает дамп и не заводит попытку.
        update.check_candidate_images()
        check(dumps == dumps_before, f"an update without a migration changed the dumps: {dumps_before} -> {dumps}")
        attempt = update.attempt_file()
        check(attempt == attempt_before, f"attempt.json changed without a migration: {attempt_before} -> {attempt}")
        return {"migration": False, "from_schema": update.schema, "to_schema": schema,
                "previous_worker": update.worker_before}
    check(len(dumps) == 1 and re.fullmatch(rf"pre-{update.schema}-to-{schema}-\d{{8}}T\d{{6}}Z\.dump", dumps[0]),
          f"dumps in backups: {dumps}")
    update.verify_dump(dumps[0])
    attempt = update.attempt()
    check(attempt["dump"] == dumps[0] and attempt["from"] == str(update.schema), f"attempt.json: {attempt}")
    # Следующий bootstrap закрывает попытку по отметке успешного старта хаба.
    update.stack.compose("run", "--rm", "-T", "init", timeout=300)
    check(update.attempt()["state"] == "complete", f"attempt.json after a restart: {update.attempt()}")
    check(update.dumps() == dumps, "a second dump appeared")
    return {"migration": True, "from_schema": update.schema, "to_schema": schema, "dump": dumps[0],
            "previous_worker": update.worker_before}


@case("update_retry_after_failure", "update-retry")
def update_retry_after_failure(ctx):
    update = Update(ctx, "update-retry")
    stack = update.stack
    previous = schema_version(stack)
    if not update_migrates(previous, SCHEMA):
        raise NotApplicable(f"no migration to fail: the previous release and the candidate are both on schema {SCHEMA}")
    update.remember()
    # Дамп читает, а миграция не может писать: обновление обрывается после проверенного дампа.
    stack.sql("alter database canterlot set default_transaction_read_only = on")
    failures = []
    dumps = None
    for attempt_number in (1, 2):
        done = update.run()
        check(done.returncode != 0, f"update {attempt_number} succeeded despite the failing migration")
        init = stack.logs("init")
        lines = failure_lines(init)
        check(lines and "at migrations" in lines[-1], f"attempt {attempt_number}:\n{init[-2000:]}")
        failures.append(lines[-1].strip())
        found = update.dumps()
        check(len(found) == 1, f"attempt {attempt_number}: dumps {found}")
        check(dumps is None or found == dumps, f"the retry replaced the original dump: {dumps} -> {found}")
        dumps = found
        check(update.attempt()["state"] == "migrating", f"attempt.json: {update.attempt()}")
        applied = stack.scalar("select max(version) from _sqlx_migrations where success")
        check(int(applied) == update.schema, f"schema moved to {applied} by a failed update")
    check("backup_reused" in stack.logs("init"), "the retry did not say that it reuses the dump")
    update.verify_dump(dumps[0])
    stack.compose("exec", "-T", "-e", "PGOPTIONS=-c default_transaction_read_only=off", "postgres",
                  "psql", "-X", "-v", "ON_ERROR_STOP=1", "-U", "canterlot", "-d", "canterlot",
                  "-c", "alter database canterlot reset default_transaction_read_only")
    done = update.run()
    check(done.returncode == 0, f"the retry after the fix failed:\n{(done.stdout + done.stderr)[-3000:]}")
    schema = update.finished()
    check(update.dumps() == dumps, f"dumps after success: {update.dumps()}, originally {dumps}")
    return {"from_schema": update.schema, "to_schema": schema, "dump": dumps[0], "failures": failures}


# --- обновление кнопкой: два выпуска, локальный сервер и локальный реестр ---


def previous_has_updater(ctx):
    """Прежний выпуск умеет кнопку: у него есть образ и файл обновлялки."""
    data = json.loads(Path(ctx.previous).read_text())
    if data.get("_updater") is False:
        return False
    return bool((data.get("updater") or {}).get("id"))


def updater_stack(ctx, name):
    if ctx.previous is None:
        raise Skip("no previous release")
    if not previous_has_updater(ctx):
        raise Skip("the previous release has no updater: this is the first release with one")

    def start():
        stack = ctx.new_stack(name, ctx.previous, updater=True, dictation=False,
                              home=ctx.work / f"{name}-home", version=image_version(ctx.previous))
        stack.releases_fixture = Releases(ctx, stack, ctx.previous, ctx.images)
        stack.up(timeout=1800)
        stack.wait_hub()
        stack.sign_in()
        stack.wait_worker(900)

    return ctx.stack(name, start)


def ensure_session(stack):
    """Сеанс владельца переживает пересоздание хаба; если нет — вход по ссылке."""
    stack.wait_hub()
    try:
        stack.api.call("GET", "/api/v1/me")
    except (ApiError, OSError):
        stack.api = d.Api(stack.origin)
        stack.api.sign_in(stack.recovery_link())


def hub_release(stack):
    return stack.api.call("GET", "/api/v1/hub-release")


def wait_discovery(stack, version, timeout=300):
    def probe():
        view = hub_release(stack)
        latest = view.get("latest") or {}
        updater = view.get("updater") or {}
        if latest.get("version") == version and updater.get("available"):
            return view
        return None

    try:
        return wait_for(f"the hub to discover {version} and the updater", probe, timeout, 3)
    except Failure as error:
        try:
            view = hub_release(stack)
        except Exception as inner:  # noqa: BLE001 — отчёт важнее исключения пробы
            view = f"hub unavailable: {type(inner).__name__}: {inner}"
        raise Failure(f"{error}; hub release view: {view}")


def apply_hub(stack, version):
    # Подготовка обновлялки синхронная и укладывается в 100 с; клиент PWA ждёт дольше.
    status, data, headers = stack.api.raw("POST", "/api/v1/hub-release/apply",
                                          {"version": version}, timeout=180)
    body = None
    if data and headers.get_content_type() in ("application/json", "application/problem+json"):
        body = json.loads(data)
    if status >= 300:
        raise Failure(f"apply {version}: HTTP {status} {body if body is not None else data[:300]}")
    check(body and body.get("run_id"), f"apply {version} answered {body}")
    return body


def wait_run_hub(stack, timeout=1800):
    """Исход прогона глазами хаба: он сам опрашивает `/status` обновлялки."""

    def probe():
        view = hub_release(stack)
        run = (view.get("updater") or {}).get("run")
        return run if run and run.get("finished_at") else None

    return wait_for("the update outcome from the hub", probe, timeout, 3)


def wait_run_volume(stack, timeout=1800, after=None):
    """Исход из `/state/run.json`: он остаётся, даже когда хаб после сбоя не поднялся."""

    def probe():
        run = stack.updater_run()
        if run and run.get("finished_at") and run.get("id") != after:
            return run
        return None

    return wait_for("the update outcome in the updater state volume", probe, timeout, 3)


def dump_lines(stack, run):
    """Журнал helper для отчёта: он остаётся в томе после прогона."""
    return stack.updater_log(run["id"])


def check_prev(stack, version):
    for name in RELEASE_FILES:
        prev = stack.dir / f"{name}.{version}.prev"
        check(prev.is_file(), f"{prev.name} is missing after the update")
        check(header_version(prev) == version, f"{prev.name} is not the previous release {version}")


def check_override(stack):
    check((stack.dir / "compose.override.yaml").is_file(), "the owner override is gone")
    check(not list(stack.dir.glob("compose.override.yaml.*.prev")), "the owner override was backed up")
    mounts = stack.mounts("worker")
    home = str(stack.home / ".canterlot-e2e")
    relative = str(stack.dir / "owner-relative")
    check(mounts.get("/owner-home") == home,
          f"the ~ bind resolves to {mounts.get('/owner-home')}, the owner's home is {home}")
    check(mounts.get("/owner-relative") == relative,
          f"the relative bind resolves to {mounts.get('/owner-relative')}, the install dir is {relative}")


def seed_data(stack):
    stack.api.call("POST", "/api/v1/memory", {
        "level": "domain", "domain": "personal", "kind": "reference", "subject": "e2e update marker",
        "body": "written before the button update"})


def check_data(stack):
    items = stack.api.call("GET", "/api/v1/memory?domain=personal")["items"]
    check(any(item["subject"] == "e2e update marker" for item in items),
          "the data written before the update is gone")


def check_versions_after(stack, version, published):
    config = stack.api.call("GET", "/api/v1/config")
    check(config["version"] == version,
          f"the hub reports {config['version']} (hub image {stack.image_of('hub')}, "
          f"compose.yaml says {header_version(stack.dir / 'compose.yaml')}), expected {version}")
    for name in RELEASE_FILES:
        actual = header_version(stack.dir / name)
        check(actual == version, f"{name} says {actual}, expected {version}")
    for service in ("hub", "web", "worker", "updater"):
        actual = stack.image_of(service)
        check(actual == published[service]["id"],
              f"{service} runs {actual}, the release image is {published[service]['id']}")
    wait_for("the worker to report the new version",
             lambda: stack.machine().get("worker_version") == version, 300, 3)


def check_backup(stack, before_schema, after_schema):
    """Миграция между выпусками: дамп и запись попытки на месте, схема ушла вперёд.

    `attempt.json` называет версии схемы, а не выпуска.
    """
    if after_schema <= before_schema:
        return None
    dumps = stack.read_volume("backups", "cd /v && ls -1 | grep '^pre-' || true").split()
    check(len(dumps) == 1, f"backups holds {dumps}, expected one dump")
    attempt = json.loads(stack.read_volume("backups", "cat /v/attempt.json"))
    check(attempt["from"] == str(before_schema) and attempt["to"] == str(after_schema),
          f"attempt.json: {attempt}")
    check(attempt["dump"] == dumps[0], f"attempt.json names {attempt['dump']}, the dump is {dumps[0]}")
    return dumps[0]


@case("updater_between_releases", "updater")
def updater_between_releases(ctx):
    stack = updater_stack(ctx, "updater")
    releases = stack.releases_fixture
    seed_data(stack)
    schema_before = schema_version(stack)
    view = wait_discovery(stack, releases.v2)
    check(view["current"] == releases.v1, f"the hub reports {view['current']}, expected {releases.v1}")
    accepted = apply_hub(stack, releases.v2)
    check(accepted and accepted.get("run_id"), f"apply answered {accepted}")
    run = wait_run_hub(stack)
    check(run["state"] == "done" and run["outcome"] == "done",
          f"outcome {run['state']}/{run['outcome']} ({run.get('error_code')}): {dump_lines(stack, run)}")
    check(run["from"] == releases.v1 and run["target"] == releases.v2, f"run {run}")
    ensure_session(stack)
    check_data(stack)
    check_versions_after(stack, releases.v2, releases.asset_digests)
    check_prev(stack, releases.v1)
    check_override(stack)
    dump = check_backup(stack, schema_before, schema_version(stack))
    return {"from": releases.v1, "to": releases.v2, "run_id": run["id"], "dump": dump,
            "schema_before": schema_before, "schema_after": schema_version(stack)}


@case("updater_restores_on_init_failure", "updater-restore")
def updater_restores_on_init_failure(ctx):
    stack = updater_stack(ctx, "updater-restore")
    releases = stack.releases_fixture
    seed_data(stack)
    before_schema = schema_version(stack)
    releases.break_before_migrations()
    wait_discovery(stack, releases.v2)
    apply_hub(stack, releases.v2)
    run = wait_run_volume(stack)
    check(run["state"] == "restored" and run["outcome"] == "restored",
          f"outcome {run['state']}/{run['outcome']} ({run.get('error_code')}): {dump_lines(stack, run)}")
    check(run["error_code"] == "init_exit_3", f"error code {run['error_code']}")
    check(not run["sticky_no_restore"], "a pre-migration failure must not be sticky")
    check(header_version(stack.dir / "compose.yaml") == releases.v1, "the release files were not restored")
    check_prev(stack, releases.v1)
    home = stack.mounts("worker").get("/owner-home")
    check(home == str(stack.home / ".canterlot-e2e"),
          f"the owner's ~ bind was lost on restore: {home}")
    ensure_session(stack)
    config = stack.api.call("GET", "/api/v1/config")
    check(config["version"] == releases.v1, f"the restored stack runs {config['version']}")
    stack.wait_worker(600)
    check(stack.machine().get("worker_version") == releases.v1,
          f"the restored worker runs {stack.machine().get('worker_version')}")
    check_data(stack)
    check(schema_version(stack) == before_schema, "a failed pre-migration update touched the schema")
    steps = dump_lines(stack, run)
    check("restored (init_exit_3)" in steps, f"the helper log does not name the restore:\n{steps[-1500:]}")
    return {"run_id": run["id"], "error_code": run["error_code"], "steps": steps[-800:]}


@case("updater_no_restore_after_migrations", "updater-sticky")
def updater_no_restore_after_migrations(ctx):
    stack = updater_stack(ctx, "updater-sticky")
    releases = stack.releases_fixture
    seed_data(stack)
    before_schema = schema_version(stack)
    migrates = update_migrates(before_schema, SCHEMA)
    dumps_before, attempt_before = backup_dumps(stack), backup_attempt_file(stack)
    v3 = next_version(releases.v2)
    init_before = stack.inspect("init", "{{.Id}}")
    releases.break_after_migrations()
    wait_discovery(stack, releases.v2)
    apply_hub(stack, releases.v2)
    run = wait_run_volume(stack)
    check(run["state"] == "failed" and run["outcome"] == "failed",
          f"outcome {run['state']}/{run['outcome']}: {dump_lines(stack, run)}")
    check(run["error_code"] == "init_failed", f"error code {run['error_code']}")
    check(run["sticky_no_restore"], "a failure after migrations must be sticky")
    check(header_version(stack.dir / "compose.yaml") == releases.v2,
          "the failed release files were restored after the point of no return")

    # Код 1 сам по себе не отличает подстроенный отказ от настоящего: читаем журнал
    # именно нового контейнера init целиком и требуем метку успешного bootstrap.
    init_logs = fresh_init_logs(stack, init_before)
    check_bootstrap_proof(init_logs, "after the forced failure")

    after_schema = schema_version(stack)
    check_target_schema(migrates, before_schema, after_schema, SCHEMA, "after the forced failure")
    if migrates:
        dump = check_backup(stack, before_schema, after_schema)
        verify_dump(ctx, stack, dump, before_schema)
    else:
        check_no_backup_change(dumps_before, attempt_before, backup_dumps(stack), backup_attempt_file(stack),
                               "after the forced failure")

    # Владелец пробует вернуть прежние файлы вручную: установка уже не пара схеме, и
    # обновлялка обязана отказать следующей цели, пока не заработает упавшая.
    for name in RELEASE_FILES:
        shutil.copyfile(stack.dir / f"{name}.{releases.v1}.prev", stack.dir / name)
    check(header_version(stack.dir / "compose.yaml") == releases.v1, "the manual revert did not take")
    status, body = stack.updater_call("POST", "/apply", {
        "version": v3, "hub_version": releases.v1,
        "request_id": f"e2e-no-restore-{int(time.time())}"}, check_status=False)
    check(status == 409 and body.get("code") == "no_restore",
          f"apply {v3} after the sticky failure: HTTP {status} {body}")
    refusal = {"status": status, "body": body}

    # Починенная цель — та же версия: её повтор разрешён, исход липкий снимается успехом.
    releases.normal()
    old_id = run["id"]
    status, body = stack.updater_call("POST", "/apply", {
        "version": releases.v2, "hub_version": releases.v1,
        "request_id": f"e2e-fixed-{int(time.time())}"}, check_status=False)
    check(status == 202 and body.get("run_id"), f"the retry of the fixed target: HTTP {status} {body}")
    retry = wait_run_volume(stack, after=old_id)
    check(retry["state"] == "done" and retry["outcome"] == "done",
          f"the retry outcome {retry['state']}/{retry['outcome']}: {dump_lines(stack, retry)}")
    check(not retry["sticky_no_restore"], "a successful retry did not clear the no-restore flag")
    check(header_version(stack.dir / "compose.yaml") == releases.v2, "the retry did not install the target")
    schema = schema_version(stack)
    check_target_schema(migrates, before_schema, schema, SCHEMA, "after the retry")
    if migrates:
        retry_dump = check_backup(stack, before_schema, schema)
        check(retry_dump == dump, f"the retry replaced the original dump: {dump} -> {retry_dump}")
    else:
        check_no_backup_change(dumps_before, attempt_before, backup_dumps(stack), backup_attempt_file(stack),
                               "after the retry")
    ensure_session(stack)
    check_data(stack)
    check_versions_after(stack, releases.v2, releases.asset_digests)
    return {"refused": refusal,
            "run_id": retry["id"], "schema_before": before_schema, "schema_after": schema}


@case("updater_cross_version", "updater-cross")
def updater_cross_version(ctx):
    stack = updater_stack(ctx, "updater-cross")
    releases = stack.releases_fixture
    seed_data(stack)
    updater_before = stack.containers()["updater"]
    image_before = stack.image_of("updater")
    check(image_before == json.loads(ctx.previous.read_text())["updater"]["id"],
          f"the old serve is not the previous release image: {image_before}")

    # Заявку принимает старый serve прежнего выпуска; helper запускает уже новый образ.
    status, body = stack.updater_call("POST", "/apply", {
        "version": releases.v2, "hub_version": releases.v1,
        "request_id": f"e2e-cross-{int(time.time())}"}, check_status=False)
    check(status == 202 and body.get("run_id"), f"apply to the old serve: HTTP {status} {body}")
    def helper():
        rows = stack.helper_containers()
        return rows[0] if rows else None

    run_id = body["run_id"]
    observed_helper = wait_for("the new helper container", helper, 600, 2)
    run = wait_run_volume(stack)
    check(run["state"] == "done" and run["outcome"] == "done",
          f"outcome {run['state']}/{run['outcome']}: {dump_lines(stack, run)}")
    candidate = json.loads(releases.candidate_files.read_text())
    after = stack.containers()["updater"]
    image_after = stack.image_of("updater")
    check(after["ID"] != updater_before["ID"], "the updater container was not recreated by the helper")
    check(image_after == candidate["updater"]["id"],
          f"the new serve runs {image_after}, the release image is {candidate['updater']['id']}")
    check(observed_helper["image"] == candidate["updater"]["id"],
          f"the helper ran {observed_helper['image']}, the new release image is {candidate['updater']['id']}")
    ensure_session(stack)
    check_data(stack)
    check_versions_after(stack, releases.v2, releases.asset_digests)
    return {"run_id": run_id, "old_serve": image_before, "new_serve": image_after,
            "helper": observed_helper}


# --- прогон ---


def report_ok(cases, allowed_skips):
    """Прогон успешен, если каждый случай прошёл, неприменим или пропущен с разрешения."""
    return all(
        entry["status"] in ("passed", "not_applicable")
        or (entry["status"] == "skipped" and entry["name"] in allowed_skips)
        for entry in cases)


def save_logs(directory, name, ctx):
    stacks = [stack for stack in ctx.used if stack.dir.exists()]
    if not stacks:
        return None
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / f"{name}.log"
    with path.open("w") as out:
        for stack in stacks:
            out.write(f"===== {stack.project}\n")
            try:
                out.write(stack.compose("ps", "-a", check_status=False).stdout)
                out.write(d.redact(stack.compose(
                    "logs", "--no-color", "--timestamps", "--tail", "600", check_status=False, timeout=120).stdout))
            except Exception as error:
                out.write(f"logs unavailable: {error}\n")
    return str(path)


def run_case(ctx, name, logs):
    """Один случай: одинаково для последовательного и параллельного прогона."""
    function, _stack_name = CASES[name]
    case_started = time.monotonic()
    entry = {"name": name, "status": "failed"}
    ctx.used = []
    try:
        details = function(ctx)
        entry["status"] = "passed"
        if details:
            entry["details"] = details
    except Skip as skip:
        entry.update(status="skipped", reason=str(skip))
    except NotApplicable as reason:
        entry.update(status="not_applicable", reason=str(reason))
    except KeyboardInterrupt:
        entry["reason"] = "interrupted"
        raise CaseInterrupted(entry)
    except Exception as error:
        entry["reason"] = f"{type(error).__name__}: {error}"[:4000]
        if not isinstance(error, Failure):
            traceback.print_exc()
        path = save_logs(logs, name, ctx)
        if path:
            entry["log"] = path
    finally:
        entry["duration_seconds"] = round(time.monotonic() - case_started, 1)
    return entry


class CaseInterrupted(Exception):
    def __init__(self, entry):
        super().__init__(entry.get("reason", "interrupted"))
        self.entry = entry


def group_cases(selected):
    """Одна группа — один стенд; случаи внутри группы идут в порядке `--list`."""
    groups, by_name = [], {}
    for name in selected:
        stack = CASES[name][1]
        if stack not in by_name:
            by_name[stack] = {"group": stack, "cases": []}
            groups.append(by_name[stack])
        by_name[stack]["cases"].append(name)
    return groups


def aggregate_cases(selected, groups, results, errors):
    """Собрать отчёт в порядке `--list`; пропавший или лишний результат — провал.

    Ребёнок мог умереть между случаями. Его частичный файл принимается только по
    именам из группы, каждый случай — один раз; остальные получают отказ, а не
    «не запускался, значит всё хорошо».
    """
    entries = []
    for group in groups:
        result = results.get(group["group"]) or {}
        reported = result.get("cases") if isinstance(result, dict) else []
        if not isinstance(reported, list):
            reported = []
        counts, valid = {}, {}
        for item in reported:
            if not isinstance(item, dict) or not isinstance(item.get("name"), str):
                continue
            name = item["name"]
            counts[name] = counts.get(name, 0) + 1
            valid[name] = item
        for name in group["cases"]:
            count = counts.get(name, 0)
            if count == 1:
                entry = dict(valid[name])
                entry.setdefault("duration_seconds", 0)
            elif count > 1:
                entry = {"name": name, "status": "failed", "duration_seconds": 0,
                         "reason": "duplicate case entry from a worker"}
            else:
                reason = (errors.get(group["group"]) or result.get("error")
                          or "the case did not run: the worker reported no result")
                entry = {"name": name, "status": "failed", "duration_seconds": 0,
                         "reason": str(reason)[:4000]}
            entries.append(entry)
        foreign = sorted(name for name in counts if name not in group["cases"])
        if foreign:
            first = next((entry for entry in entries if entry["name"] in group["cases"]), None)
            if first is not None:
                first["unexpected_cases"] = foreign
    done = {entry["name"] for entry in entries}
    for name in selected:
        if name not in done:
            entries.append({"name": name, "status": "failed", "duration_seconds": 0,
                            "reason": "the case did not run: no worker result"})
    order = {name: index for index, name in enumerate(selected)}
    entries.sort(key=lambda entry: order[entry["name"]])
    return entries


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def shared_prepare(owner_file, data, images, previous):
    """Общие ресурсы один раз: образы, кэш npm и lock-файлы прежнего выпуска.

    Публичная проекция npm одна на все процессы: она только читается, а исходный
    кэш остаётся общим и не удаляется. Контейнер извлечения lock-файлов назван по
    базовому nonce и записан в заголовке владения до `docker create`.
    """
    parent = data["parent"]
    work = Path(parent["work"])
    check(not work.exists(), f"shared work directory already exists: {work}")
    work.mkdir(parents=True)
    os.chmod(work, 0o755)
    (work / ".ownership-nonce").write_text(f"{data['base_nonce']}\n")
    locks = [str(d.REPO / "cli/locks")]
    previous_locks = None
    if previous is not None:
        images_data = json.loads(Path(previous).read_text())
        image = (images_data.get("worker") or {}).get("id")
        check(image, f"no worker image id in {previous}")
        previous_locks = extract_cli_locks(
            image, work / "previous-cli", name=f"{data['base_nonce']}-previous")
        locks.append(str(previous_locks))
    if not d.image_present(TOOL_IMAGE):
        d.run(["docker", "pull", TOOL_IMAGE], timeout=1800)
    if not d.image_present(POSTGRES_IMAGE):
        done = d.run(["docker", "pull", POSTGRES_IMAGE], check_status=False, timeout=1800)
        check(done.returncode == 0,
              f"cannot pull {POSTGRES_IMAGE}: {(done.stderr or done.stdout)[-500:]}")
    public = work / "npm-registry"
    project_npm(locks, public)
    speech_ref, speech_reason = None, None
    ref = f"{SPEECH_REPO}:{d.DEFAULT_MODEL}"
    if d.image_present(ref) or d.run(["docker", "pull", ref], check_status=False, timeout=1800).returncode == 0:
        speech_ref = ref
    else:
        speech_reason = f"speech model image {ref} is not available"
    return {"npm_public": str(public),
            "previous_locks": str(previous_locks) if previous_locks else None,
            "speech_ref": speech_ref, "speech_reason": speech_reason}


def _worker_result(path, spec):
    """Прочитать результат только если это наш обычный файл с тем же nonce и token."""
    path = Path(path)
    try:
        meta = path.lstat()
    except OSError as error:
        return {"complete": False, "cases": [], "error": f"worker wrote no result: {error}"}
    if stat.S_ISLNK(meta.st_mode) or not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1:
        return {"complete": False, "cases": [], "error": "worker result is not a plain file"}
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError) as error:
        return {"complete": False, "cases": [], "error": f"worker wrote no result: {error}"}
    if not isinstance(data, dict):
        return {"complete": False, "cases": [], "error": "worker result is not an object"}
    expected = {"index": spec["index"], "nonce": spec["nonce"], "group": spec["group"],
                "token": spec["token"]}
    if any(data.get(key) != value for key, value in expected.items()):
        return {"complete": False, "cases": [],
                "error": "worker result does not belong to this run and worker"}
    data.setdefault("cases", [])
    data.setdefault("complete", False)
    return data


def _interrupt(signum, frame):
    raise KeyboardInterrupt


def _die_with_parent():
    """Linux: SIGTERM ребёнку, если родителя убили, чтобы он успел убрать свой стенд."""
    try:
        import ctypes

        libc = ctypes.CDLL(None, use_errno=True)
        if libc.prctl(1, signal.SIGTERM, 0, 0, 0) != 0:  # PR_SET_PDEATHSIG
            return
        if os.getppid() == 1:
            os.kill(os.getpid(), signal.SIGTERM)
    except (OSError, AttributeError):
        return


def run_group(spec):
    """Процесс одной группы: свой nonce, свои ресурсы, свой файл результата."""
    signal.signal(signal.SIGTERM, _interrupt)
    _die_with_parent()
    try:
        if not spec["start"].wait(60):
            print("compose-e2e: the parent did not release the worker", file=sys.stderr)
            return
    except KeyboardInterrupt:
        return
    result_path = Path(spec["result"])
    entries, error, complete = [], None, False
    ctx = None

    def write():
        own.atomic_write_json(result_path, {
            "index": spec["index"], "nonce": spec["nonce"], "group": spec["group"],
            "token": spec["token"], "pid": os.getpid(), "cases": entries,
            "complete": complete, "error": error,
        })

    try:
        write()
        ctx = Context(Path(spec["images"]), Path(spec["previous"]) if spec["previous"] else None,
                      shared=spec["shared"], nonce=spec["nonce"], work=Path(spec["work"]),
                      ports=spec["ports"], registry_port=spec["registry_port"],
                      subnets=spec["subnets"], declared_stacks=[spec["group"]],
                      ownership=own.Ownership(spec["ownership"]), worker_index=spec["index"])
        for index, name in enumerate(spec["cases"]):
            print(f"=== [{spec['group']}] {name}", flush=True)
            try:
                entry = run_case(ctx, name, Path(spec["logs"]))
            except CaseInterrupted as stop:
                entries.append(stop.entry)
                write()
                raise KeyboardInterrupt from None
            entries.append(entry)
            write()
            print(f"--- [{spec['group']}] {name}: {entry['status']} "
                  f"in {entry['duration_seconds']}s {entry.get('reason', '')[:1500]}", flush=True)
            stack_name = CASES[name][1]
            if not any(CASES[later][1] == stack_name for later in spec["cases"][index + 1:]):
                ctx.drop(stack_name)
        complete = True
    except KeyboardInterrupt:
        error = "interrupted"
    except BaseException as failure:  # noqa: BLE001 — исход процесса обязан попасть в отчёт
        error = f"{type(failure).__name__}: {failure}"[:2000]
        if not isinstance(failure, Failure):
            traceback.print_exc()
    finally:
        if ctx is not None:
            try:
                ctx.close()
            except BaseException as failure:  # noqa: BLE001 — уборку проверит родитель
                complete = False
                error = (f"{error}; " if error else "") + f"cleanup: {failure}"[:2000]
        try:
            write()
        except BaseException as failure:  # noqa: BLE001 — родитель увидит отсутствие файла
            print(f"compose-e2e: cannot write the worker result: {failure}", file=sys.stderr)


def _stop_children(running):
    """Связанная отмена: SIGTERM всем, короткая пауза, затем SIGKILL. Уборка — по владению."""
    if not running:
        return
    for process in running:
        if process.is_alive():
            process.terminate()
    deadline = time.monotonic() + CHILD_STOP_GRACE
    for process in running:
        process.join(timeout=max(0.0, deadline - time.monotonic()))
    for process in running:
        if process.is_alive():
            process.kill()
    for process in running:
        process.join(timeout=1.0)


def run_parallel(args, images, previous, selected, report_path, report, logs, started, write_report):
    """Ограниченный параллельный прогон по группам стендов."""
    lock = own.LifetimeLock(report_path.parent)
    try:
        if not lock.acquire():
            print(f"compose-e2e: {report_path.parent} is busy with another run or recovery",
                  file=sys.stderr)
            return 2
    except own.OwnershipError as error:
        print(f"compose-e2e: cannot lock the report directory: {error}", file=sys.stderr)
        return 2
    try:
        return _run_parallel_locked(args, images, previous, selected, report_path, report,
                                    logs, started, write_report)
    finally:
        lock.close()


def _run_parallel_locked(args, images, previous, selected, report_path, report, logs, started,
                         write_report):
    jobs = args.jobs
    owner_path = own.path_for(report_path)
    owner_file = own.Ownership(owner_path)
    if owner_file.exists():
        try:
            existing = owner_file.read()
        except own.OwnershipError as error:
            print(f"compose-e2e: cannot read {owner_path}: {error}", file=sys.stderr)
            return 2
        if existing.get("status") != "cleaned":
            print(f"compose-e2e: {owner_path} is from an unfinished run; "
                  f"verify with --report {report_path} --check-ownership or clean it with "
                  f"--report {report_path} --recover", file=sys.stderr)
            return 2
        active_workers = [item for item in own.active_processes(existing) if item != "parent"]
        if active_workers:
            print(f"compose-e2e: the previous ownership in {owner_path} still names active "
                  f"workers {active_workers}; refusing to start over it", file=sys.stderr)
            return 2
    groups = group_cases(selected)
    needed = WORKER_SUBNETS * len(groups)
    if needed > 30:
        print(f"compose-e2e: {len(groups)} groups need {needed} subnets, but the private pool "
              "has only 30; refuse before starting any worker", file=sys.stderr)
        return 2
    try:
        available = d.free_subnets(needed)
    except Exception as error:  # noqa: BLE001 — стенд ещё не создан, отказ безопасен
        print(f"compose-e2e: cannot allocate test subnets: {type(error).__name__}: {error}",
              file=sys.stderr)
        return 2
    if len(available) != needed:
        print(f"compose-e2e: {len(groups)} groups need {needed} free 172.30.2xx subnets, "
              f"only {len(available)} are free; refuse before starting any worker", file=sys.stderr)
        return 2
    updater_groups = [group for group in groups
                      if any(name in UPDATER_CASES for name in group["cases"])]
    version = None
    images_data = {}
    if updater_groups:
        try:
            version = image_version(images)
            images_data = json.loads(Path(images).read_text())
        except (Failure, OSError, ValueError) as error:
            print(f"compose-e2e: cannot prepare the image registry tags: {error}", file=sys.stderr)
            return 2
    tmpdir = Path(os.environ.get("TMPDIR") or "/tmp").resolve()
    base_nonce = secrets.token_hex(8)
    try:
        data = own.new_header(report=report_path, base_nonce=base_nonce, jobs=jobs,
                              images_sha256=sha256_file(images),
                              previous_images_sha256=sha256_file(previous) if previous else None,
                              tmpdir=tmpdir)
        owner_file.create(data, replace=True)
    except own.OwnershipError as error:
        print(f"compose-e2e: cannot create the ownership file: {error}", file=sys.stderr)
        return 2
    report.update({"jobs": jobs, "ownership": str(owner_path), "workers": [], "cleanup": None})
    results, errors, workers, result_paths = {}, {}, [], []
    running = {}
    context = multiprocessing.get_context("fork")
    shared = None
    pending = deque(groups)
    next_index = 0
    used_ports = set()
    interrupted = False
    try:
        shared = shared_prepare(owner_file, data, images, previous)
        while pending or running:
            while pending and len(running) < jobs:
                group = pending.popleft()
                index = next_index
                next_index += 1
                nonce = f"{base_nonce}{index:02d}"
                ports = own.allocate_ports(STACK_PORTS, exclude=used_ports)
                used_ports.update(ports)
                registry_port = own.allocate_ports(1, exclude=used_ports)[0]
                used_ports.add(registry_port)
                subnets = [f"{available.pop(0)}.0/24" for _ in range(WORKER_SUBNETS)]
                work = tmpdir / f"aio-test-e2e.{nonce}.work"
                token = secrets.token_hex(8)
                result_path = (report_path.parent
                               / f".{report_path.name}.{nonce}.worker-{index}.{token}.json")
                worker = own.new_worker(data, index=index, nonce=nonce, group=group["group"],
                                        work=work, ports=ports, registry_port=registry_port,
                                        subnets=subnets, result=result_path)
                worker["cases"] = list(group["cases"])
                resources = []
                if group in updater_groups:
                    resources.append(("registry", worker["registry"], None))
                    resources.append(("registry-volume", worker["registry_volume"], None))
                    for name, entry in sorted(images_data.items()):
                        if not isinstance(entry, dict) or not entry.get("id"):
                            continue
                        ref = (f"127.0.0.1:{registry_port}/canterlot-{name}:"
                               f"{version}-{nonce}")
                        resources.append(("tag", ref, entry["id"]))
                owner_file.add_worker(worker, resources)
                result_paths.append(result_path)
                start_event = context.Event()
                spec = {
                    "index": index, "nonce": nonce, "group": group["group"], "token": token,
                    "cases": list(group["cases"]), "images": str(images),
                    "previous": str(previous) if previous else None, "work": str(work),
                    "ports": ports, "registry_port": registry_port, "subnets": subnets,
                    "shared": shared, "ownership": str(owner_path), "logs": str(logs),
                    "result": str(result_path), "start": start_event,
                }
                process = context.Process(target=run_group, args=(spec,),
                                          name=f"compose-e2e-{group['group']}")
                process.start()
                running[process] = spec
                # PID записывается до того, как ребёнок получит разрешение создавать
                # ресурсы: --recover увидит живого ребёнка и откажет.
                owner_file.update(lambda current: own.set_worker_runtime(
                    current, index, process.pid, own.process_start(process.pid)))
                start_event.set()
                workers.append({"index": index, "group": group["group"], "nonce": nonce,
                                "pid": process.pid, "cases": list(group["cases"])})
            if not running:
                continue
            ready = multiprocessing.connection.wait([process.sentinel for process in running],
                                                    timeout=1.0)
            for sentinel in ready:
                process = next(item for item in running if item.sentinel == sentinel)
                spec = running.pop(process)
                process.join()
                result = _worker_result(spec["result"], spec)
                results[spec["group"]] = result
                if process.exitcode not in (0, None) or not result.get("complete"):
                    detail = result.get("error")
                    errors[spec["group"]] = (
                        f"worker exited with {process.exitcode}"
                        + (f": {detail}" if detail else ""))
                for worker in workers:
                    if worker["index"] == spec["index"]:
                        worker["complete"] = bool(result.get("complete"))
                        worker["duration_seconds"] = result.get("duration_seconds")
    except KeyboardInterrupt:
        interrupted = True
        print("compose-e2e: interrupted; stopping the workers", file=sys.stderr)
        _stop_children(running)
    except BaseException as error:  # noqa: BLE001 — итог должен быть записан
        interrupted = True
        errors["_run"] = f"{type(error).__name__}: {error}"[:2000]
        traceback.print_exc()
        _stop_children(running)
    finally:
        _stop_children(running)
        for process, spec in list(running.items()):
            process.join()
            result = _worker_result(spec["result"], spec)
            results[spec["group"]] = result
            if not result.get("complete"):
                errors.setdefault(spec["group"], result.get("error") or "worker did not finish")
            running.pop(process)
        for result_path in result_paths:
            try:
                result_path.unlink()
            except FileNotFoundError:
                pass
            except OSError as error:
                errors["result-file"] = f"cannot remove {result_path}: {error}"
        entries = aggregate_cases(selected, groups, results, errors)
        report["cases"] = entries
        report["workers"] = workers
        try:
            current = owner_file.read()
        except own.OwnershipError as error:
            current = None
            errors["ownership"] = f"cannot read the ownership file: {error}"
        if errors:
            report["errors"] = {key: str(value)[:2000] for key, value in errors.items()}
        if current is None:
            cleanup = {"ok": False, "errors": [errors.get("ownership", "no ownership file")],
                       "removed": {}, "remaining": {}}
        elif os.environ.get("E2E_KEEP") == "1":
            cleanup = {"ok": True, "retained": True, "errors": [], "removed": {},
                       "remaining": {}}
        else:
            try:
                cleanup = own.cleanup(current)
            except (own.OwnershipError, OSError) as error:
                cleanup = {"ok": False, "errors": [f"{type(error).__name__}: {error}"],
                           "removed": {}, "remaining": {}}
        report["cleanup"] = cleanup
        ok = report_ok(entries, args.allow_skip)
        if errors or not cleanup.get("ok") or interrupted:
            ok = False
        if any(entry.get("unexpected_cases") for entry in entries):
            ok = False
        report["ok"] = ok
        status = ("kept" if cleanup.get("retained") else
                  ("cleaned" if cleanup.get("ok") else "failed"))
        try:
            owner_file.set_status(status, cleanup=cleanup, ok=ok,
                                  finished_at=datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"))
        except (own.OwnershipError, OSError) as error:
            report["ok"] = False
            report.setdefault("errors", {})["ownership"] = f"cannot finish the ownership file: {error}"
        report.setdefault("duration_seconds", round(time.monotonic() - started, 1))
        write_report()
        print("\ncompose-e2e summary:", flush=True)
        for entry in entries:
            print(f"  {entry['status']:<14} {entry['duration_seconds']:>7.1f}s  {entry['name']}"
                  f"{'  (' + entry['reason'].splitlines()[0][:160] + ')' if entry.get('reason') else ''}")
        if not cleanup.get("ok"):
            print(f"compose-e2e: cleanup is incomplete: {'; '.join(cleanup.get('errors', []))[:1500]}")
        print(f"compose-e2e: {'OK' if report['ok'] else 'FAILED'} in "
              f"{report['duration_seconds']:.0f}s; report {report_path}", flush=True)
    return 0 if report["ok"] else 1


def _result_files(data):
    """Временные файлы результатов воркеров, записанные во владении."""
    return [Path(worker["result"]) for worker in data["workers"] if worker.get("result")]


def recover(args):
    """Явная проверка (`--check-ownership`) или уборка (`--recover`) только своих ресурсов."""
    report_path = args.report.resolve()
    lock = own.LifetimeLock(report_path.parent)
    try:
        if not lock.acquire():
            print(f"compose-e2e: {report_path.parent} is busy with a run or recovery",
                  file=sys.stderr)
            return 2
    except own.OwnershipError as error:
        print(f"compose-e2e: cannot lock the report directory: {error}", file=sys.stderr)
        return 2
    try:
        return _recover_locked(args, report_path)
    finally:
        lock.close()


def _recover_locked(args, report_path):
    path = own.path_for(report_path)
    if not path.is_file():
        print(f"compose-e2e: no ownership file {path}", file=sys.stderr)
        return 2
    owner_file = own.Ownership(path)
    try:
        data = owner_file.read()
        tmpdir = Path(os.environ.get("TMPDIR") or "/tmp").resolve()
        own.validate(data, tmpdir=tmpdir)
        if Path(data.get("report", "")).resolve() != report_path:
            raise own.OwnershipError(f"ownership file names another report: {data.get('report')!r}")
        active = own.active_processes(data)
        if data.get("status") == "cleaned":
            active = [item for item in active if item != "parent"]
        if active:
            print(f"compose-e2e: this run is still active ({active}); refusing to touch it",
                  file=sys.stderr)
            return 2
        if args.check_ownership:
            found = own.scan(data)
            stale = [item for item in _result_files(data) if item.exists()]
            if any(found.values()) or stale:
                print(f"compose-e2e: this run still owns resources in {path}:", file=sys.stderr)
                for kind, items in found.items():
                    for item in items:
                        print(f"  {kind}: {item}", file=sys.stderr)
                for item in stale:
                    print(f"  file: {item}", file=sys.stderr)
                return 1
            print(f"compose-e2e: no resources of this run remain ({path})")
            return 0
        result = own.cleanup(data)
        for item in _result_files(data):
            try:
                item.unlink()
            except FileNotFoundError:
                pass
            except OSError as error:
                result["ok"] = False
                result["errors"].append(f"worker result file {item}: {error}")
        owner_file.set_status("cleaned" if result["ok"] else "failed", cleanup=result)
        if not result["ok"]:
            print("compose-e2e: cleanup is incomplete:", file=sys.stderr)
            for error in result["errors"]:
                print(f"  {error}", file=sys.stderr)
            return 1
        print(f"compose-e2e: own resources are cleaned; verified empty ({path})")
        return 0
    except (own.OwnershipError, OSError, ValueError, KeyError) as error:
        print(f"compose-e2e: refusing recovery: {error}", file=sys.stderr)
        return 1



def parse_args(argv):
    parser = argparse.ArgumentParser(
        prog="scripts/compose-e2e/run.sh",
        description="End-to-end check of the compose distribution against a provider stub.")
    parser.add_argument("--images", type=Path, help="images.json of the release to check")
    parser.add_argument("--report", type=Path, help="where to write the JSON report")
    parser.add_argument("--case", action="append", default=[], metavar="NAME", help="run only this case (repeatable)")
    parser.add_argument("--previous-images", type=Path, help="images.json of the previous release")
    parser.add_argument("--allow-skip", action="append", default=[], metavar="NAME",
                        help="a skip of this case does not fail the run (repeatable)")
    parser.add_argument("--list", action="store_true", help="print the case names and exit")
    parser.add_argument("--jobs", type=int, default=1, metavar="N",
                        help="run stack groups in up to N processes (1..4, default 1)")
    parser.add_argument("--require-cleanup", action="store_true",
                        help="even with --jobs 1 keep the grouped ownership ledger and "
                             "require positive cleanup proof")
    parser.add_argument("--recover", action="store_true",
                        help="clean only the resources named by <report>.ownership.json")
    parser.add_argument("--check-ownership", action="store_true",
                        help="verify that the interrupted parallel run left no resources")
    args = parser.parse_args(argv)
    if args.list:
        return args
    if args.recover or args.check_ownership:
        if not args.report:
            parser.error("--report is required with --recover and --check-ownership")
        return args
    if not 1 <= args.jobs <= 4:
        parser.error("--jobs must be between 1 and 4")
    if not args.images or not args.report:
        parser.error("--images and --report are required")
    for path in (args.images, args.previous_images):
        if path and not path.is_file():
            parser.error(f"no file {path}")
    unknown = [name for name in args.case + args.allow_skip if name not in CASES]
    if unknown:
        parser.error(f"unknown case: {', '.join(unknown)}")
    return args


def main(argv):
    args = parse_args(argv)
    if args.list:
        print("\n".join(CASES))
        return 0
    if args.recover or args.check_ownership:
        return recover(args)
    for tool in ("docker", "jq"):
        if shutil.which(tool) is None:
            print(f"compose-e2e: {tool} is not installed", file=sys.stderr)
            return 2
    selected = [name for name in CASES if not args.case or name in args.case]
    images = args.images.resolve()
    previous = args.previous_images.resolve() if args.previous_images else None
    report_path = args.report.resolve()
    report_path.parent.mkdir(parents=True, exist_ok=True)
    logs = report_path.parent / f"{report_path.stem}-logs"
    report = {
        "started_at": datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "images": json.loads(images.read_text()),
        "previous_images": json.loads(previous.read_text()) if previous else None,
        "selected": selected,
        "allowed_skips": args.allow_skip,
        "ok": False,
        "cases": [],
    }
    started = time.monotonic()

    def write_report():
        report["duration_seconds"] = round(time.monotonic() - started, 1)
        temporary = report_path.with_name(report_path.name + ".tmp")
        temporary.write_text(json.dumps(report, indent=1, ensure_ascii=False) + "\n")
        temporary.replace(report_path)

    def interrupted(signum, frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, interrupted)
    if args.jobs > 1 or args.require_cleanup:
        # Явный --require-cleanup оставляет групповой путь и при одной задаче: отчёт
        # владения и положительная уборка обязательны, legacy-вызов без флага не меняется.
        return run_parallel(args, images, previous, selected, report_path, report, logs,
                            started, write_report)
    ctx = Context(images, previous)
    try:
        for index, name in enumerate(selected):
            function, stack_name = CASES[name]
            print(f"=== {name}", flush=True)
            try:
                entry = run_case(ctx, name, logs)
            except CaseInterrupted as stop:
                report["cases"].append(stop.entry)
                write_report()
                raise KeyboardInterrupt from None
            report["cases"].append(entry)
            write_report()
            print(f"--- {name}: {entry['status']} in {entry['duration_seconds']}s "
                  f"{entry.get('reason', '')[:1500]}", flush=True)
            if stack_name and not any(CASES[later][1] == stack_name for later in selected[index + 1 :]):
                ctx.drop(stack_name)
    finally:
        ctx.close()
        done = {entry["name"] for entry in report["cases"]}
        for name in selected:
            if name not in done:
                report["cases"].append({"name": name, "status": "failed", "reason": "not run", "duration_seconds": 0})
        report["ok"] = report_ok(report["cases"], args.allow_skip)
        write_report()
        print("\ncompose-e2e summary:")
        for entry in report["cases"]:
            print(f"  {entry['status']:<14} {entry['duration_seconds']:>7.1f}s  {entry['name']}"
                  f"{'  (' + entry['reason'].splitlines()[0][:160] + ')' if entry.get('reason') else ''}")
        print(f"compose-e2e: {'OK' if report['ok'] else 'FAILED'} in {report['duration_seconds']:.0f}s; "
              f"report {report_path}")
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
