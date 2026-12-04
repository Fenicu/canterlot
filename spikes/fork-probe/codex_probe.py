"""Разрез разговора Codex на сообщении N. `codex app-server` как у адаптера canterlot."""

import shutil
import subprocess
import time

from common import Bench, command_id

CODEX = shutil.which("codex") or "/usr/bin/codex"
MODEL, OTHER_MODEL = "gpt-5.5", "gpt-5.4-mini"

bench = Bench("codex")
codex_home = bench.root / "codex-home"
codex_home.mkdir()
(codex_home / "config.toml").write_text(f"""model = "{MODEL}"
model_provider = "mock"

[model_providers.mock]
name = "mock"
base_url = "{bench.mock.url}/v1"
env_key = "MOCK_API_KEY"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
""")
ENV = {"CODEX_HOME": str(codex_home), "MOCK_API_KEY": "dummy"}


class Server:
    def __init__(self, label):
        argv = [
            CODEX, "app-server", "--listen", "stdio://",
            "--enable", "default_mode_request_user_input", "--enable", "goals",
            "--disable", "incremental_tools",
        ]
        self.proc = bench.spawn(argv, label, **ENV)
        self.next = 0
        self.call(
            "initialize",
            {
                "clientInfo": {"name": "canterlot", "title": "canterlot", "version": "0.0.0"},
                "capabilities": {"experimentalApi": True, "requestAttestation": False},
            },
            record=False,
        )
        self.proc.send({"method": "initialized", "params": {}}, record=False)

    def call(self, method, params, record=True):
        """Ответ JSON-RPC: {"result": …} или {"error": …}."""
        self.next += 1
        rid = self.next
        self.proc.send({"id": rid, "method": method, "params": params}, record=record)
        frame = self.proc.wait(lambda f: f.get("id") == rid and "method" not in f, 40, method, record=False)
        if record:
            shown = frame
            thread = (frame.get("result") or {}).get("thread")
            if thread:
                keys = ("id", "forkedFromId", "historyMode", "ephemeral", "cliVersion")
                shown = {"id": rid, "result": {"thread": {k: thread.get(k) for k in keys}, "model": frame["result"].get("model")}}
            if method == "thread/turns/list" and "result" in frame:
                shown = {"id": rid, "turns": brief(frame["result"]["data"])}
            bench.write(f"{self.proc.label}<", shown)
        return frame

    def ok(self, method, params, record=True):
        frame = self.call(method, params, record)
        if "error" in frame:
            raise RuntimeError(f"{method}: {frame['error']}")
        return frame["result"]

    def start(self, **extra):
        params = {
            "approvalPolicy": "never", "approvalsReviewer": "user", "sandbox": "danger-full-access",
            "cwd": str(bench.work), "model": MODEL, "developerInstructions": "", "ephemeral": False,
            "serviceName": "canterlot", **extra,
        }
        return self.ok("thread/start", params)["thread"]["id"]

    def resume(self, thread):
        return self.call(
            "thread/resume",
            {"threadId": thread, "cwd": str(bench.work), "developerInstructions": "", "excludeTurns": True,
             "approvalPolicy": "never", "sandbox": "danger-full-access"},
        )

    def fork(self, thread, **extra):
        params = {"threadId": thread, "cwd": str(bench.work), "developerInstructions": "",
                  "excludeTurns": True, "sandbox": "danger-full-access", "approvalPolicy": "never", **extra}
        return self.call("thread/fork", params)

    def turn_start(self, thread, cid, text, record=True):
        params = {"threadId": thread, "clientUserMessageId": cid,
                  "input": [{"type": "text", "text": text, "text_elements": []}], "effort": "low"}
        return self.ok("turn/start", params, record)["turn"]["id"]

    def finished(self, turn):
        frame = self.proc.wait(
            lambda f: f.get("method") == "turn/completed" and f["params"]["turn"]["id"] == turn, 40, "turn/completed",
            record=False,
        )
        return frame["params"]["turn"]["status"]

    def turn(self, thread, n, word, extra=""):
        turn = self.turn_start(thread, command_id(n), f"msg-{word}{extra}", record=False)
        status = self.finished(turn)
        if status != "completed":
            raise RuntimeError(f"turn {word}: {status}")
        return turn

    def turns(self, thread, record=False):
        params = {"threadId": thread, "itemsView": "full", "sortDirection": "asc", "limit": 50}
        return self.ok("thread/turns/list", params, record)["data"]

    def close(self):
        self.proc.close()

    def kill(self):
        self.proc.kill()


def brief(turns):
    out = []
    for turn in turns:
        items = []
        for item in turn.get("items") or []:
            if item["type"] == "userMessage":
                text = " ".join(c.get("text", "") for c in item.get("content", []))
                items.append({"userMessage": text, "clientId": item.get("clientId")})
            elif item["type"] == "agentMessage":
                items.append({"agentMessage": item.get("text")})
            else:
                items.append(item["type"])
        out.append({"id": turn["id"], "items": items})
    return out


def turn_of(turns, cid):
    """Сопоставление canterlot: command_id -> ход с userMessage.clientId == command_id."""
    for turn in turns:
        if any(i.get("clientId") == cid for i in turn.get("items") or [] if i["type"] == "userMessage"):
            return turn["id"]
    return None


def stored(thread, turn):
    """Где в CODEX_HOME остался ход: строки rollout треда и файлы с id хода."""
    out = {"rollout_lines_with_msg_CHARLIE": 0, "files_with_turn_id": []}
    for path in sorted(codex_home.rglob("*")):
        if not path.is_file():
            continue
        data = path.read_bytes()
        if thread in path.name:
            out["rollout_lines_with_msg_CHARLIE"] += sum(b"msg-CHARLIE" in line for line in data.splitlines())
        if turn.encode() in data:
            out["files_with_turn_id"].append("rollout of the thread" if thread in path.name else path.name)
    return out


def new_thread(label, **extra):
    server = Server(label)
    thread = server.start(**extra)
    turns = [server.turn(thread, i + 1, word) for i, word in enumerate(["ALPHA", "BRAVO", "CHARLIE"])]
    return server, thread, turns


def probe_after_restart(thread, n, word, has, lacks, label):
    server = Server(label)
    resumed = server.resume(thread)
    if "error" in resumed:
        bench.note("resume failed", error=resumed["error"])
        server.kill()
        return False
    mark = bench.mark()
    server.turn(thread, n, word)
    ok = bench.history_check(word, mark, [*has, word], lacks)
    server.close()
    return ok


M1, M2, M3 = command_id(1), command_id(2), command_id(3)
GONE = ["BRAVO", "CHARLIE"]
try:
    bench.note("version", cli=subprocess.check_output([CODEX, "--version"], env=bench.env(**ENV), stderr=subprocess.DEVNULL).decode().strip())

    bench.section("q0_source")
    server, P, ids = new_thread("source")
    listed = server.turns(P, record=True)
    mode = server.ok("thread/read", {"threadId": P}, record=False)["thread"].get("historyMode")
    bench.note("native ids", thread=P, historyMode=mode, turn_of_m1=turn_of(listed, M1), turn_of_m2=turn_of(listed, M2),
               turn_of_m3=turn_of(listed, M3), same_as_turn_start=[turn_of(listed, M1), turn_of(listed, M2)] == ids[:2])
    server.close()

    # Q1: форк до M2 живым сервером.
    bench.section("q1_fork_before_m2")
    server = Server("fork")
    server.resume(P)
    before = brief(server.turns(P))
    reply = server.fork(P, beforeTurnId=turn_of(listed, M2), model=MODEL)
    F1 = reply["result"]["thread"]["id"]
    mark = bench.mark()
    server.turn(F1, 4, "DELTA")
    ok = bench.history_check("DELTA", mark, ["ALPHA", "DELTA"], GONE)
    server.turns(F1, record=True)
    unchanged = brief(server.turns(P)) == before
    bench.check("Q1", ok and unchanged, "thread/fork {threadId, beforeTurnId: turn of M2, excludeTurns: true}; source turns unchanged")
    server.kill()  # Q4: гибель процесса без штатного конца

    bench.section("q4_resume_fork")
    ok = probe_after_restart(F1, 5, "ECHO", ["ALPHA", "DELTA"], GONE, "fork-resumed")
    bench.check("Q4", ok, "SIGKILL, then thread/resume of the fork: the cut holds")

    bench.section("q1b_fork_last_turn_id_and_ephemeral")
    server = Server("fork-variants")
    server.resume(P)
    reply = server.fork(P, lastTurnId=turn_of(listed, M1))
    mark = bench.mark()
    server.turn(reply["result"]["thread"]["id"], 6, "FOXTROT")
    bench.history_check("FOXTROT", mark, ["ALPHA", "FOXTROT"], GONE)
    reply = server.fork(P, beforeTurnId=turn_of(listed, M2), ephemeral=True, sandbox="read-only")
    if "result" in reply:
        mark = bench.mark()
        server.turn(reply["result"]["thread"]["id"], 7, "GOLF")
        bench.note("ephemeral read-only fork (side-chat form) with beforeTurnId", ok=bench.history_check("GOLF", mark, ["ALPHA", "GOLF"], GONE))
    reply = server.fork(P, beforeTurnId=turn_of(listed, M1))
    if "result" in reply:
        mark = bench.mark()
        server.turn(reply["result"]["thread"]["id"], 8, "HOTEL")
        bench.note("fork before M1", ok=bench.history_check("HOTEL", mark, ["HOTEL"], ["ALPHA", *GONE]))
    else:
        bench.note("fork before M1 refused", error=reply["error"])
    server.fork(P, beforeTurnId=turn_of(listed, M2), lastTurnId=turn_of(listed, M1))
    server.fork(P, beforeTurnId="00000000-0000-0000-0000-000000000000")
    server.close()

    bench.section("q2_source_intact")
    ok = probe_after_restart(P, 9, "INDIA", ["ALPHA", "BRAVO", "CHARLIE"], ["DELTA", "ECHO", "FOXTROT"], "source-resumed")
    bench.check("Q2", ok, "thread/resume of the source in a new process: M1-M3 are all there")

    # Q3: разрез на месте.
    bench.section("q3a_revert_legacy_history")
    server, S, ids = new_thread("revert-legacy", historyMode="legacy")
    reply = server.call("thread/revert", {"threadId": S, "beforeTurnId": ids[1]})
    bench.note("thread/revert on a thread with historyMode=legacy", reply=reply.get("error") or "accepted")
    rollback = server.call("thread/rollback", {"threadId": S, "numTurns": 2}, record=False)
    bench.note("thread/rollback", reply=rollback.get("error", {}).get("message", "accepted")[:80])
    server.close()

    bench.section("q3b_revert")
    server, S, ids = new_thread("revert")
    mode = server.ok("thread/read", {"threadId": S}, record=False)["thread"].get("historyMode")
    bench.note("thread/start without historyMode, as canterlot does", historyMode=mode)
    bench.note("stored before revert", **stored(S, ids[2]))
    reply = server.call("thread/revert", {"threadId": S, "beforeTurnId": ids[1]})
    accepted = "result" in reply
    left = brief(server.turns(S, record=True)) if accepted else []
    bench.note("stored after revert", **stored(S, ids[2]))
    server.kill()
    idle = probe_after_restart(S, 10, "JULIETT", ["ALPHA"], GONE, "revert-restart")
    bench.note("SIGKILL right after revert, before any new input", cut_holds=idle)
    server = Server("revert-live")
    server.resume(S)
    mark = bench.mark()
    server.turn(S, 11, "KILO")
    ok = bench.history_check("KILO", mark, ["ALPHA", "JULIETT", "KILO"], GONE)
    unrevert = server.call("thread/revert", {"threadId": S, "beforeTurnId": ids[2]})
    bench.note("reverting 'forward' to a removed turn", reply=unrevert.get("error") or "accepted")
    old = server.fork(S, beforeTurnId=ids[2])
    bench.note("forking at a removed turn", reply=old.get("error") or "accepted")
    server.close()
    bench.check("Q3", accepted and len(left) == 1 and idle and ok,
                "thread/revert {threadId, beforeTurnId}: same id, durable; no way back to removed turns through the API")

    bench.section("q3e_revert_source_after_fork")
    server, S, ids = new_thread("revert-parent")
    child = server.fork(S, beforeTurnId=ids[2])["result"]["thread"]["id"]
    server.turn(child, 19, "SIERRA")
    server.ok("thread/revert", {"threadId": S, "beforeTurnId": ids[0]})
    server.close()
    ok = probe_after_restart(child, 20, "TANGO", ["ALPHA", "BRAVO", "SIERRA"], ["CHARLIE"], "child-after-parent-revert")
    bench.note("the source is reverted to empty after forking: the fork keeps its inherited turns", ok=ok)

    bench.section("q4b_fork_killed_before_first_input")
    server = Server("fork-idle")
    server.resume(P)
    idle_fork = server.fork(P, beforeTurnId=turn_of(listed, M2))["result"]["thread"]["id"]
    server.kill()
    ok = probe_after_restart(idle_fork, 12, "LIMA", ["ALPHA"], GONE, "fork-idle-resume")
    bench.note("fork SIGKILLed before its first input is still resumable with the cut", ok=ok)

    bench.section("q3f_cut_during_a_turn")
    server, S, ids = new_thread("revert-busy")
    running = server.turn_start(S, command_id(21), "msg-MIKE SLOW")
    time.sleep(1)
    forked = server.fork(S, beforeTurnId=ids[1])
    bench.note("thread/fork before an earlier turn while a turn is running", reply=forked.get("error") or "accepted")
    forked = server.fork(S, beforeTurnId=running)
    bench.note("thread/fork before the running turn", reply=forked.get("error") or "accepted")
    forked = server.fork(S, lastTurnId=running)
    bench.note("thread/fork through the running turn (lastTurnId)", reply=forked.get("error") or "accepted")
    busy = server.call("thread/revert", {"threadId": S, "beforeTurnId": ids[1]})
    bench.note("thread/revert while a turn is running", reply=busy.get("error") or "accepted")
    try:
        done = server.proc.wait(
            lambda f: f.get("method") == "turn/completed" and f["params"]["turn"]["id"] == running, 10, "turn/completed")
        bench.note("running turn after revert", status=done["params"]["turn"]["status"])
    except TimeoutError:
        bench.note("running turn after revert: no turn/completed within 10 s")
    bench.note("turns after that", turns=brief(server.turns(S)))
    mark = bench.mark()
    try:
        server.turn(S, 22, "KILO")
        bench.history_check("KILO", mark, ["ALPHA", "KILO"], ["BRAVO", "CHARLIE", "MIKE"])
    except (RuntimeError, TimeoutError) as error:
        bench.note("next turn after revert-during-turn failed", error=str(error)[:200])
    server.close()

    # Разрез на месте в том же процессе, что вёл ходы (как у canterlot).
    bench.section("q3c_revert_live_process")
    server, S, ids = new_thread("revert-same-process")
    reply = server.call("thread/revert", {"threadId": S, "beforeTurnId": ids[1]})
    mark = bench.mark()
    server.turn(S, 13, "NOVEMBER")
    bench.note("revert and next turn in the same process", reply=reply.get("error") or "accepted",
               ok=bench.history_check("NOVEMBER", mark, ["ALPHA", "NOVEMBER"], GONE))
    server.close()

    # Q5: разрез форка перед унаследованным ходом.
    bench.section("q5_fork_of_fork")
    server = Server("generations")
    server.resume(P)
    G0 = server.fork(P, beforeTurnId=turn_of(listed, M3))["result"]["thread"]["id"]
    server.turn(G0, 14, "NOVEMBER")
    inherited = server.turns(G0, record=True)
    same = [turn_of(inherited, M1), turn_of(inherited, M2)] == [turn_of(listed, M1), turn_of(listed, M2)]
    bench.note("turn ids and clientId of inherited turns", preserved=same)
    G1 = server.fork(G0, beforeTurnId=turn_of(inherited, M2))["result"]["thread"]["id"]
    mark = bench.mark()
    server.turn(G1, 15, "OSCAR")
    ok = bench.history_check("OSCAR", mark, ["ALPHA", "OSCAR"], [*GONE, "NOVEMBER"])
    G2 = server.fork(G1, beforeTurnId=turn_of(server.turns(G1), M1))["result"]["thread"]["id"]
    mark = bench.mark()
    server.turn(G2, 16, "PAPA")
    empty = bench.history_check("PAPA", mark, ["PAPA"], ["ALPHA", "OSCAR"])
    bench.check("Q5", ok and empty, f"inherited turn ids preserved={same}; fork of a fork before inherited M2 and M1 works")
    server.close()

    bench.section("q6_model_on_fork")
    server = Server("other-model")
    server.resume(P)
    child = server.fork(P, beforeTurnId=turn_of(listed, M2), model=OTHER_MODEL)["result"]["thread"]["id"]
    mark = bench.mark()
    server.turn(child, 17, "QUEBEC")
    ok = bench.history_check("QUEBEC", mark, ["ALPHA", "QUEBEC"], GONE)
    used = bench.request_with("QUEBEC", mark)["model"]
    server.close()
    mark = bench.mark()
    server = Server("other-model-resumed")
    resumed = server.resume(child)
    server.turn(child, 18, "ROMEO")
    bench.note("model after thread/resume without a model", model=bench.request_with("ROMEO", mark)["model"])
    server.close()
    bench.check("Q6", ok and used == OTHER_MODEL, f"thread/fork {{model: {OTHER_MODEL}}}: provider saw {used}")

    bench.section("q7_steered")
    server = Server("steer")
    T = server.start()
    first = server.turn(T, 1, "ALPHA")
    running = server.turn_start(T, command_id(2), "msg-BRAVO SLOW")
    time.sleep(1)
    server.ok("turn/steer", {"threadId": T, "expectedTurnId": running, "clientUserMessageId": command_id(3),
                             "input": [{"type": "text", "text": "msg-CHARLIE", "text_elements": []}]})
    server.finished(running)
    listed_t = server.turns(T, record=True)
    same_turn = turn_of(listed_t, command_id(3)) == running == turn_of(listed_t, command_id(2))
    child = server.fork(T, beforeTurnId=turn_of(listed_t, command_id(3)))["result"]["thread"]["id"]
    mark = bench.mark()
    server.turn(child, 4, "DELTA")
    ok = bench.history_check("DELTA", mark, ["ALPHA", "DELTA"], ["BRAVO", "CHARLIE"])
    bench.verdict("Q7", "PARTIAL", f"steered message shares the turn id of M2 (same_turn={same_turn}); a cut by it also drops M2 and its work ({ok})")
    server.close()

    bench.section("q8_compaction")
    flags = {}
    for history in ("paginated", "legacy"):
        extra = {"historyMode": "legacy"} if history == "legacy" else {}
        server, C, ids = new_thread(f"compact-{history}", **extra)
        mark = bench.mark()
        server.ok("thread/compact/start", {"threadId": C})
        server.proc.wait(lambda f: f.get("method") == "turn/completed", 40, "compaction turn", record=False)
        bench.note("compaction request sent to the provider", requests=len(bench.mock.requests) - mark)
        fourth = server.turn(C, 4, "DELTA")
        after = server.turns(C, record=True)
        mark = bench.mark()
        server.turn(C, 5, "ECHO")
        bench.history_check("ECHO", mark, ["SUMMARY", "ECHO"], ["ANSWER-CHARLIE"])
        reply = server.fork(C, beforeTurnId=ids[1])
        if "result" in reply:
            child = reply["result"]["thread"]["id"]
            mark = bench.mark()
            server.turn(child, 6, "FOXTROT")
            flags[f"{history} fork before M2"] = bench.history_check(
                "FOXTROT", mark, ["ALPHA", "FOXTROT"], ["BRAVO", "CHARLIE", "DELTA", "SUMMARY"])
        else:
            flags[f"{history} fork before M2"] = reply["error"]["message"]
        reply = server.fork(C, beforeTurnId=fourth)
        if "result" in reply:
            child = reply["result"]["thread"]["id"]
            mark = bench.mark()
            server.turn(child, 7, "GOLF")
            flags[f"{history} fork before first turn after compaction"] = bench.history_check(
                "GOLF", mark, ["SUMMARY", "GOLF"], ["DELTA", "ECHO"])
        if history == "paginated":
            reply = server.call("thread/revert", {"threadId": C, "beforeTurnId": ids[1]})
            if "result" in reply:
                mark = bench.mark()
                server.turn(C, 8, "HOTEL")
                flags["revert before M2"] = bench.history_check(
                    "HOTEL", mark, ["ALPHA", "HOTEL"], ["BRAVO", "CHARLIE", "DELTA", "ECHO", "SUMMARY"])
            else:
                flags["revert before M2"] = reply["error"]["message"]
        server.close()
    bench.check("Q8", all(v is True for v in flags.values()), f"cuts around a manual compaction: {flags}")
finally:
    bench.finish()
