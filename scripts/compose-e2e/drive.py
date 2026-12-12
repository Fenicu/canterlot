"""Стенды и клиенты сквозной проверки compose-установки (checks.py). Только stdlib.

Стенд — это каталог с compose-файлами выпуска (scripts/compose/render.sh), `.env` и
каталогом проектов, плюс override compose.test.yaml. API хаба вызывается через Caddy
так же, как это делает PWA.
"""

import array
import base64
import http.client
import ipaddress
import json
import os
import re
import secrets
import shutil
import socket
import stat
import struct
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import uuid
import wave
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
DEFAULT_MODEL = "gigaam-ml2-int8"
# OpenCode: в каталог compose-воркера попадают только модели opencode-go (его worker.toml не
# задаёт [opencode] providers), поэтому заглушка встаёт на место этого провайдера.
MODELS = {"claude_code": "sonnet[1m]", "codex": "gpt-5.5", "opencode": "opencode-go/fake-1", "pi": "mock/m"}
EFFORTS = {"pi": "off"}
HARNESS_OF = {"claude": "claude_code", "codex": "codex", "opencode": "opencode", "pi": "pi"}
SIGNIN_PREFIX = "canterlot: sign-in link: "
RECOVERY_COMMAND = (
    "docker compose exec hub canterlot-hub auth recovery-link --config /etc/canterlot/hub/hub.toml"
)
STUB = "http://stub:8090"


class Failure(AssertionError):
    pass


def check(condition, message):
    if not condition:
        raise Failure(message)


def wait_for(what, probe, timeout, interval=1.0):
    """Ждать, пока `probe` вернёт истину; исключения пробы — «ещё нет»."""
    deadline = time.monotonic() + timeout
    last = None
    while True:
        try:
            value = probe()
            if value:
                return value
        except (OSError, subprocess.CalledProcessError, ApiError, KeyError, StopIteration, ValueError) as error:
            last = error
        if time.monotonic() > deadline:
            detail = f"; last error: {type(last).__name__}: {last}" if last else ""
            raise Failure(f"timed out after {timeout}s waiting for {what}{detail}")
        time.sleep(interval)


def clean_env():
    """Окружение для docker compose: настройки берутся только из `.env` стенда."""
    return {
        key: value
        for key, value in os.environ.items()
        if not key.startswith(("CANTERLOT_", "COMPOSE_", "E2E_", "npm_config_"))
    }


def run(args, *, check_status=True, timeout=900, input=None, cwd=None, env=None):
    done = subprocess.run(
        args, cwd=cwd, env=env or clean_env(), input=input, capture_output=True, text=True,
        timeout=timeout, errors="replace",
    )
    if check_status and done.returncode != 0:
        raise Failure(
            f"{' '.join(str(a) for a in args[:8])}… exited {done.returncode}:\n"
            f"{(done.stdout + done.stderr)[-3000:]}"
        )
    return done


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def free_subnets(count):
    """Свободные /24 из 172.30.200.0–172.30.229.0: с сетями docker и друг с другом не пересекаются."""
    ids = run(["docker", "network", "ls", "-q"]).stdout.split()
    taken = []
    if ids:
        done = run(["docker", "network", "inspect", *ids], check_status=False)
        for network in json.loads(done.stdout or "[]"):
            for config in (network.get("IPAM") or {}).get("Config") or []:
                if config.get("Subnet"):
                    taken.append(ipaddress.ip_network(config["Subnet"], strict=False))
    found = []
    for third in secrets.SystemRandom().sample(range(200, 230), 30):
        net = ipaddress.ip_network(f"172.30.{third}.0/24")
        if not any(net.version == other.version and net.overlaps(other) for other in taken):
            found.append(f"172.30.{third}")
        if len(found) == count:
            return found
    raise Failure("no free 172.30.2xx.0/24 subnets for the test stack")


def image_present(ref):
    return run(["docker", "image", "inspect", ref], check_status=False).returncode == 0


class ApiError(Exception):
    def __init__(self, method, path, status, body):
        super().__init__(f"{method} {path}: {status} {body}")
        self.status = status
        self.body = body

    @property
    def code(self):
        error = (self.body or {}).get("error") if isinstance(self.body, dict) else None
        return error.get("code") if isinstance(error, dict) else error


class Api:
    def __init__(self, origin):
        self.origin = origin
        self.cookie = ""

    def raw(self, method, path, body=None, headers=None, timeout=60):
        all_headers = {
            "origin": self.origin,
            "x-canterlot-client": "1",
            "idempotency-key": uuid.uuid4().hex,
            **(headers or {}),
        }
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            all_headers["content-type"] = "application/json"
        if self.cookie:
            all_headers["cookie"] = self.cookie
        request = urllib.request.Request(self.origin + path, data=data, method=method, headers=all_headers)
        try:
            with OPENER.open(request, timeout=timeout) as reply:
                return reply.status, reply.read(), reply.headers
        except urllib.error.HTTPError as error:
            return error.code, error.read(), error.headers
        except http.client.HTTPException as error:
            raise OSError(f"{method} {path}: {type(error).__name__}") from error

    def call(self, method, path, body=None):
        status, data, headers = self.raw(method, path, body)
        out = None
        if data and headers.get_content_type() in ("application/json", "application/problem+json"):
            out = json.loads(data)
        if status >= 300:
            raise ApiError(method, path, status, out if out is not None else data[:300])
        return out

    def sign_in(self, link):
        check("#" in link, f"sign-in link has no token: {link.split('#')[0]}")
        status, data, headers = self.raw("POST", "/api/v1/auth/recovery", {"token": link.split("#", 1)[1]})
        if status == 200:
            self.cookie = "; ".join(v.split(";", 1)[0] for v in headers.get_all("set-cookie") or [])
        return status


# Файлы выпуска, которые helper заменяет при обновлении и сохраняет им режим. 0644 —
# как в настоящей установке: иначе новый updater не прочтёт их после замены.
UPDATER_RELEASE_FILES = (
    "compose.yaml",
    "compose.grpc.yaml",
    "compose.sandbox.yaml",
    "compose.updater.yaml",
)
# Остальные сгенерированные входы: их helper не заменяет, доступ даётся ACL.
UPDATER_INPUTS = (
    *UPDATER_RELEASE_FILES,
    "compose.override.yaml",
    "e2e.test.yaml",
    "e2e.updater.yaml",
    "e2e.nospeech.yaml",
)
# `updater serve` работает от 0:980, а его проверка `docker compose config` — от 0:0:
# обоим нужен fsuid 0. Права даются ACL на этот uid, а не режимом «остальных».
UPDATER_UID = 0


def _setfacl(path, *, permissions):
    done = subprocess.run(
        ["setfacl", "-m", f"u:{UPDATER_UID}:{permissions}", str(path)],
        capture_output=True, text=True, env=clean_env())
    if done.returncode != 0:
        raise Failure(f"setfacl {path}: {(done.stderr or done.stdout).strip()}")


def make_install_inputs_readable(directory, inputs=UPDATER_INPUTS):
    """Даёт updater'у доступ к перечисленным входам установки, не трогая остальное.

    Updater работает с `cap_drop: ALL`, то есть без DAC_OVERRIDE, и читает файлы как
    «остальные»: под `umask 077` его собственный каталог установки недоступен. Каталог
    получает traverse, файлы выпуска — 0644 (как в настоящей установке; helper при
    замене сохраняет режим, поэтому новый updater прочтёт их и после обновления), а
    остальные входы — чтение через ACL для uid 0. `.env` остаётся 0600: его читает
    только тот же uid, не группа и не «остальные». Ссылки, hardlink'и и посторонние
    записи отвергаются до любых изменений: ACL меняет inode, а не чужую цель.
    """
    root = Path(directory)
    meta = root.lstat()
    if stat.S_ISLNK(meta.st_mode) or not stat.S_ISDIR(meta.st_mode):
        raise Failure(f"install directory is not a plain directory: {root}")
    for name in (".env", *inputs):
        if name in ("", ".", "..") or Path(name).name != name:
            raise Failure(f"unexpected install input name: {name!r}")
        path = root / name
        meta = path.lstat()
        if stat.S_ISLNK(meta.st_mode) or not stat.S_ISREG(meta.st_mode):
            raise Failure(f"install input is not a regular file: {path}")
        if meta.st_nlink != 1:
            raise Failure(f"install input is a hardlink: {path}")
    _setfacl(root, permissions="rx")
    for name in inputs:
        path = root / name
        if name in UPDATER_RELEASE_FILES:
            os.chmod(path, 0o644)
        else:
            _setfacl(path, permissions="r")
    env = root / ".env"
    # Приватность не зависит от umask вызывающей оболочки. ACL ставится после chmod:
    # chmod сбрасывает mask и обнулил бы выданное чтение.
    os.chmod(env, 0o600)
    _setfacl(env, permissions="r")


class Stack:
    """Один compose-проект: файлы выпуска, `.env`, каталог проектов и сеанс владельца."""

    def __init__(self, ctx, name, images, *, dictation=None, extra_env=None, updater=False, home=None,
                 version=None):
        self.ctx = ctx
        self.name = name
        self.project = f"aio-test-e2e-{ctx.run_id}-{name}"
        self.root = ctx.work / name
        self.dir = self.root / "stack"
        self.projects = self.root / "projects"
        self.images = images
        self.version = version
        self.dictation = ctx.speech_ref is not None if dictation is None else dictation
        self.extra_env = extra_env or {}
        # Случаи обновления кнопкой: файлы выпуска, override обновления и его сервер
        # живут в каталоге установки, иначе обновлялка откажет `install_not_mounted`.
        self.updater = updater
        self.releases = self.root / "releases"
        # Домашний каталог «владельца»: `~` в его override раскрывается от него, а не
        # от домашнего каталога машины, куда тест не должен писать.
        self.home = home
        # Параллельный режим выдаёт порты и подсети заранее: два процесса не должны
        # выбрать один и тот же свободный на вид порт или пересечься сетями.
        self.port = ctx.allocate_port() if hasattr(ctx, "allocate_port") else free_port()
        self.https_port = ctx.allocate_port() if hasattr(ctx, "allocate_port") else free_port()
        self.grpc_port = ctx.allocate_port() if hasattr(ctx, "allocate_port") else free_port()
        if hasattr(ctx, "allocate_subnets"):
            self.upstream, self.core = ctx.allocate_subnets(2)
        else:
            self.upstream, self.core = free_subnets(2)
        self.origin = f"http://localhost:{self.port}"
        self.api = Api(self.origin)
        self.uid = ctx.uid
        self.gid = ctx.gid
        self.init_link = None
        self.init_line = None
        self.signed_in_with_init_link = None

    # --- файлы ---

    def prepare(self):
        self.root.mkdir(parents=True)
        self.projects.mkdir()
        os.chmod(self.projects, 0o755)
        if self.home:
            self.home.mkdir(parents=True, exist_ok=True)
            os.chmod(self.home, 0o755)
            (self.home / ".canterlot-e2e").mkdir(exist_ok=True)
            (self.home / ".canterlot-e2e" / "owner.txt").write_text("owner home\n")
        self.ctx.render(self.images, self.dir, self.version)
        if self.updater:
            shutil.copyfile(HERE / "compose.test.yaml", self.dir / "e2e.test.yaml")
            shutil.copyfile(HERE / "compose.updater-test.yaml", self.dir / "e2e.updater.yaml")
            # Владелец правит override сам; обновление его не трогает и `~` не ломает.
            (self.dir / "compose.override.yaml").write_text(
                "services:\n"
                "  worker:\n"
                "    volumes:\n"
                "      - ~/.canterlot-e2e:/owner-home\n"
                "      - ./owner-relative:/owner-relative\n"
            )
            (self.dir / "owner-relative").mkdir(exist_ok=True)
            (self.dir / "owner-relative" / "owner.txt").write_text("install dir\n")
        self.write_env()
        if self.updater:
            # Обновлялка читает файлы установки без DAC_OVERRIDE: umask 077 оболочки
            # оставил бы compose.yaml и .env недоступными, и версия была бы неизвестна.
            make_install_inputs_readable(self.dir)

    def write_env(self):
        if self.updater:
            names = ["compose.yaml", "compose.grpc.yaml", "compose.sandbox.yaml", "compose.updater.yaml",
                     "compose.override.yaml", "e2e.test.yaml", "e2e.updater.yaml"]
            # Диктовка в проверке обновления не нужна: службы речи не поднимаются и их
            # образ с модели не тянется ни установкой, ни обновлением.
            path = self.dir / "e2e.nospeech.yaml"
            path.write_text(
                "services:\n"
                "  speech-model:\n    profiles: [e2e-no-speech]\n"
                "  speech:\n    profiles: [e2e-no-speech]\n"
            )
            names.append(path.name)
            files = [str(self.dir / name) for name in names]
        else:
            files = [str(self.dir / "compose.yaml"), str(HERE / "compose.test.yaml")]
            if self.ctx.speech_ref is None:
                # Без образа модели службы речи не запускаются: speech-model скачать нечего.
                override = self.root / "compose.nospeech.yaml"
                override.write_text(
                    "services:\n"
                    "  speech-model:\n    profiles: [e2e-no-speech]\n"
                    "  speech:\n    profiles: [e2e-no-speech]\n"
                )
                files.append(str(override))
        values = {
            "COMPOSE_PROJECT_NAME": self.project,
            "COMPOSE_FILE": ":".join(files),
            "CANTERLOT_ORIGIN": self.origin,
            "CANTERLOT_HTTP_BIND": f"127.0.0.1:{self.port}",
            "CANTERLOT_HTTPS_BIND": f"127.0.0.1:{self.https_port}",
            "CANTERLOT_GRPC_BIND": f"127.0.0.1:{self.grpc_port}",
            "CANTERLOT_UPSTREAM_NET": self.upstream,
            "CANTERLOT_CORE_SUBNET": f"{self.core}.0/24",
            "CANTERLOT_PROJECTS": str(self.projects),
            "CANTERLOT_UID": str(self.uid),
            "CANTERLOT_GID": str(self.gid),
            "CANTERLOT_DICTATION": "on" if self.dictation else "off",
            "E2E_SCRIPTS": str(self.ctx.scripts_dir()),
            "E2E_NPM_PUBLIC": str(self.ctx.npm_registry),
            "E2E_NPM_REGISTRY": "http://npm:4873/",
            **self.extra_env,
        }
        if self.updater:
            values["E2E_RELEASES"] = str(self.releases)
            values["CANTERLOT_RELEASE_BASE"] = "http://release:8081"
        (self.dir / ".env").write_text("".join(f"{key}={value}\n" for key, value in values.items()))

    # --- compose ---

    def compose(self, *args, **kwargs):
        started = time.monotonic()
        env = kwargs.pop("env", None) or clean_env()
        if self.home:
            # `~` в override владельца и CANTERLOT_HOST_HOME обновлялки — от этого HOME.
            env = {**env, "HOME": str(self.home)}
        try:
            return run(["docker", "compose", "--project-directory", str(self.dir), *args],
                       cwd=self.dir, env=env, **kwargs)
        finally:
            if os.environ.get("E2E_TRACE") == "1":
                print(f"compose {self.name} {' '.join(args)[:80]}: {time.monotonic() - started:.1f}s", flush=True)

    def up(self, *services, **kwargs):
        return self.compose("up", "-d", *services, **kwargs)

    def down(self, volumes=False):
        args = ["down", "--remove-orphans", "--timeout", "60"]
        if volumes:
            args.append("-v")
        return self.compose(*args)

    def logs(self, *services):
        done = self.compose("logs", "--no-color", "--no-log-prefix", *services, check_status=False)
        return done.stdout + done.stderr

    def exec(self, service, script, *, input=None, user=None, check_status=True, timeout=300):
        args = ["exec", "-T"]
        if user:
            args += ["--user", user]
        return self.compose(*args, service, "sh", "-c", script, input=input,
                            check_status=check_status, timeout=timeout)

    def sh(self, script, service="worker", **kwargs):
        return self.exec(service, script, **kwargs).stdout.strip()

    def containers(self):
        """{сервис: запись `compose ps -a`}."""
        text = self.compose("ps", "-a", "--format", "json").stdout.strip()
        if not text:
            return {}
        rows = json.loads(text) if text.startswith("[") else [json.loads(line) for line in text.splitlines()]
        return {row["Service"]: row for row in rows}

    def inspect(self, service, template):
        container = self.containers()[service]["ID"]
        return run(["docker", "inspect", "--format", template, container]).stdout.strip()

    def sql(self, query):
        done = self.compose(
            "exec", "-T", "postgres", "psql", "-X", "-v", "ON_ERROR_STOP=1", "-U", "canterlot",
            "-d", "canterlot", "-At", "-F", "|", "-c", query,
        )
        return [line.split("|") for line in done.stdout.splitlines() if line]

    def scalar(self, query):
        rows = self.sql(query)
        return rows[0][0] if rows else None

    def volume(self, name):
        return f"{self.project}_{name}"

    def read_volume(self, volume, script):
        """Прочитать том одноразовым контейнером с образом заглушки, только на чтение."""
        return run(
            ["docker", "run", "--rm", "--network", "none", "--user", "0:0",
             "--name", f"{self.project}-peek", "-v", f"{self.volume(volume)}:/v:ro",
             self.ctx.tool_image, "sh", "-c", script]
        ).stdout.strip()

    def chown_projects(self, uid, gid):
        run(["docker", "run", "--rm", "--network", "none", "--user", "0:0",
             "--name", f"{self.project}-chown", "-v", f"{self.projects}:/p",
             self.ctx.tool_image, "chown", "-R", f"{uid}:{gid}", "/p"])

    def image_of(self, service):
        return self.inspect(service, "{{.Image}}")

    def mounts(self, service):
        """Точки монтирования работающего контейнера: {куда: откуда}."""
        raw = self.inspect(service, "{{json .Mounts}}")
        return {mount["Destination"]: mount["Source"] for mount in json.loads(raw)}

    # --- обновление кнопкой ---

    def updater_run(self):
        """Запись прогона `/state/run.json`; None — прогона ещё не было."""
        text = self.read_volume("updater-state", "if [ -f /v/run.json ]; then cat /v/run.json; fi")
        return json.loads(text) if text else None

    def updater_log(self, run_id):
        return self.read_volume(
            "updater-state", f"cat /v/runs/{run_id}.log 2>/dev/null || true")

    def updater_call(self, method, path, body=None, check_status=True):
        """Запрос в сокет обновлялки так же, как его делает хаб (одноразовым контейнером)."""
        args = [
            "docker", "run", "--rm", "--network", "none", "--user", "0:0",
            "--name", f"{self.project}-updater-call",
            "-v", f"{self.volume('updater-run')}:/run/updater",
            "-v", f"{HERE}:/e2e:ro",
            self.ctx.tool_image, "python3", "-B", "/e2e/updater-client.py",
            "--method", method, "--path", path,
        ]
        if body is not None:
            args += ["--body", json.dumps(body)]
        done = run(args, check_status=False)
        if done.returncode != 0:
            raise Failure(f"updater socket {method} {path} failed: {(done.stderr or done.stdout)[-1500:]}")
        answer = json.loads(done.stdout)
        status, parsed = answer["status"], answer["body"]
        if check_status and status >= 300:
            raise Failure(f"updater socket {method} {path}: HTTP {status} {parsed}")
        return status, parsed

    def helper_containers(self):
        """Контейнеры-helper этого проекта: по метке, а не по имени."""
        label = "io.github.fenicu.canterlot.update-project"
        text = run(["docker", "ps", "-a", "--format", "{{json .}}",
                    "--filter", f"label={label}={self.project}"]).stdout
        rows = [json.loads(line) for line in text.splitlines() if line]
        out = []
        for row in rows:
            image = run(["docker", "inspect", "--format", "{{.Image}} {{.Config.Image}}",
                         row["ID"]]).stdout.split()
            out.append({"id": row["ID"], "image": image[0] if image else "",
                        "config_image": image[1] if len(image) > 1 else "",
                        "status": row["Status"]})
        return out

    # --- вход и готовность ---

    def wait_hub(self, timeout=240):
        wait_for("hub healthy behind Caddy", lambda: self.api.raw("GET", "/readyz", timeout=5)[0] == 200, timeout)

    def read_init_link(self):
        lines = [line for line in self.logs("init").splitlines() if line.startswith(SIGNIN_PREFIX)]
        check(lines, "init printed no sign-in link line")
        self.init_line = lines[-1]
        self.init_link = self.init_line[len(SIGNIN_PREFIX):].split(" ", 1)[0]
        return lines

    def recovery_link(self):
        """Новая ссылка той самой командой, которую печатает init."""
        done = self.compose(*RECOVERY_COMMAND.split()[2:3], "-T", *RECOVERY_COMMAND.split()[3:])
        return done.stdout.strip().splitlines()[-1]

    def sign_in(self):
        status = self.api.sign_in(self.recovery_link())
        check(status == 200, f"sign-in with a fresh recovery link: HTTP {status}")

    def machines(self):
        return self.api.call("GET", "/api/v1/snapshot/machines")["data"]["items"]

    def machine(self):
        return next(m for m in self.machines() if m["name"] == "compose")

    def harness(self, harness):
        return next(h for h in self.machine()["harnesses"] if h["id"] == harness)

    def wait_worker(self, timeout=900):
        """Воркер подключён: первый запуск ставит CLI из локального реестра."""
        def available():
            if self.containers().get("worker", {}).get("State") == "exited":
                raise Failure("worker container exited:\n" + self.logs("worker")[-2000:])
            return self.machine()["availability"] == "available"

        wait_for("the compose worker to become available", available, timeout, 2)

    def installed_versions(self):
        return {h["id"]: h.get("installed_version") for h in self.machine()["harnesses"]}

    def configure_clis(self):
        """Направить четыре CLI на заглушку и войти в Codex выдуманным ключом.

        Всё пишется командами `docker compose exec worker …`, как это делает владелец:
        входы лежат в томе worker-home.
        """
        self.exec("worker", "sh -s", input=CLI_CONFIG.replace("@STUB@", STUB))
        self.exec("worker", "codex login --with-api-key", input="sk-e2e-dummy\n")
        self.exec(
            "worker",
            "set -e; [ -d /workspace/repo/.git ] && exit 0; git init -q -b main /workspace/repo; "
            "cd /workspace/repo; echo e2e > README; git add README; "
            "git -c user.name=e2e -c user.email=e2e@example.invalid commit -qm init",
        )
        # Каталог моделей воркер читает при старте.
        self.compose("restart", "worker", timeout=300)
        self.wait_worker(300)
        wait_for(
            "model catalogs of all four CLIs",
            lambda: all(
                MODELS[h] in [m["id"] for m in self.harness(h)["models"]]
                for h in ("opencode", "pi", "codex")
            ),
            180, 3,
        )

    # --- разговоры ---

    def new_conversation(self, harness, title, **extra):
        body = {
            "machine_id": self.machine()["id"], "harness": harness, "model": extra.pop("model", MODELS[harness]),
            "effort": EFFORTS.get(harness, "low"), "workdir": "/workspace/repo", "title": title,
            "start": True, **extra,
        }
        return self.api.call("POST", "/api/v1/conversations", body)["conversation_id"]

    def say(self, conversation, text):
        return self.api.call("POST", f"/api/v1/conversations/{conversation}/inputs",
                             {"content": [{"type": "text", "text": text}]})

    def history(self, conversation):
        return self.api.call("GET", f"/api/v1/conversations/{conversation}/history?limit=100")["items"]

    def detail(self, conversation):
        return self.api.call("GET", f"/api/v1/conversations/{conversation}/snapshot")["data"]["detail"]

    def state(self, conversation):
        return self.detail(conversation)["activity"]["state"]

    def blocks(self, conversation):
        return "\n".join(i.get("content") or "" for i in self.history(conversation) if i["kind"] == "block")

    def brief(self, conversation, last=8):
        out = []
        for item in self.history(conversation)[-last:]:
            if item["kind"] == "block":
                out.append(f"{item['block_kind']} {item.get('tool_name') or ''} [{item['state']}] "
                           f"{' '.join((item.get('content') or '').split())[:200]}")
            elif item["kind"] == "input":
                text = " ".join(c.get("text", "") for c in item.get("content") or [])
                out.append(f"input [{item.get('state')}] {text[:100]}")
            else:
                out.append(f"{item['kind']} {item.get('state')}")
        return "\n".join(out)

    def wait_state(self, conversation, *states, timeout=180):
        def reached():
            state = self.state(conversation)
            return state if state in states else None

        try:
            return wait_for(f"session state {'/'.join(states)}", reached, timeout)
        except Failure as error:
            raise Failure(f"{error}; activity {self.detail(conversation)['activity']}\n{self.brief(conversation)}")

    def expect(self, conversation, text, timeout=180):
        """Дождаться в истории блока с `text` и конца хода."""
        try:
            wait_for(f"{text!r} in the session", lambda: text in self.blocks(conversation), timeout)
        except Failure as error:
            raise Failure(f"{error}; activity {self.detail(conversation)['activity']}\n{self.brief(conversation)}")
        self.wait_state(conversation, "idle", timeout=timeout)

    def turn(self, conversation, text, expected, timeout=180):
        self.say(conversation, text)
        self.expect(conversation, expected, timeout)

    # --- диктовка ---

    def dictate(self, pcm, timeout=240):
        """Надиктовать PCM s16le 16 кГц через WebSocket в темпе речи, как PWA."""
        sock = websocket(self.port, "/api/v1/dictation", self.origin, self.api.cookie)
        states, texts, final, error = [], [], None, None
        try:
            ws_send(sock, 1, json.dumps({"type": "start", "sample_rate": 16000, "format": "s16le",
                                         "client": "e2e"}).encode())
            chunk = 3200  # 100 мс
            offset, started, finished = 0, time.monotonic(), False
            deadline = started + timeout
            buffer = bytearray()
            while time.monotonic() < deadline:
                now = time.monotonic()
                if offset < len(pcm) and now - started >= offset / 32000:
                    ws_send(sock, 2, pcm[offset : offset + chunk])
                    offset += chunk
                elif offset >= len(pcm) and not finished:
                    ws_send(sock, 1, b'{"type":"finish"}')
                    finished = True
                frame = ws_read(sock, buffer, 0.02)
                if frame is None:
                    continue
                opcode, data = frame
                if opcode == 9:
                    ws_send(sock, 10, data)
                    continue
                if opcode == 8:
                    break
                if opcode != 1:
                    continue
                message = json.loads(data)
                if message["type"] == "state":
                    states.append(message.get("state"))
                elif message["type"] == "text":
                    texts.append((message["committed"] + message["tentative"]).strip())
                elif message["type"] == "final":
                    final = message
                    break
                elif message["type"] == "error":
                    error = message.get("code")
                    break
        finally:
            sock.close()
        return {"states": states, "texts": texts, "final": final, "error": error}


CLI_CONFIG = """set -eu
mkdir -p "$HOME/.claude" "$HOME/.codex" "$HOME/.config/opencode" "$HOME/.pi/agent"
cat >"$HOME/.claude/settings.json" <<EOF
{"env": {"ANTHROPIC_BASE_URL": "@STUB@", "ANTHROPIC_API_KEY": "sk-ant-e2e-dummy"}}
EOF
cat >"$HOME/.codex/config.toml" <<EOF
model = "gpt-5.5"
model_provider = "mock"

[model_providers.mock]
name = "mock"
base_url = "@STUB@/v1"
requires_openai_auth = true
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
EOF
model='{"name": "fake-1", "limit": {"context": 200000, "output": 8192}, "capabilities": {"tools": true}}'
settings='{"baseURL": "@STUB@/v1", "apiKey": "dummy"}'
cat >"$HOME/.config/opencode/opencode.json" <<EOF
{"update": "disable", "share": "disabled",
 "providers": {
  "opencode-go": {"package": "@ai-sdk/openai-compatible", "settings": $settings, "models": {"fake-1": $model}},
  "fake": {"name": "Fake", "package": "@ai-sdk/openai-compatible", "settings": $settings, "models": {"fake-1": $model}}},
 "model": "opencode-go/fake-1"}
EOF
cat >"$HOME/.pi/agent/models.json" <<EOF
{"providers": {"mock": {"name": "Mock", "baseUrl": "@STUB@/v1", "api": "openai-completions",
  "apiKey": "dummy", "models": [{"id": "m", "name": "m", "reasoning": false, "input": ["text"],
  "contextWindow": 32000, "maxTokens": 1000}]}}}
EOF
cat >"$HOME/.pi/agent/settings.json" <<EOF
{"defaultProvider": "mock", "defaultModel": "m", "defaultThinkingLevel": "off"}
EOF
"""


# --- WebSocket клиента (RFC 6455), только то, что нужно диктовке ---


def websocket(port, path, origin, cookie):
    sock = socket.create_connection(("127.0.0.1", port), timeout=30)
    key = base64.b64encode(secrets.token_bytes(16)).decode()
    request = (
        f"GET {path} HTTP/1.1\r\nHost: localhost:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nOrigin: {origin}\r\nCookie: {cookie}\r\n\r\n"
    )
    sock.sendall(request.encode())
    head = b""
    while b"\r\n\r\n" not in head:
        part = sock.recv(1)
        if not part:
            raise Failure(f"websocket handshake closed: {head[:200]!r}")
        head += part
    check(head.startswith(b"HTTP/1.1 101"), f"websocket upgrade refused: {head.splitlines()[0]!r}")
    return sock


def ws_send(sock, opcode, payload):
    mask = secrets.token_bytes(4)
    length = len(payload)
    header = bytearray([0x80 | opcode])
    if length < 126:
        header.append(0x80 | length)
    elif length < 65536:
        header.append(0x80 | 126)
        header += struct.pack(">H", length)
    else:
        header.append(0x80 | 127)
        header += struct.pack(">Q", length)
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
    sock.settimeout(30)
    sock.sendall(bytes(header) + mask + masked)


def ws_read(sock, buffer, wait):
    """Один кадр сервера (он их не маскирует и не дробит) или None, если пока нет."""
    while True:
        if len(buffer) >= 2:
            length, offset = buffer[1] & 0x7F, 2
            if length == 126 and len(buffer) >= 4:
                length, offset = struct.unpack(">H", buffer[2:4])[0], 4
            elif length == 127 and len(buffer) >= 10:
                length, offset = struct.unpack(">Q", buffer[2:10])[0], 10
            elif length >= 126:
                length = None
            if length is not None and len(buffer) >= offset + length:
                opcode = buffer[0] & 0x0F
                data = bytes(buffer[offset : offset + length])
                del buffer[: offset + length]
                return opcode, data
        sock.settimeout(wait)
        try:
            part = sock.recv(65536)
        except TimeoutError:
            return None
        if not part:
            return 8, b""
        buffer.extend(part)


def synthesize_speech(text):
    """Короткая синтетическая русская фраза PCM s16le 16 кГц (espeak-ng), без файлов в репозитории."""
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "speech.wav"
        run(["espeak-ng", "-v", "ru", "-s", "130", "-w", str(path), text])
        with wave.open(str(path), "rb") as source:
            rate, frames = source.getframerate(), source.readframes(source.getnframes())
            check(source.getnchannels() == 1 and source.getsampwidth() == 2, "unexpected espeak-ng output")
    samples = array.array("h", frames)
    count = int(len(samples) * 16000 / rate)
    out = array.array("h", bytes(2 * count))
    for index in range(count):
        position = index * rate / 16000
        left = int(position)
        right = min(left + 1, len(samples) - 1)
        out[index] = int(samples[left] + (samples[right] - samples[left]) * (position - left))
    # Полсекунды тишины в конце, чтобы последнее слово не обрезалось.
    out.extend([0] * 8000)
    return out.tobytes()


def have_espeak():
    return shutil.which("espeak-ng") is not None


def redact(text):
    """Токены ссылок входа не попадают в сохраняемые журналы."""
    return re.sub(r"(#)[A-Za-z0-9_\-]{16,}", r"\1<redacted>", text)
