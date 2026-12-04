"""Разрез разговора OpenCode на сообщении N. `opencode serve --stdio` как у адаптера canterlot."""

import base64
import itertools
import json
import shutil
import sqlite3
import subprocess
import threading
import time
import urllib.error
import urllib.request
import uuid

from common import Bench, command_id

OPENCODE = shutil.which("opencode") or "/usr/bin/opencode"
MODEL, OTHER_MODEL = "fake-1", "fake-2"
DONE = ("session.execution.succeeded", "session.execution.failed", "session.execution.interrupted")

bench = Bench("opencode")
CONFIG = json.dumps({
    "update": "disable", "share": "disabled", "snapshots": False, "experimental": {"todo": True},
    "providers": {"fake": {
        "name": "Fake", "package": "@ai-sdk/openai-compatible",
        "settings": {"baseURL": f"{bench.mock.url}/v1", "apiKey": "dummy"},
        "models": {
            name: {"name": name, "limit": {"context": 200000, "output": 8192}, "capabilities": {"tools": True}}
            for name in (MODEL, OTHER_MODEL)
        },
    }},
    "model": f"fake/{MODEL}",
})
ENV = {"OPENCODE_PASSWORD": "probe", "OPENCODE_DISABLE_AUTOUPDATE": "1", "OPENCODE_CONFIG_CONTENT": CONFIG}
AUTH = "Basic " + base64.b64encode(b"opencode:probe").decode()
DIRECT = urllib.request.build_opener(urllib.request.ProxyHandler({}))
counter = itertools.count(100)


def message_id(n):
    """Как у адаптера: `msg_<command_id без дефисов>`."""
    return "msg_" + command_id(n).replace("-", "")


def next_id():
    return message_id(next(counter))


def command_id_of(mid):
    return mid.removeprefix("msg_")


class Server:
    def __init__(self, label):
        self.label = label
        bench.write("spawn", {"label": label, "argv": ["opencode", "serve", "--stdio", "--port", "0"]})
        self.p = subprocess.Popen(
            [OPENCODE, "serve", "--stdio", "--port", "0"], cwd=bench.work, env=bench.env(**ENV),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, start_new_session=True,
        )
        bench.procs.append(self)
        self.url = json.loads(self.p.stdout.readline())["url"]
        self.events = []
        self.cond = threading.Condition()
        stream = DIRECT.open(urllib.request.Request(self.url + "/api/event", headers={"authorization": AUTH}), timeout=600)
        threading.Thread(target=self.listen, args=(stream,), daemon=True).start()

    def listen(self, stream):
        try:
            for line in stream:
                if line.startswith(b"data:"):
                    with self.cond:
                        self.events.append(json.loads(line[5:]))
                        self.cond.notify_all()
        except Exception:
            pass

    def call(self, method, path, body=None, record=True):
        """(статус, тело). Отказ — не исключение: он тоже ответ пробы."""
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(
            self.url + path, data=data, method=method,
            headers={"authorization": AUTH, "content-type": "application/json"},
        )
        try:
            with DIRECT.open(request, timeout=40) as reply:
                status, raw = reply.status, reply.read()
        except urllib.error.HTTPError as error:
            status, raw = error.code, error.read()
        out = json.loads(raw) if raw else None
        if record:
            shown = out
            if isinstance(out, dict) and isinstance(out.get("data"), dict) and "id" in out["data"]:
                keys = ("id", "parentID", "fork", "forkedFrom", "revert", "model", "type")
                shown = {k: v for k, v in out["data"].items() if k in keys}
            bench.write(f"{self.label} http", {"request": f"{method} {path}", "body": body, "status": status, "reply": shown})
        return status, out

    def ok(self, method, path, body=None, record=True):
        status, out = self.call(method, path, body, record)
        if status >= 300:
            raise RuntimeError(f"{method} {path}: {status} {out}")
        return out["data"] if isinstance(out, dict) and "data" in out else out

    def wait(self, predicate, since=0, timeout=40, what="event"):
        deadline = time.time() + timeout
        with self.cond:
            while True:
                for event in self.events[since:]:
                    if predicate(event):
                        return event
                left = deadline - time.time()
                if left <= 0:
                    seen = [e.get("type") for e in self.events[since:]]
                    raise TimeoutError(f"{self.label}: no {what}; seen {seen[-15:]}")
                self.cond.wait(left)

    def create(self):
        sid = "ses_" + uuid.uuid4().hex
        self.ok("POST", "/api/session", {"id": sid, "title": "probe", "location": {"directory": str(bench.work)},
                                        "model": {"id": MODEL, "providerID": "fake"}}, record=False)
        return sid

    def prompt(self, sid, mid, text, delivery="queue", record=False):
        return self.call("POST", f"/api/session/{sid}/prompt",
                         {"id": mid, "text": text, "delivery": delivery, "metadata": {"canterlot_command": mid[4:]}}, record)

    def finished(self, sid, since):
        event = self.wait(lambda e: e.get("type") in DONE and e.get("data", {}).get("sessionID") == sid, since, what="execution end")
        return event["type"]

    def turn(self, sid, mid, word):
        since = len(self.events)
        status, out = self.prompt(sid, mid, f"msg-{word}")
        if status >= 300:
            raise RuntimeError(f"prompt {word}: {status} {out}")
        end = self.finished(sid, since)
        if end != DONE[0]:
            raise RuntimeError(f"turn {word}: {end}")

    def messages(self, sid, record=False):
        data = self.ok("GET", f"/api/session/{sid}/message?order=asc&limit=200", record=False)
        rows = []
        for m in data:
            text = m.get("text")
            if text is None:
                text = " ".join(c.get("text", "") for c in m.get("content", []) if isinstance(c, dict))
            rows.append({"id": m.get("id"), "type": m.get("type"), "text": str(text or "")[:60]})
        if record:
            bench.write(f"{self.label} messages", {"session": sid, "messages": rows})
            for r in rows:
                print(f"      {r['type']:<11} {r['id']} {r['text'][:40]!r}")
        return rows

    def commands(self, sid):
        """metadata.canterlot_command у пользовательских сообщений: переживает ли она форк."""
        data = self.ok("GET", f"/api/session/{sid}/message?order=asc&limit=200", record=False)
        return [
            {"id": m["id"], "canterlot_command": (m.get("metadata") or {}).get("canterlot_command")}
            for m in data if m.get("type") == "user"
        ]

    def revert_of(self, sid):
        return self.ok("GET", f"/api/session/{sid}", record=False).get("revert")

    def kill(self):
        import os
        import signal

        if self.p.poll() is None:
            os.killpg(self.p.pid, signal.SIGKILL)
        self.p.wait(10)

    def close(self):
        if self.p.poll() is None:
            self.p.stdin.close()
            try:
                self.p.wait(15)
            except subprocess.TimeoutExpired:
                self.kill()


def new_session(server, words=("ALPHA", "BRAVO", "CHARLIE")):
    sid = server.create()
    ids = [next_id() for _ in words]
    for mid, word in zip(ids, words):
        server.turn(sid, mid, word)
    return sid, ids


def fork(server, sid, before=None, model=None, record=True):
    """Форк как у canterlot (`fork_session`): fork, права, модель."""
    status, out = server.call("POST", f"/api/session/{sid}/fork", {"before": before} if before else {}, record)
    if status >= 300:
        return None, out
    child = out["data"]["id"]
    server.ok("PATCH", f"/api/session/{child}", {"permissions": [{"action": "*", "resource": "*", "effect": "allow"}]}, record=False)
    if model:
        server.ok("POST", f"/api/session/{child}/model", {"model": {"id": model, "providerID": "fake"}})
    return child, out


def history(server, sid, word, has, lacks):
    mark = bench.mark()
    server.turn(sid, next_id(), word)
    return bench.history_check(word, mark, [*has, word], lacks)


def database_rows(sid, needle):
    """Сколько строк базы сессии ещё несут `needle`, по таблицам."""
    counts = {}
    for path in (bench.root / "xdg/data").rglob("*.db"):
        db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
        for (table,) in db.execute("select name from sqlite_master where type='table'").fetchall():
            hits = sum(1 for row in db.execute(f'select * from "{table}"') if sid in str(row) and needle in str(row))
            if hits:
                counts[table] = hits
        db.close()
    return counts


GONE = ["BRAVO", "CHARLIE"]
try:
    bench.note("version", cli=subprocess.check_output([OPENCODE, "--version"], env=bench.env(**ENV)).decode().strip())

    bench.section("q0_source")
    server = Server("source")
    P, (M1, M2, M3) = new_session(server)
    listed = server.messages(P, record=True)
    users = [m["id"] for m in listed if m["type"] == "user"]
    bench.note("native ids", session=P, m1=M1, m2=M2, m3=M3, server_keeps_client_ids=users == [M1, M2, M3])

    bench.section("q1_fork_before_m2")
    before = server.messages(P)
    F1, reply = fork(server, P, M2)
    ok = history(server, F1, "DELTA", ["ALPHA"], GONE)
    forked = server.messages(F1, record=True)
    bench.note("inherited message ids in the fork", ids=[m["id"] for m in forked if m["type"] == "user"],
               first_is_msg_command_id=forked[0]["id"] == M1)
    unchanged = server.messages(P) == before
    bench.check("Q1", ok and unchanged, "POST /api/session/{P}/fork {before: msg_<command_id of M2>}; source messages unchanged")
    server.kill()

    bench.section("q4_resume_fork")
    server = Server("fork-resumed")
    ok = history(server, F1, "ECHO", ["ALPHA", "DELTA"], GONE)
    bench.check("Q4", ok, "SIGKILL the server, new server on the same database: the fork keeps the cut")

    bench.section("q2_source_intact")
    ok = history(server, P, "FOXTROT", ["ALPHA", "BRAVO", "CHARLIE"], ["DELTA", "ECHO"])
    bench.check("Q2", ok, "prompt to the source in a new server process: M1-M3 are all there")

    bench.section("q1b_fork_edges")
    child, reply = fork(server, P, M1)
    bench.note("fork before M1", accepted=child is not None)
    if child:
        bench.note("history of the fork before M1", ok=history(server, child, "GOLF", [], ["ALPHA", *GONE]))
    answer = next(m["id"] for m in listed if m["type"] == "assistant" and m["text"] == "ANSWER-BRAVO")
    marker = listed[-1]["id"]  # служебная запись idle после последнего хода
    for label, bad in (("unknown id", "msg_00000000000000000000000000000000"), ("assistant message", answer), ("idle marker", marker)):
        child, reply = fork(server, P, bad)
        bench.note(f"fork before {label}", accepted=child is not None, reply=None if child else reply)
        if child:
            bench.note(f"messages of the fork before the {label}",
                       messages=[f"{m['type']} {m['text']}".strip() for m in server.messages(child)])

    # Q5: ids унаследованных сообщений и разрез форка.
    bench.section("q5_fork_of_fork")
    G0, _ = fork(server, P, M3)
    server.turn(G0, next_id(), "HOTEL")
    inherited = [m for m in server.messages(G0, record=True) if m["type"] == "user"]
    renamed = [m["id"] for m in inherited[:2]]
    bench.note("ids of inherited user messages", parent=[M1, M2], fork=renamed, preserved=renamed == [M1, M2])
    child, reply = fork(server, G0, M2)
    bench.note("fork of the fork, before = parent's msg id of M2", accepted=child is not None, reply=None if child else reply)
    mapping = server.commands(G0)
    bench.note("metadata.canterlot_command in the fork", messages=mapping,
               preserved=[m["canterlot_command"] for m in mapping[:2]] == [command_id_of(M1), command_id_of(M2)])
    G1, _ = fork(server, G0, renamed[1])
    ok = history(server, G1, "INDIA", ["ALPHA"], [*GONE, "HOTEL"])
    again = [m["id"] for m in server.messages(G1, record=True) if m["type"] == "user"]
    bench.note("id of M1 in the fork of the fork", fork=renamed[0], fork_of_fork=again[0])
    G2, _ = fork(server, G1, again[0])
    empty = history(server, G2, "JULIETT", [], ["ALPHA", "INDIA"])
    bench.verdict("Q5", "PASS" if ok and empty else "FAIL",
                  f"fork of a fork works by the ids listed in that fork; inherited ids preserved={renamed == [M1, M2]}")

    # Q6: модель форка.
    bench.section("q6_model_on_fork")
    child, _ = fork(server, P, M2, model=OTHER_MODEL)
    mark = bench.mark()
    ok = history(server, child, "KILO", ["ALPHA"], GONE)
    used = bench.request_with("KILO", mark)["model"]
    bench.check("Q6", ok and used == OTHER_MODEL, f"fork has no model field; POST /api/session/{{id}}/model before the first prompt: provider saw {used}")
    server.close()

    # Q3: разрез на месте.
    bench.section("q3a_stage_then_clear")
    server = Server("stage-clear")
    S, (A, B, C) = new_session(server)
    status, out = server.call("POST", f"/api/session/{S}/revert/stage", {"messageID": B})
    bench.note("session.revert after stage", revert=server.revert_of(S))
    bench.note("message list after stage", users=[m["text"] for m in server.messages(S) if m["type"] == "user"])
    child, _ = fork(server, S)
    bench.note("full fork of a session with a staged revert", users=[m["text"] for m in server.messages(child) if m["type"] == "user"])
    server.call("DELETE", f"/api/session/{S}/revert")
    bench.note("session.revert after clear", revert=server.revert_of(S))
    reversible = history(server, S, "LIMA", ["ALPHA", "BRAVO", "CHARLIE"], [])
    bench.note("stage + DELETE /revert restores everything", ok=reversible)

    bench.section("q3b_stage_kill_then_prompt")
    S, (A, B, C) = new_session(server)
    server.ok("POST", f"/api/session/{S}/revert/stage", {"messageID": B})
    server.kill()
    server = Server("staged-restart")
    bench.note("session.revert after SIGKILL", revert=server.revert_of(S))
    auto = history(server, S, "MIKE", ["ALPHA"], GONE)
    bench.note("a prompt while a revert is staged", cut_applied=auto, revert_after=server.revert_of(S),
               users=[m["text"] for m in server.messages(S) if m["type"] == "user"])
    status, out = server.call("DELETE", f"/api/session/{S}/revert")
    back = history(server, S, "NOVEMBER", ["ALPHA", "MIKE"], GONE)
    bench.note("DELETE /revert after that prompt does not bring the removed turns back", status=status, stays_cut=back)

    bench.section("q3c_stage_commit_kill")
    S, (A, B, C) = new_session(server)
    bench.note("database rows with msg-CHARLIE before", rows=database_rows(S, "msg-CHARLIE"))
    server.ok("POST", f"/api/session/{S}/revert/stage", {"messageID": B})
    status, _ = server.call("POST", f"/api/session/{S}/revert/commit")
    bench.note("database rows with msg-CHARLIE after commit", rows=database_rows(S, "msg-CHARLIE"))
    left = server.messages(S, record=True)
    server.kill()
    server = Server("committed-restart")
    durable = history(server, S, "OSCAR", ["ALPHA"], GONE)
    status_clear, _ = server.call("DELETE", f"/api/session/{S}/revert")
    status_stage, reply = server.call("POST", f"/api/session/{S}/revert/stage", {"messageID": C})
    bench.note("after commit: stage a removed message", status=status_stage, reply=reply)
    child, reply = fork(server, S, C)
    bench.note("after commit: fork before a removed message", accepted=child is not None, reply=None if child else reply)
    status_reuse, reply = server.prompt(S, B, "msg-PAPA", record=True)
    bench.note("after commit: a prompt that reuses the removed message id", status=status_reuse, reply=reply)
    if status_reuse < 300:
        try:
            server.wait(lambda e: e.get("type") in DONE and e.get("data", {}).get("sessionID") == S, timeout=8)
        except TimeoutError as error:
            bench.note("no execution for the reused id", error=str(error)[:200])
    bench.check("Q3", status < 300 and durable and len([m for m in left if m["type"] == "user"]) == 1,
                "revert/stage {messageID: msg of M2} + revert/commit: same session, durable; reversible only while staged")

    bench.section("q3d_stage_during_a_turn")
    S, (A, B, C) = new_session(server)
    since = len(server.events)
    server.prompt(S, next_id(), "msg-QUEBEC SLOW")
    time.sleep(1)
    status, reply = server.call("POST", f"/api/session/{S}/revert/stage", {"messageID": B})
    bench.note("revert/stage while a turn is running", status=status, reply=reply)
    child, reply = fork(server, S, B)
    bench.note("fork while a turn is running", accepted=child is not None, reply=None if child else reply)
    try:
        bench.note("running turn", end=server.finished(S, since))
    except TimeoutError as error:
        bench.note("running turn did not end", error=str(error)[:200])
    server.close()

    # Q7: влитое сообщение (delivery: steer).
    bench.section("q7_steered")
    server = Server("steer")
    T = server.create()
    A, B, C = next_id(), next_id(), next_id()
    server.turn(T, A, "ALPHA")
    since = len(server.events)
    server.prompt(T, B, "msg-BRAVO SLOW")
    time.sleep(1)
    server.prompt(T, C, "msg-CHARLIE", delivery="steer", record=True)
    server.finished(T, since)
    time.sleep(1)
    rows = server.messages(T, record=True)
    child, _ = fork(server, T, C)
    mark = bench.mark()
    server.turn(child, next_id(), "DELTA")
    entry = bench.request_with("DELTA", mark)
    bench.show_request(entry)
    kept = "msg-BRAVO" in entry["raw_history"] and "msg-CHARLIE" not in entry["raw_history"]
    bench.verdict("Q7", "PASS" if kept else "PARTIAL",
                  f"a steered input is its own message with its own msg id; fork before it keeps the turn it was steered into ({kept})")
    server.close()

    # Q8: разрез вокруг ручного сжатия.
    bench.section("q8_compaction")
    server = Server("compact")
    S, (A, B, C) = new_session(server)
    since, mark = len(server.events), bench.mark()
    server.ok("POST", f"/api/session/{S}/compact", {"id": next_id(), "delivery": "queue"})
    server.finished(S, since)
    bench.note("compaction events", types=sorted({e["type"] for e in server.events[since:] if "compaction" in e.get("type", "")}),
               requests=len(bench.mock.requests) - mark)
    D = next_id()
    server.turn(S, D, "DELTA")
    server.messages(S, record=True)
    bench.note("source history after compaction", ok=history(server, S, "ECHO", ["SUMMARY", "DELTA"], []))
    results = {}
    child, reply = fork(server, S, B)
    results["fork before M2 (behind compaction)"] = (
        history(server, child, "FOXTROT", ["ALPHA"], ["BRAVO", "CHARLIE", "DELTA", "SUMMARY"]) if child else reply)
    child, reply = fork(server, S, D)
    results["fork before the first message after compaction"] = (
        history(server, child, "GOLF", ["SUMMARY"], ["DELTA", "ECHO"]) if child else reply)
    status, reply = server.call("POST", f"/api/session/{S}/revert/stage", {"messageID": B})
    if status < 300:
        server.ok("POST", f"/api/session/{S}/revert/commit")
        results["revert before M2"] = history(server, S, "HOTEL", ["ALPHA"], ["BRAVO", "CHARLIE", "DELTA", "ECHO", "SUMMARY"])
    else:
        results["revert before M2"] = reply
    bench.check("Q8", all(v is True for v in results.values()), f"cuts around POST /compact: {results}")
    server.close()
finally:
    bench.finish()
