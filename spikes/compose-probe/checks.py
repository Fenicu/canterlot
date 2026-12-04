#!/usr/bin/env python3
"""Прототип пробы: проверки из RESULT.md на поднятом стенде (`run.sh up`).

    checks.py [разделы…]   — startup turns mcp worktree interrupt perms features restart
Без аргументов идут все по порядку. Скрипт печатает доказательства, а не вердикты:
часть исходов — ожидаемые отказы.
"""

import json
import sys
import time

import drive as d

CLIS = ("claude_code", "codex", "opencode", "pi")
EXTRA = {"claude_code": {"model": "sonnet[1m]"}, "pi": {"effort": "off"}}
convs = {}


def head(text):
    print(f"\n=== {text}", flush=True)


def activity(conv):
    return d.snapshot(conv)["detail"]["activity"]


def wait_state(conv, *states, tries=120):
    for _ in range(tries):
        state = activity(conv)["state"]
        if state in states:
            break
        time.sleep(0.5)
    return state


def wait_machine():
    for _ in range(120):
        try:
            if d.machine()["availability"] == "available":
                return
        except Exception:
            pass
        time.sleep(1)
    raise RuntimeError("worker is not available")


def sh(command, service="worker"):
    return d.compose("exec", "-T", service, "sh", "-c", command).strip()


def procs(prefix):
    """Процессы контейнера воркера, чья командная строка начинается с prefix."""
    return sh(f'for p in /proc/[0-9]*; do c=$(tr "\\0" " " <$p/cmdline 2>/dev/null); '
              f'case "$c" in "{prefix}"*) echo "${{p#/proc/}} $c";; esac; done; true')


def new(key, harness=None, **kw):
    harness = harness or key
    convs[key] = d.new(harness, title=key, **{**EXTRA.get(harness, {}), **kw})
    return convs[key]


def call(tool, args):
    return f"CALL[{tool}]{json.dumps(args)}ENDCALL"


def say(conv, text, wait=80, width=220):
    """Один ход; печатает новые записи истории и возвращает их."""
    before = len(d.history(conv))
    d.say(conv, text)
    new_items = d.settle(conv, wait, quiet=5, after=before)[before:]
    for item in new_items:
        print("    ", d.brief(item)[:width])
    return new_items


def startup():
    head("1. старт и карточка машины")
    wait_machine()
    for _ in range(45):  # первый замер метрик приходит через metrics_interval (30 с)
        card = d.machine()
        if card["metrics"]:
            break
        time.sleep(1)
    metrics = card["metrics"] or {}
    print("  ", card["availability"], card["worker_version"], card["os"], "containment", card["containment"])
    print("   card cpu_cores", metrics.get("cpu_cores"), "mem_total", metrics.get("mem_total_bytes"),
          "disk_total", [x["total_bytes"] for x in metrics.get("disks", [])])
    print("   cgroup memory.max / cpu.max:", sh("cat /sys/fs/cgroup/memory.max /sys/fs/cgroup/cpu.max").split("\n"))
    for h in card["harnesses"]:
        print("  ", h["id"], h["installed_version"], [m["id"] for m in h["models"]][:4], "|", h["update_command"])


def turns():
    head("2. ход каждого CLI")
    for h in CLIS:
        print("  --", h)
        say(new(h), "msg-BRAVO")


def mcp():
    head("5. MCP canterlot: вызов canterlot_limits")
    for h in CLIS:
        print("  --", h)
        conv = new("mcp_" + h, h)
        if h == "claude_code":  # инструменты MCP отложены за ToolSearch
            say(conv, "msg-ECHO " + call("ToolSearch", {"query": "select:mcp__canterlot__canterlot_limits,mcp__canterlot__session_spawn"}))
            say(conv, "msg-GOLF " + call(".*canterlot_limits", {}))
        elif h == "codex":
            say(conv, "msg-ECHO " + call("tool_search", {"query": "canterlot limits"}))
            say(conv, "msg-GOLF " + call("!mcp__canterlot|canterlot_limits", {}))
        else:
            say(conv, "msg-GOLF " + call(".*canterlot_limits", {}))


def worktree():
    head("3. изолированная сессия: session_spawn, коммит, приём")
    parent = convs.get("mcp_claude_code")
    if not parent:
        parent = new("mcp_claude_code", "claude_code")
        say(parent, "msg-ECHO " + call("ToolSearch", {"query": "select:mcp__canterlot__session_spawn"}))
    say(parent, "msg-JULIETT " + call(".*session_spawn", {
        "harness": "claude_code", "model": "haiku", "brief": "msg-KILO", "isolated": True,
        "title": "isolated child", "subscribe": False}))
    items = d.call("GET", "/api/v1/conversations?limit=50")["items"]
    child = next(c["id"] for c in items if c["title"] == "isolated child")
    detail = d.snapshot(child)["detail"]
    print("   worktree", detail["worktree"])
    wait_state(child, "idle")
    say(child, "msg-LIMA " + call("Bash", {"command": "pwd; echo x > isolated.txt; git add isolated.txt; "
        "git -c user.name=p -c user.email=p@example.invalid commit -qm isolated; git log --oneline"}))
    d.call("POST", f"/api/v1/conversations/{child}/accept", {"force": False})
    for _ in range(60):
        detail = d.snapshot(child)["detail"]
        if (detail["worktree"] or {}).get("state") == "removed":
            break
        time.sleep(1)
    print("   after accept:", detail["accepted"], detail["worktree"]["state"])
    print("   git:", sh("cd /workspace/repo; git worktree list; git branch").split("\n"))


def interrupt():
    head("4. прерывание команды, остановка и возобновление")
    tools = {"claude_code": ("Bash", {"command": "tail -f /dev/null"}, "tail -f"),
             "codex": ("exec_command", {"cmd": "sleep 62", "yield_time_ms": 30000}, "sleep 62"),
             "opencode": ("shell", {"command": "sleep 63"}, "sleep 63"),
             "pi": ("bash", {"command": "sleep 64"}, "sleep 64")}
    for h, (tool, args, mark) in tools.items():
        conv = convs.get(h) or new(h)
        print("  --", h)
        before = len(d.history(conv))
        d.say(conv, "msg-MIKE " + call(tool, args))
        for _ in range(60):
            if procs(mark):
                break
            time.sleep(0.5)
        print("     running:", bool(procs(mark)))
        d.call("POST", f"/api/v1/conversations/{conv}/interrupt")
        wait_state(conv, "idle", "failed")
        time.sleep(3)
        print("     after interrupt:", activity(conv)["state"], "| leftover:", procs(mark) or "none")
        for item in d.history(conv)[before + 1:]:
            print("       ", d.brief(item)[:110])
        d.call("POST", f"/api/v1/conversations/{conv}/stop", {"force": False})
        print("     stop ->", wait_state(conv, "stopped", "failed"), "| leftover:", procs(mark) or "none")
        d.call("POST", f"/api/v1/conversations/{conv}/resume", {"continue_queue": True})
        print("     resume ->", wait_state(conv, "idle", "failed"))
        say(conv, "msg-OSCAR", wait=45)
        count = sh("python3 -c \"import json; r=[l for l in open('/tmp/requests.jsonl') if 'msg-OSCAR' in l]; "
                   "print(bool(r) and 'msg-MIKE' in r[-1])\"", service="stub")
        print("     provider history keeps earlier input:", count)


def perm(key, harness, mode, tool, args, behavior="allow"):
    print("  --", key)
    conv = convs.get(key) or new(key, harness, mode=mode)
    items = say(conv, "msg-TANGO " + call(tool, args), width=300)
    for request in [i for i in items if i["kind"] == "request" and i["state"] == "open"]:
        d.call("POST", f"/api/v1/conversations/{conv}/requests/{request['id']}/decision",
               {"kind": "permission", "behavior": behavior})
        time.sleep(8)
        print("     decided:", behavior)


def perms():
    head("6. режимы ask и read_only")
    write = lambda name: {"cmd": f"echo x > /workspace/repo/{name} && echo WROTE"}
    perm("codex_ro_default", "codex", "read_only", "exec_command", {"cmd": "cat /workspace/repo/README"})
    perm("codex_ask", "codex", "ask", "exec_command", write("codex-ask.txt"))
    perm("claude_ask", "claude_code", "ask", "Bash", {"command": "echo x > /workspace/repo/claude-ask.txt && echo WROTE"})
    perm("claude_ro", "claude_code", "read_only", "Bash", {"command": "echo x > /workspace/repo/claude-ro.txt"}, "deny")
    print("   files:", sh("ls /workspace/repo").split())
    print("  == worker with compose.sandbox.yaml")
    d.compose("-f", str(d.HERE / "compose.sandbox.yaml"), "up", "-d", "worker")
    wait_machine()
    time.sleep(3)
    perm("codex_ro_relaxed", "codex", "read_only", "exec_command", {"cmd": "cat /workspace/repo/README"})
    say(convs["codex_ro_relaxed"], "msg-TANGO " + call("exec_command", write("codex-ro.txt")), width=300)
    print("   files:", sh("ls /workspace/repo").split())
    d.compose("up", "-d", "worker")
    wait_machine()


def features():
    head("7. аренды, задача на месте, отцепившийся процесс")
    print(sh("canterlot-worker lease run --kind build --label probe -- canterlot-worker lease status"))
    conv = new("features", "opencode")
    say(conv, "msg-UNIFORM " + call("canterlot_job_run", {
        "title": "short", "shell": "echo job-ran; id -u; canterlot-worker lease status",
        "workdir": "/workspace/repo", "lease": "build", "wait_seconds": 30}), width=400)
    say(conv, "msg-VICTOR " + call("shell", {"command":
        "env | grep -E '^(CANTERLOT_|TMPDIR)'; canterlot-worker lease run --kind build -- echo leased-from-session; "
        "setsid nohup tail -f /dev/null >/dev/null 2>&1 & sleep 1; echo started-detached"}), width=600)
    print("   detached before stop:", procs("tail -f") or "none")
    d.call("POST", f"/api/v1/conversations/{conv}/stop", {"force": False})
    wait_state(conv, "stopped", "failed")
    time.sleep(5)
    print("   detached after stop:", procs("tail -f") or "none")


def restart():
    head("7/8. перезапуск воркера посреди задачи, затем down и up")
    conv = new("long job", "opencode")
    say(conv, "msg-WHISKEY " + call("canterlot_job_run", {
        "title": "long", "shell": "sleep 100", "workdir": "/workspace/repo", "wait_seconds": 0}))
    victim = convs.get("claude_code") or new("claude_code")
    if "claude_code" not in convs or not d.history(victim):
        say(victim, "msg-BRAVO")
    jobs = lambda: [(j["title"], j["state"], j["exit_code"]) for j in d.call("GET", "/api/v1/jobs?limit=2")["items"]]
    print("   jobs:", jobs())
    d.compose("restart", "worker")
    wait_machine()
    time.sleep(5)
    print("   after restart:", jobs(), "|", activity(victim).get("evidence"))
    d.compose("down")
    d.compose("up", "-d")
    wait_machine()
    print("   after down/up: cookie still valid, session:", activity(victim)["state"],
          d.snapshot(victim)["detail"]["queue"]["pause_reasons"])
    d.call("POST", f"/api/v1/conversations/{victim}/resume", {"continue_queue": True})
    print("   resume ->", wait_state(victim, "idle"))
    say(victim, "msg-NOVEMBER")


def refused():
    head("8. исходящие попытки, отклонённые заглушкой; размеры")
    lines = [l for l in d.compose("logs", "--no-log-prefix", "stub").splitlines() if '"refused"' in l]
    for line in sorted(set(lines)):
        print("  ", lines.count(line), line)
    print("   HOME:", sh("du -sh /home/canterlot | cut -f1"))


if __name__ == "__main__":
    d.login()
    wanted = sys.argv[1:] or ["startup", "turns", "mcp", "worktree", "interrupt", "perms", "features", "restart", "refused"]
    for name in wanted:
        try:
            globals()[name]()
        except Exception as error:  # проба продолжается: отказ раздела — тоже результат
            print(f"  SECTION {name} FAILED: {type(error).__name__}: {error}")
