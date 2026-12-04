"""Разрез разговора Pi на сообщении N. RPC через загрузчик canterlot, как у адаптера.

Пакет Pi берётся из управляемой установки (только код), каталог агента, HOME и
сессии — временные. Путь пакета можно задать переменной FP_PI_PACKAGE_DIR.
"""

import json
import os
import shutil
import sys
import time
from pathlib import Path

from common import REPO, Bench

install = Path.home() / ".pi/agent/install"
PACKAGE = Path(os.environ.get("FP_PI_PACKAGE_DIR") or install / "releases" / (install / "current-version").read_text().strip()
               / "node_modules/@earendil-works/pi-coding-agent")
NODE = shutil.which("node")
HERE = Path(__file__).resolve().parent
ASSETS = REPO / "crates/canterlot-worker/src/adapter/pi/assets"

bench = Bench("pi")
agent, sessions, execdir = (bench.root / n for n in ("agent", "sessions", "exec"))
for path in (agent, sessions, execdir):
    path.mkdir()
model = lambda name: {"id": name, "name": name, "reasoning": False, "input": ["text"], "contextWindow": 32000, "maxTokens": 100}
(agent / "models.json").write_text(json.dumps({"providers": {"mock": {
    "name": "Mock", "baseUrl": bench.mock.url + "/v1", "api": "openai-completions", "apiKey": "dummy",
    "models": [model("m"), model("x")]}}}))
(agent / "settings.json").write_text(json.dumps({
    "defaultProvider": "mock", "defaultModel": "m", "defaultThinkingLevel": "off",
    "compaction": {"enabled": False, "keepRecentTokens": 1},
}))
launcher = execdir / "canterlot-pi-launcher.mjs"
shutil.copy(ASSETS / "launcher.mjs", launcher)
shutil.copy(ASSETS / "gate-first.mjs", execdir / "canterlot-pi-gate-first.mjs")
shutil.copy(ASSETS / "gate.mjs", execdir / "canterlot-pi-gate.mjs")
(execdir / "pi-control.json").write_text(json.dumps({
    "version": 1, "generation": 1, "nonce": "0" * 32, "mode": "owner", "isolated": False,
    "mcp_allowed": [], "free_tools": [], "protected_paths": []}))
shutil.copy(HERE / "pi_rewind_extension.mjs", execdir / "probe-rewind.mjs")
# Сервер canterlot, как в сгенерированном mcp.json каталога агента.
MCP = json.dumps({"mcpServers": {"canterlot": {"command": sys.executable, "args": [str(HERE / "mcp_stub.py")], "exposure": "direct"}}})
(agent / "mcp.json").write_text(MCP)
ENV = {"PI_OFFLINE": "1", "CANTERLOT_PI_PACKAGE_DIR": str(PACKAGE),
       "CANTERLOT_PI_CONTROL": str(execdir / "pi-control.json")}


def ready_count(proc):
    return sum(str(f.get("statusText", "")).startswith("mcp-ready:") for f in proc.frames)


class Pi:
    def __init__(self, label, *session, rewind=False, wait_ready=True):
        argv = [NODE, launcher, "--agent-dir", agent, "--session-dir", sessions,
                "-e", execdir / "canterlot-pi-gate-first.mjs"]
        if rewind:
            argv += ["-e", execdir / "probe-rewind.mjs"]
        argv += list(session)
        # Путь к node и пакету Pi в доказательства не попадает.
        self.proc = bench.spawn(argv, label, **ENV)
        self.next = 0
        if wait_ready:
            self.await_ready(0)

    def await_ready(self, seen):
        """Воркер ждёт статус готовности MCP от гейта, прежде чем слать команды."""
        deadline = time.time() + 30
        while ready_count(self.proc) <= seen:
            if time.time() > deadline or not self.proc.alive():
                raise TimeoutError(f"{self.proc.label}: no mcp-ready; stderr: {self.proc.errors()}")
            time.sleep(0.05)

    def fork(self, entry):
        """RPC fork и ожидание готовности нового экземпляра гейта."""
        seen = ready_count(self.proc)
        data = self.ok("fork", entryId=entry)
        self.await_ready(seen)
        return data

    def request(self, kind, record=True, **body):
        self.next += 1
        rid = f"p{self.next}"
        self.proc.send({"id": rid, "type": kind, **body}, record=record)
        frame = self.proc.wait(lambda f: f.get("type") == "response" and f.get("id") == rid, 40, kind, record=False)
        if record:
            shown = dict(frame)
            if kind == "get_state":
                data = frame.get("data") or {}
                shown["data"] = {k: data.get(k) for k in ("sessionFile", "sessionId")}
                shown["data"]["model"] = (data.get("model") or {}).get("id")
            if kind == "get_entries":
                shown["data"] = {"leafId": frame["data"]["leafId"], "entries": brief(frame["data"]["entries"])}
            if kind == "compact" and shown.get("success"):
                shown["data"] = {k: v for k, v in frame["data"].items() if k in ("firstKeptEntryId", "summary")}
            bench.write(f"{self.proc.label}<", shown)
        return frame

    def ok(self, kind, record=True, **body):
        frame = self.request(kind, record, **body)
        if not frame.get("success"):
            raise RuntimeError(f"{kind}: {frame.get('error')}")
        return frame.get("data")

    def settled(self):
        self.proc.wait(lambda f: f.get("type") == "agent_settled", 60, "agent_settled", record=False)

    def turn(self, word, extra=""):
        self.ok("prompt", record=False, message=f"msg-{word}{extra}")
        self.settled()

    def file(self):
        return self.ok("get_state", record=False)["sessionFile"]

    def entries(self, record=False):
        return self.ok("get_entries", record)

    def users(self):
        """Сообщения пользователя текущей ветки: {слово: id записи}."""
        data = self.entries()
        by_id = {e["id"]: e for e in data["entries"]}
        chain, at = [], data["leafId"]
        while at:
            chain.append(by_id[at])
            at = by_id[at]["parentId"]
        return {text_of(e).split()[0].removeprefix("msg-"): e["id"] for e in reversed(chain)
                if e["type"] == "message" and e["message"]["role"] == "user"}

    def close(self):
        self.proc.close()

    def kill(self):
        self.proc.kill()


def text_of(entry):
    content = (entry.get("message") or {}).get("content", entry.get("summary", ""))
    if isinstance(content, list):
        content = " ".join(c.get("text", f"[{c.get('type')}]") for c in content)
    return str(content)


def brief(entries):
    return [{"id": e["id"], "parentId": e.get("parentId"), "type": e["type"],
             "role": (e.get("message") or {}).get("role"), "text": text_of(e)[:50]} for e in entries]


def new_session(label, words=("ALPHA", "BRAVO", "CHARLIE"), extra=""):
    pi = Pi(label)
    for word in words:
        pi.turn(word, extra)
    path, users = pi.file(), pi.users()
    return pi, path, users


def history(pi, word, has, lacks):
    mark = bench.mark()
    pi.turn(word)
    return bench.history_check(word, mark, [*has, word], lacks)


GONE = ["BRAVO", "CHARLIE"]
try:
    bench.note("version", cli=json.loads((PACKAGE / "package.json").read_text())["version"])

    bench.section("q0_source")
    pi = Pi("source")
    mapping = {}
    for word in ["ALPHA", "BRAVO", "CHARLIE"]:
        leaf = pi.entries()["leafId"]
        pi.turn(word)
        new = pi.ok("get_entries", record=False, **({"since": leaf} if leaf else {}))["entries"]
        mapping[word] = next(e["id"] for e in new if e["type"] == "message" and e["message"]["role"] == "user")
    P = pi.file()
    pi.entries(record=True)
    listed = pi.ok("get_fork_messages")["messages"]
    appended = [f["entry"] for f in pi.proc.frames if f.get("type") == "entry_appended" and (f["entry"].get("message") or {}).get("role") == "user"]
    bench.note("mapping: the user entry that appears after each prompt", mapping=mapping,
               same_as_get_fork_messages=[m["entryId"] for m in listed] == list(mapping.values()),
               entry_appended_for_user_messages=len(appended))
    pi.close()
    source_bytes = Path(P).read_bytes()

    # Q1: форк до M2.
    bench.section("q1_fork_before_m2")
    pi = Pi("fork", "--session", P)
    reply = pi.fork(mapping["BRAVO"])
    F1 = pi.file()
    bench.note("rpc fork switched the process to a new file", new_file=F1 != P, reply=reply)
    ok = history(pi, "DELTA", ["ALPHA"], GONE)
    unchanged = Path(P).read_bytes() == source_bytes
    pi.entries(record=True)
    bench.check("Q1", ok and F1 != P and unchanged,
                "--session <file>, then RPC {type: fork, entryId: user entry of M2}: new session file, source file byte-identical")
    pi.kill()

    # Гейт canterlot и RPC fork: таймер готовности держит прежний `pi`.
    bench.section("q1c_fork_before_mcp_is_ready")
    (agent / "mcp.json").write_text(json.dumps({"mcpServers": {}}))
    pi = Pi("fork-unready", "--session", P, wait_ready=False)
    pi.ok("fork", entryId=mapping["BRAVO"])
    died = ""
    try:
        pi.turn("TANGO")
        time.sleep(1)
    except RuntimeError as error:
        died = str(error)
    deadline = time.time() + 5
    while pi.proc.alive() and time.time() < deadline:
        time.sleep(0.1)
    reason = next((line for line in pi.proc.errors().splitlines() if line.startswith("Error:")), "")
    bench.note("RPC fork while the gate's mcp-ready timer is still running", process_died=not pi.proc.alive(),
               error=reason[:200], during_turn=bool(died))
    pi.kill()
    (agent / "mcp.json").write_text(MCP)

    bench.section("q4_resume_fork")
    pi = Pi("fork-resumed", "--session", F1)
    ok = history(pi, "ECHO", ["ALPHA", "DELTA"], GONE)
    bench.check("Q4", ok, "SIGKILL, then --session <fork file>: the cut holds")
    pi.close()

    bench.section("q4b_fork_killed_before_first_input")
    for label, word in (("before M2", "BRAVO"), ("before M1", "ALPHA")):
        pi = Pi("fork-idle", "--session", P)
        pi.fork(mapping[word])
        path = pi.file()
        pi.kill()
        exists = Path(path).exists()
        bench.note(f"fork {label}, killed before any input", file_exists=exists)
        if exists:
            pi = Pi("fork-idle-resume", "--session", path)
            bench.note(f"resume of that file", ok=history(pi, "FOXTROT" if word == "BRAVO" else "GOLF",
                       ["ALPHA"] if word == "BRAVO" else [], GONE if word == "BRAVO" else ["ALPHA"]))
            pi.close()

    bench.section("q2_source_intact")
    pi = Pi("source-resumed", "--session", P)
    ok = history(pi, "HOTEL", ["ALPHA", "BRAVO", "CHARLIE"], ["DELTA", "ECHO", "FOXTROT"])
    bench.check("Q2", ok, "--session <source file> in a new process: M1-M3 are all there")
    pi.close()

    bench.section("q1b_fork_flag_then_rpc_fork")
    before = set(sessions.rglob("*.jsonl"))
    pi = Pi("flag-fork", "--fork", P)
    copied = pi.file()
    users = pi.users()
    bench.note("--fork <file> (side-chat form) copies the whole history", entry_ids_preserved=users.get("BRAVO") == mapping["BRAVO"])
    pi.fork(users["BRAVO"])
    ok = history(pi, "INDIA", ["ALPHA"], GONE)
    created = set(sessions.rglob("*.jsonl")) - before
    bench.note("--fork then RPC fork", ok=ok, files_created=len(created), full_copy_left_behind=Path(copied).exists())
    bad = pi.request("fork", entryId="00000000")
    bench.note("fork with an unknown entry id", success=bad.get("success"), error=bad.get("error"))
    assistant = next(e["id"] for e in pi.entries()["entries"] if e["type"] == "message" and e["message"]["role"] == "assistant")
    bad = pi.request("fork", entryId=assistant)
    bench.note("fork at an assistant entry", success=bad.get("success"), error=bad.get("error"))
    pi.close()

    # Q3: разрез на месте — только через расширение.
    bench.section("q3a_rewind_by_extension_kill_before_input")
    pi, S, ids = new_session("rw-source")
    pi.close()
    pi = Pi("rewind", "--session", S, rewind=True)
    leaf_before = pi.entries()["leafId"]
    size = Path(S).stat().st_size
    pi.ok("prompt", message=f"/probe-rewind {ids['BRAVO']}")
    time.sleep(1)
    bench.note("after navigateTree", leaf_moved=pi.entries()["leafId"] != leaf_before, file_grew=Path(S).stat().st_size - size)
    pi.kill()
    pi = Pi("rewind-restart", "--session", S)
    idle = history(pi, "JULIETT", ["ALPHA"], GONE)
    bench.note("navigate, SIGKILL without input, resume", cut_holds=idle)
    pi.close()

    bench.section("q3b_rewind_input_kill")
    pi, S, ids = new_session("rw2-source")
    tail = pi.entries()["leafId"]
    pi.close()
    pi = Pi("rewind2", "--session", S, rewind=True)
    pi.ok("prompt", message=f"/probe-rewind {ids['BRAVO']}")
    time.sleep(1)
    now = history(pi, "KILO", ["ALPHA"], GONE)
    pi.kill()
    pi = Pi("rewind2-restart", "--session", S, rewind=True)
    later = history(pi, "LIMA", ["ALPHA", "KILO"], GONE)
    pi.entries(record=True)
    in_file = "msg-CHARLIE" in Path(S).read_text()
    listed = [m["text"] for m in pi.ok("get_fork_messages")["messages"]]
    pi.ok("prompt", message=f"/probe-rewind {tail}")
    time.sleep(1)
    back = history(pi, "MIKE", ["ALPHA", "BRAVO", "CHARLIE"], ["KILO", "LIMA"])
    bench.note("navigate back to the old leaf", restored=back)
    bench.verdict("Q3", "PARTIAL" if now and later and back else "FAIL",
                  f"no RPC; extension command calling navigateTree: same file; durable after an input ({later}), "
                  f"without input={idle}; reversible ({back}); old entries stay in the file ({in_file}); get_fork_messages still lists them: {listed}")
    pi.close()

    # Q5: форк форка.
    bench.section("q5_fork_of_fork")
    pi = Pi("gen1", "--session", P)
    pi.fork(pi.users()["CHARLIE"])
    pi.turn("NOVEMBER")
    inherited = pi.users()
    preserved = [inherited.get("ALPHA"), inherited.get("BRAVO")] == [mapping["ALPHA"], mapping["BRAVO"]]
    bench.note("entry ids of inherited messages in the fork", preserved=preserved, ids=inherited)
    pi.fork(mapping["BRAVO"])
    ok = history(pi, "OSCAR", ["ALPHA"], [*GONE, "NOVEMBER"])
    pi.fork(mapping["ALPHA"])
    empty = history(pi, "PAPA", [], ["ALPHA", "OSCAR"])
    bench.check("Q5", preserved and ok and empty, "entry ids are preserved; fork before inherited M2, then before M1 = empty history")
    pi.close()

    # Q6: модель.
    bench.section("q6_model_on_fork")
    pi = Pi("other-model", "--session", P)
    pi.fork(mapping["BRAVO"])
    pi.ok("set_model", provider="mock", modelId="x")
    mark = bench.mark()
    ok = history(pi, "QUEBEC", ["ALPHA"], GONE)
    used = bench.request_with("QUEBEC", mark)["model"]
    bench.check("Q6", ok and used == "x", f"RPC fork has no model; set_model after it: provider saw {used}")
    pi.close()

    # Q7: влитое сообщение.
    bench.section("q7_steered")
    pi = Pi("steer")
    pi.turn("ALPHA")
    pi.ok("prompt", record=False, message="msg-BRAVO SLOW")
    time.sleep(1)
    pi.ok("steer", message="msg-CHARLIE")
    pi.settled()
    pi.entries(record=True)
    ids = pi.users()
    pi.fork(ids["CHARLIE"])
    mark = bench.mark()
    pi.turn("DELTA")
    entry = bench.request_with("DELTA", mark)
    bench.show_request(entry)
    kept = "msg-BRAVO" in entry["raw_history"] and "msg-CHARLIE" not in entry["raw_history"]
    bench.verdict("Q7", "PASS" if kept else "PARTIAL",
                  f"a steered input is an ordinary user entry; fork before it keeps the turn it was steered into ({kept})")
    pi.close()

    # Q8: сжатие.
    bench.section("q8_compaction")
    long = " " + "word " * 300
    pi, C, ids = new_session("compact", extra=long)
    compacted = pi.request("compact")
    bench.note("compact", success=compacted.get("success"), error=compacted.get("error"))
    pi.turn("DELTA")
    after = pi.users()
    bench.note("history after compaction", ok=history(pi, "ECHO", ["SUMMARY", "DELTA"], []))
    pi.entries(record=True)
    pi.close()
    results = {}
    for label, target, has, lacks, word in (
        ("fork before M2 (behind compaction)", ids["BRAVO"], ["ALPHA"], ["BRAVO", "CHARLIE", "DELTA", "SUMMARY"], "FOXTROT"),
        ("fork before the first message after compaction", after["DELTA"], ["SUMMARY"], ["DELTA", "ECHO"], "GOLF"),
    ):
        pi = Pi("compact-fork", "--session", C)
        pi.fork(target)
        results[label] = history(pi, word, has, lacks)
        pi.close()
    pi = Pi("compact-rewind", "--session", C, rewind=True)
    pi.ok("prompt", message=f"/probe-rewind {ids['BRAVO']}")
    time.sleep(1)
    results["rewind before M2"] = history(pi, "HOTEL", ["ALPHA"], ["BRAVO", "CHARLIE", "DELTA", "ECHO", "SUMMARY"])
    pi.close()
    bench.check("Q8", compacted.get("success") and all(results.values()), f"cuts around compact: {results}")
finally:
    bench.finish()
