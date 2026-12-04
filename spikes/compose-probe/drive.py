#!/usr/bin/env python3
"""Прототип пробы: ходит в API хаба через Caddy так же, как это делает PWA.

Только stdlib. Сеанс (cookie) лежит в /tmp/cprobe-session.json и живёт, пока жив стенд.
"""

import json
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path

BASE = "http://localhost:18480"
STATE = Path("/tmp/cprobe-session.json")
HERE = Path(__file__).resolve().parent
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
MODELS = {"claude_code": "sonnet", "codex": "gpt-5.5", "opencode": "fake/fake-1", "pi": "mock/m"}


def cookie():
    return json.loads(STATE.read_text())["cookie"] if STATE.exists() else ""


def call(method, path, body=None, raw=False):
    headers = {"origin": BASE, "x-canterlot-client": "1", "idempotency-key": uuid.uuid4().hex}
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["content-type"] = "application/json"
    if cookie():
        headers["cookie"] = cookie()
    request = urllib.request.Request(BASE + path, data=data, method=method, headers=headers)
    try:
        with OPENER.open(request, timeout=30) as reply:
            text, status, got = reply.read(), reply.status, reply.headers
    except urllib.error.HTTPError as error:
        text, status, got = error.read(), error.code, error.headers
    out = json.loads(text) if text and got.get_content_type() == "application/json" else None
    if raw:
        return status, out, got
    if status >= 300:
        raise RuntimeError(f"{method} {path}: {status} {out}")
    return out


def compose(*args):
    return subprocess.run(["docker", "compose", "-f", str(HERE / "compose.yaml"), *args],
                          check=True, capture_output=True, text=True).stdout


def login():
    link = compose("exec", "-T", "hub", "canterlot-hub", "auth", "recovery-link",
                   "--config", "/etc/canterlot/hub/hub.toml").strip()
    status, _, headers = call("POST", "/api/v1/auth/recovery", {"token": link.split("#", 1)[1]}, raw=True)
    jar = "; ".join(v.split(";", 1)[0] for v in headers.get_all("set-cookie") or [])
    STATE.write_text(json.dumps({"cookie": jar}))
    print("login", status, "cookies:", [c.split("=")[0] for c in jar.split("; ")])


def machine():
    return next(m for m in call("GET", "/api/v1/snapshot/machines")["data"]["items"] if m["name"] == "compose-worker")


def new(harness, mode=None, workdir="/workspace/repo", title=None, model=None, **extra):
    body = {"machine_id": machine()["id"], "harness": harness, "model": model or MODELS[harness],
            "effort": extra.pop("effort", "low"), "workdir": workdir, "title": title or harness, "start": True, **extra}
    if mode:
        body["permission_mode"] = mode
    return call("POST", "/api/v1/conversations", body)["conversation_id"]


def snapshot(conv):
    return call("GET", f"/api/v1/conversations/{conv}/snapshot")["data"]


def say(conv, text):
    return call("POST", f"/api/v1/conversations/{conv}/inputs", {"content": [{"type": "text", "text": text}]})


def history(conv):
    return call("GET", f"/api/v1/conversations/{conv}/history?limit=100")["items"]


def brief(item):
    if item["kind"] == "input":
        content = " ".join(c.get("text", "") for c in item.get("content") or [])
        return f"input[{item.get('state')}] {content[:90]}"
    if item["kind"] == "block":
        name = f" {item['tool_name']}" if item.get("tool_name") else ""
        reason = f" incomplete={item['incomplete_reason']}" if item.get("incomplete_reason") else ""
        return f"{item['block_kind']}{name}[{item['state']}{reason}] {' '.join(item['content'].split())[:260]}"
    return f"{item['kind']} {json.dumps({k: v for k, v in item.items() if k in ('state', 'request_kind', 'summary')}, ensure_ascii=False)[:200]}"


def state_of(conv):
    data = snapshot(conv)
    conversation = data.get("conversation") or {}
    return {k: conversation.get(k) for k in ("status", "state", "activity", "permission_mode") if k in conversation}


def settle(conv, timeout=90, quiet=3.0, after=0):
    """Ждать, пока за `after` старыми записями появится ответ и история перестанет меняться.

    Возвращается и на нерешённом запросе: дальше нужен ответ владельца.
    """
    deadline, last, since = time.time() + timeout, None, time.time()
    while time.time() < deadline:
        items = history(conv)
        mark = json.dumps(items, sort_keys=True)
        if mark != last:
            last, since = mark, time.time()
        new = items[after:]
        waiting = [i for i in new if i["kind"] == "request" and i.get("state") in ("pending", "open")]
        done = new and new[-1]["kind"] != "input" and not any(
            i["kind"] == "block" and i["state"] in ("streaming", "running", "open") for i in new)
        if (done or waiting) and time.time() - since > quiet:
            return items
        time.sleep(0.5)
    return history(conv)


def show(conv, last=8):
    for item in history(conv)[-last:]:
        print("   ", brief(item))


def turn(conv, text, timeout=90):
    before = len(history(conv))
    say(conv, text)
    items = settle(conv, timeout, after=before)
    for item in items[before:]:
        print("   ", brief(item))


if __name__ == "__main__":
    command, rest = sys.argv[1], sys.argv[2:]
    if command == "login":
        login()
    elif command == "machine":
        print(json.dumps(machine(), indent=1, ensure_ascii=False))
    elif command == "new":
        print(new(*rest))
    elif command == "turn":
        turn(rest[0], rest[1])
    elif command == "show":
        show(rest[0], int(rest[1]) if rest[1:] else 12)
    elif command == "snap":
        print(json.dumps(snapshot(rest[0]), indent=1, ensure_ascii=False))
    elif command == "api":
        status, out, _ = call(rest[0], rest[1], json.loads(rest[2]) if rest[2:] else None, raw=True)
        print(status, json.dumps(out, indent=1, ensure_ascii=False))
    else:
        raise SystemExit(f"unknown command {command}")
