#!/usr/bin/env python3
"""Сквозная проверка compose-установки: случаи, прогон и отчёт (запуск — run.sh).

Каждый случай получает свежий или общий стенд (drive.Stack) и утверждает исход; пропуск
никогда не засчитывается как успех, а «неприменимо» (not_applicable) — случаю нечего
проверять на этой паре выпусков — провалом не считается. Стенд гасится после последнего случая, которому он
нужен. `E2E_KEEP=1` оставляет стенды и рабочий каталог для разбора.
"""

import argparse
import datetime
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path

import drive as d
from drive import ApiError, Failure, check, wait_for

NPM_CACHE = Path(os.environ.get("E2E_NPM_CACHE") or "/tmp/aio-test-npm-cache")
SPEECH_REPO = os.environ.get("CANTERLOT_E2E_SPEECH_MODEL_REPO") or "ghcr.io/fenicu/canterlot-speech-model"
DICTATION_TEXT = "Привет. Это проверка диктовки. Сегодня хорошая погода, и мы проверяем распознавание речи."
TOOL_IMAGE = re.search(r"image: (python:\S+)", (d.HERE / "compose.test.yaml").read_text()).group(1)
PINS = {
    d.HARNESS_OF[cli["name"]]: cli["version"]
    for cli in json.loads((d.REPO / "cli/cli-manifest.json").read_text())["clis"]
}
SCHEMA = max(
    int(path.name.split("_", 1)[0]) for path in (d.REPO / "crates/canterlot-hub/migrations").glob("*.sql")
)


class Skip(Exception):
    pass


class NotApplicable(Exception):
    """Проверять нечего: этой паре выпусков случай не нужен. Успеху прогона не мешает."""


class Context:
    def __init__(self, images, previous):
        self.images = images
        self.previous = previous
        self.run_id = str(os.getpid())
        self.work = Path(tempfile.mkdtemp(prefix="aio-test-e2e.", dir=os.environ.get("TMPDIR") or "/tmp"))
        os.chmod(self.work, 0o755)
        self.uid = os.getuid() or 1000
        self.gid = os.getgid() or 1000
        self.npm_cache = NPM_CACHE
        self.tool_image = TOOL_IMAGE
        self.stacks = {}
        self.broken = {}
        self.used = []
        self.speech_ref = None
        self.speech_reason = None
        self._prepared = False

    def prepare(self):
        """Реестр npm и образ модели — один раз перед первым стендом."""
        if self._prepared:
            return
        subprocess.run([str(d.HERE / "npm-cache.sh"), "--cache", str(self.npm_cache)], check=True)
        ref = f"{SPEECH_REPO}:{d.DEFAULT_MODEL}"
        if d.image_present(ref) or d.run(["docker", "pull", ref], check_status=False, timeout=1800).returncode == 0:
            self.speech_ref = ref
        else:
            self.speech_reason = f"speech model image {ref} is not available"
        self._prepared = True

    def render(self, images, out):
        d.run([str(d.REPO / "scripts/compose/render.sh"), "--images", str(images), "--out", str(out),
               "--speech-model-repo", SPEECH_REPO])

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
            print(f"compose-e2e: cleanup of {stack.project} failed: {error}", file=sys.stderr)

    def close(self):
        for name in list(self.stacks):
            self.drop(name)
        if os.environ.get("E2E_KEEP") == "1":
            print(f"compose-e2e: stacks and files are kept in {self.work}")
        else:
            shutil.rmtree(self.work, ignore_errors=True)


# --- общий стенд ---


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
    logs = stack.logs("worker")
    for name in d.HARNESS_OF:
        check(f"{name} is not installed; restart the worker to retry" in logs, f"no retry hint for {name}")
    shown = {h["id"]: h.get("installed_version") for h in stack.machine()["harnesses"]}
    missing = {h["id"]: h.get("error") for h in stack.machine().get("missing_harnesses", [])}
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
        return self.stack.read_volume("backups", "cd /v && ls -1 | grep '^pre-' || true").split()

    def attempt(self):
        return json.loads(self.stack.read_volume("backups", "cat /v/attempt.json"))

    def attempt_file(self):
        """attempt.json как есть; None — файла нет."""
        text = self.stack.read_volume("backups", "if [ -e /v/attempt.json ]; then echo =; cat /v/attempt.json; fi")
        return text or None

    def check_candidate_images(self):
        """Без миграции схема не отличает кандидата от прежнего выпуска: отличают образы."""
        images = json.loads(Path(self.ctx.images).read_text())
        for service in ("hub", "web") + (("worker",) if self.worker_before else ()):
            running = self.stack.inspect(service, "{{.Image}}")
            check(running == images[service]["id"],
                  f"{service} runs {running} after the update, the candidate image is {images[service]['id']}")

    def verify_dump(self, name):
        """Дамп читается целиком и снят со схемы прежнего выпуска."""
        image = json.loads(Path(self.ctx.images).read_text())["hub"]["id"]
        done = d.run(["docker", "run", "--rm", "--network", "none", "--user", "0:0",
                      "--name", f"{self.stack.project}-restore", "-v", f"{self.stack.volume('backups')}:/b:ro",
                      image, "sh", "-c",
                      f"pg_restore --list /b/{name} >/dev/null && pg_restore -f /dev/null /b/{name} && "
                      f"pg_restore --data-only -t _sqlx_migrations -f - /b/{name}"]).stdout
        versions = [int(line.split("\t")[0]) for line in done.splitlines() if re.match(r"^\d+\t", line)]
        check(versions and max(versions) == self.schema,
              f"dump {name} holds schema {max(versions, default=None)}, expected {self.schema}")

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
    args = parser.parse_args(argv)
    if args.list:
        return args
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
    ctx = Context(images, previous)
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
    try:
        for index, name in enumerate(selected):
            function, stack_name = CASES[name]
            print(f"=== {name}", flush=True)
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
                raise
            except Exception as error:
                entry["reason"] = f"{type(error).__name__}: {error}"[:4000]
                if not isinstance(error, Failure):
                    traceback.print_exc()
                path = save_logs(logs, name, ctx)
                if path:
                    entry["log"] = path
            finally:
                entry["duration_seconds"] = round(time.monotonic() - case_started, 1)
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
