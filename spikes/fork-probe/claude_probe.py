"""Разрез разговора Claude Code на сообщении N. Запуск как у адаптера canterlot."""

import json
import shutil
import subprocess
import sys
import time
import uuid
from pathlib import Path

from common import Bench, command_id

CLAUDE = shutil.which("claude") or str(Path.home() / ".local/bin/claude")
MODEL, OTHER_MODEL = "claude-sonnet-5-5", "claude-haiku-5-5"
HERE = Path(__file__).resolve().parent

bench = Bench("claude-code")
config = bench.home / ".claude"
config.mkdir()
mcp = bench.root / "mcp.json"
mcp.write_text(json.dumps({"mcpServers": {"canterlot": {"type": "stdio", "command": sys.executable, "args": [str(HERE / "mcp_stub.py")]}}}))
ENV = {
    "CLAUDE_CONFIG_DIR": str(config),
    "ANTHROPIC_BASE_URL": bench.mock.url,
    "ANTHROPIC_API_KEY": "sk-ant-probe-dummy",
    "DISABLE_AUTOUPDATER": "1",
    "CLAUDE_CODE_ENABLE_TODO_TOOLS": "true",
    "CLAUDE_CODE_ENABLE_TASKS": "false",
}


def start(label, session, model=MODEL):
    argv = [
        CLAUDE, "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
        "--include-partial-messages", "--replay-user-messages",
        "--mcp-config", mcp, "--permission-prompt-tool", "mcp__canterlot__approve",
        "--model", model, "--effort", "low", "--strict-mcp-config",
        "--settings", json.dumps({"crossSessionInbound": "refuse", "permissions": {"allow": []}}),
        "--system-prompt-snapshot", "off", "--permission-mode", "bypassPermissions",
        *session,
    ]
    return bench.spawn(argv, label, **ENV)


def user(cid, text):
    return {"type": "user", "uuid": cid, "message": {"role": "user", "content": text}, "parent_tool_use_id": None}


def result(proc, timeout=60):
    frame = proc.wait(lambda f: f.get("type") == "result", timeout, "result", record=False)
    shown = {k: frame.get(k) for k in ("type", "subtype", "is_error", "result", "session_id", "errors") if k in frame}
    bench.write(f"{proc.label}<", shown)
    return frame


def turn(proc, cid, word, extra=""):
    proc.send(user(cid, f"msg-{word}{extra}"))
    return result(proc)


def control(proc, request, timeout=30):
    rid = f"probe-{uuid.uuid4().hex[:8]}"
    proc.send({"type": "control_request", "request_id": rid, "request": request})
    frame = proc.wait(
        lambda f: f.get("type") == "control_response" and f.get("response", {}).get("request_id") == rid,
        timeout,
        "control_response",
    )
    return frame["response"]


def transcript_path(session):
    found = list((config / "projects").glob(f"*/{session}.jsonl"))
    return found[0] if found else None


def entries(session):
    path = transcript_path(session)
    return [json.loads(line) for line in path.read_text().splitlines()] if path else []


def text_of(entry):
    content = (entry.get("message") or {}).get("content", entry.get("content"))
    if isinstance(content, list):
        content = " ".join(b.get("text") or f"[{b.get('type')}]" for b in content)
    if entry.get("type") == "attachment":
        att = entry.get("attachment") or {}
        content = f"{att.get('type')} {att.get('prompt', '')}"
    return str(content or "")[:70]


def chain_view(session):
    rows = []
    for e in entries(session):
        if "uuid" not in e:
            continue
        row = {"type": e.get("type"), "uuid": e["uuid"], "parentUuid": e.get("parentUuid"), "text": text_of(e)}
        for key in ("subtype", "logicalParentUuid", "isCompactSummary", "forkedFrom"):
            if e.get(key):
                row[key] = e[key]
        rows.append(row)
    return rows


def show_transcript(session, label):
    rows = chain_view(session)
    bench.write(f"transcript:{label}", rows)
    for r in rows:
        if r["type"] != "attachment":
            print(f"      {r['type']:<10} {r['uuid'][-6:]} <- {str(r['parentUuid'])[-6:]} {r['text'][:50]!r}")
    return rows


def find(session, cid):
    """Запись транскрипта сообщения: свой uuid или, у влитого, attachment.source_uuid."""
    return next(
        (e for e in entries(session) if e.get("uuid") == cid or (e.get("attachment") or {}).get("source_uuid") == cid),
        None,
    )


def leaf_marks(session):
    return [
        {k: e[k] for k in ("leafUuid", "rewound", "cutUuid", "explicit", "lastPrompt") if k in e}
        for e in entries(session)
        if e.get("type") == "last-prompt"
    ]


def cut_point(session, cid):
    """Сопоставление canterlot: сообщение N -> uuid предыдущей записи цепочки."""
    entry = find(session, cid)
    return entry.get("parentUuid") if entry else None


def fork_args(parent, new, at=None):
    args = ["--resume", parent, "--fork-session", "--session-id", new]
    return args + ["--resume-session-at", at] if at else args


def rewind(proc, target, last_seen=None, **extra):
    """Недокументированный разрез на месте; без last_seen отбросить можно только последний ход."""
    request = {"subtype": "rewind_conversation", "target_message_uuid": target, **extra}
    if last_seen:
        request["last_seen_user_message_uuid"] = last_seen
    response = control(proc, request)
    return response.get("response", response)


def new_session(label, words, model=MODEL, base=1):
    session = str(uuid.uuid4())
    proc = start(label, ["--session-id", session], model)
    for i, word in enumerate(words):
        turn(proc, command_id(base + i), word)
    proc.close()
    return session


M1, M2, M3 = command_id(1), command_id(2), command_id(3)
try:
    bench.note("version", cli=subprocess.check_output([CLAUDE, "--version"], env=bench.env(**ENV)).decode().strip())

    bench.section("q0_source")
    P = new_session("source", ["ALPHA", "BRAVO", "CHARLIE"])
    rows = show_transcript(P, "source")
    bench.note("native ids", session=P, m1=M1, m2=M2, m3=M3, m2_is_transcript_uuid=find(P, M2) is not None,
               m1_parent=cut_point(P, M1), m2_parent=cut_point(P, M2), m3_parent=cut_point(P, M3))
    source_bytes = transcript_path(P).read_bytes()

    # Q1: форк до M2 в режиме stream-json, как запускает canterlot.
    bench.section("q1_fork_before_m2")
    at = cut_point(P, M2)
    F1 = str(uuid.uuid4())
    mark = bench.mark()
    proc = start("fork", fork_args(P, F1, at))
    r = turn(proc, command_id(4), "DELTA")
    ok = bench.history_check("DELTA", mark, ["ALPHA", "DELTA"], ["BRAVO", "CHARLIE"])
    bench.note("fork session", requested=F1, reported=r.get("session_id"))
    show_transcript(F1, "fork")
    bench.check("Q1", ok and r.get("session_id") == F1 and transcript_path(P).read_bytes() == source_bytes,
                "--resume P --fork-session --session-id N --resume-session-at <parentUuid of M2>, stream-json input; source file unchanged")
    proc.kill()  # Q4: первый процесс форка гибнет без штатного конца

    # Q4: тот же форк в новом процессе.
    bench.section("q4_resume_fork")
    mark = bench.mark()
    proc = start("fork-resumed", ["--resume", F1])
    turn(proc, command_id(5), "ECHO")
    ok = bench.history_check("ECHO", mark, ["ALPHA", "DELTA", "ECHO"], ["BRAVO", "CHARLIE"])
    bench.check("Q4", ok, "SIGKILL, then --resume N (no cut flags): the cut holds")
    proc.close()

    bench.section("q4b_fork_killed_before_first_input")
    F1b = str(uuid.uuid4())
    proc = start("fork-idle", fork_args(P, F1b, at))
    time.sleep(4)
    proc.kill()
    bench.note("transcript of a fork that got no input", exists=transcript_path(F1b) is not None)
    proc = start("fork-idle-resume", ["--resume", F1b])
    proc.send(user(command_id(6), "msg-ROMEO"))
    try:
        frame = result(proc, 30)
        bench.note("resume of idle fork", is_error=frame.get("is_error"), errors=frame.get("errors"))
    except (RuntimeError, TimeoutError) as error:
        bench.note("resume of idle fork failed", error=str(error)[-300:])
    proc.kill()

    # Q2: исходная сессия цела.
    bench.section("q2_source_intact")
    mark = bench.mark()
    proc = start("source-resumed", ["--resume", P])
    turn(proc, command_id(7), "FOXTROT")
    ok = bench.history_check("FOXTROT", mark, ["ALPHA", "BRAVO", "CHARLIE", "FOXTROT"], ["DELTA", "ECHO"])
    bench.check("Q2", ok, "--resume P in a new process after the forks: M1-M3 are all there")
    proc.close()

    # Как у canterlot: процесс жив после своих ходов.
    bench.section("q1_q3_on_live_process")
    L = str(uuid.uuid4())
    live = start("live", ["--session-id", L])
    for i, word in enumerate(["ALPHA", "BRAVO", "CHARLIE"]):
        turn(live, command_id(i + 1), word)
    mark = bench.mark()
    side = start("fork-of-live", fork_args(L, str(uuid.uuid4()), cut_point(L, M2)))
    turn(side, command_id(8), "DELTA")
    side_ok = bench.history_check("DELTA", mark, ["ALPHA", "DELTA"], ["BRAVO", "CHARLIE"])
    side.close()
    response = rewind(live, M2, M3)
    mark = bench.mark()
    turn(live, command_id(9), "ECHO")
    live_ok = bench.history_check("ECHO", mark, ["ALPHA", "ECHO"], ["BRAVO", "CHARLIE", "DELTA"])
    bench.note("fork while the source process is alive; rewind in the same process", fork_ok=side_ok,
               rewound=response.get("rewound"), rewind_ok=live_ok)
    live.close()

    # Q3a: разрез на месте недокументированным control_request.
    def rewound_session(how):
        session = new_session(f"rw-{how}-source", ["ALPHA", "BRAVO", "CHARLIE"])
        proc = start(f"rw-{how}", ["--resume", session])
        return session, proc, rewind(proc, M2, M3)

    def after_restart(session, word, n, kept, gone, label):
        mark = bench.mark()
        proc = start(label, ["--resume", session])
        turn(proc, command_id(n), word)
        ok = bench.history_check(word, mark, [*kept, word], gone)
        proc.close()
        return ok

    gone = ["BRAVO", "CHARLIE"]
    bench.section("q3_rewind_needs_last_seen")
    S0 = new_session("rw-noseen-source", ["ALPHA", "BRAVO", "CHARLIE"])
    proc = start("rw-noseen", ["--resume", S0])
    bench.note("rewind to M2 without last_seen_user_message_uuid", response=rewind(proc, M2))
    bench.note("rewind to M2 with last_seen = M2 (client did not see M3)", response=rewind(proc, M2, M2))
    proc.close()

    bench.section("q3a_rewind_then_kill_or_eof_without_input")
    S, proc, response = rewound_session("kill")
    bench.note("rewind response", response=response)
    bench.note("leaf marks before the kill", marks=leaf_marks(S))
    proc.kill()
    idle_kill = after_restart(S, "DELTA", 8, ["ALPHA"], gone, "rw-kill-restart")
    show_transcript(S, "rewind-killed-idle")
    S, proc, response = rewound_session("eof")
    proc.close()
    bench.note("leaf marks after a clean exit", marks=leaf_marks(S))
    idle_eof = after_restart(S, "DELTA", 8, ["ALPHA"], gone, "rw-eof-restart")
    bench.note("durable without new input", after_sigkill=idle_kill, after_clean_exit=idle_eof)

    bench.section("q3b_rewind_then_input_then_kill")
    S2, proc, response = rewound_session("input")
    tail = [e for e in entries(S2) if e.get("type") == "assistant"][-1]["uuid"]
    mark = bench.mark()
    turn(proc, command_id(8), "DELTA")
    now_ok = bench.history_check("DELTA", mark, ["ALPHA", "DELTA"], gone)
    proc.kill()
    later_ok = after_restart(S2, "ECHO", 9, ["ALPHA", "DELTA"], gone, "rw-input-restart")
    show_transcript(S2, "rewound")
    bench.note("leaf marks", marks=leaf_marks(S2))
    old = {e.get("uuid") for e in entries(S2)}
    kept_in_file = M2 in old and M3 in old
    mark = bench.mark()
    proc = start("undo", ["--resume", S2, "--resume-session-at", tail])
    proc.send(user(command_id(10), "msg-GOLF"))
    try:
        frame = result(proc, 30)
        undo = {"is_error": frame.get("is_error"), "errors": frame.get("errors"), "result": frame.get("result")}
    except (RuntimeError, TimeoutError) as error:
        undo = {"failed": str(error)[-300:]}
    bench.note("--resume-session-at <old M3 answer> after the rewind", **undo)
    proc.kill()
    lost = "No message found" in str(undo.get("errors"))
    bench.check("Q3", bool(response.get("rewound")) and now_ok and later_ok and kept_in_file and lost,
                f"control_request rewind_conversation{{target_message_uuid: M2, last_seen_user_message_uuid: M3}}: same session id; durable after SIGKILL once a new input is sent "
                f"(without input: SIGKILL={idle_kill}, clean exit={idle_eof}); old entries stay in the file, but --resume-session-at <old uuid> no longer finds them")

    bench.section("q3c_resume_session_at_without_fork")
    outcome = {}
    for how, n in (("sigkill", 0), ("clean_exit", 1)):
        S3 = new_session(f"trunc-{how}-source", ["ALPHA", "BRAVO", "CHARLIE"])
        proc = start(f"trunc-{how}", ["--resume", S3, "--resume-session-at", cut_point(S3, M2)])
        mark = bench.mark()
        turn(proc, command_id(8), "DELTA")
        now_ok = bench.history_check("DELTA", mark, ["ALPHA", "DELTA"], gone)
        proc.kill() if how == "sigkill" else proc.close()
        bench.note(f"leaf marks after {how}", marks=leaf_marks(S3))
        later = after_restart(S3, "ECHO", 9, ["ALPHA", "DELTA"], gone, f"trunc-{how}-restart")
        outcome[how] = {"cut_now": now_ok, "cut_holds_after_restart": later}
    bench.note("--resume-session-at without --fork-session", **outcome)
    S3 = new_session("trunc-idle-source", ["ALPHA", "BRAVO", "CHARLIE"])
    proc = start("trunc-idle", ["--resume", S3, "--resume-session-at", cut_point(S3, M2)])
    time.sleep(4)
    proc.close()
    came_back = after_restart(S3, "DELTA", 8, ["ALPHA", "BRAVO", "CHARLIE"], [], "trunc-idle-restart")
    bench.note("flag without fork, no input, clean exit: old history comes back", came_back=came_back)

    bench.section("q3d_drops_turn_guard")
    S4 = new_session("guard-source", ["ALPHA", "BRAVO", "CHARLIE"])
    proc = start("guard", ["--resume", S4, "--resume-session-at", cut_point(S4, M2), "--resume-drops-turn", M2])
    proc.send(user(command_id(8), "msg-DELTA"))
    try:
        frame = result(proc, 30)
        guard = {"is_error": frame.get("is_error"), "errors": frame.get("errors")}
    except (RuntimeError, TimeoutError) as error:
        guard = {"failed": str(error)[-400:]}
    bench.note("--resume-drops-turn M2 while M2 and M3 are discarded", **guard)
    proc.kill()

    # Q5: разрез форка перед унаследованным сообщением.
    bench.section("q5_fork_of_fork")
    G0 = str(uuid.uuid4())
    proc = start("gen1", fork_args(P, G0, cut_point(P, M3)))
    turn(proc, command_id(11), "HOTEL")
    proc.close()
    inherited = [e["uuid"] for e in entries(G0) if e.get("type") == "user"]
    bench.note("user uuids in the fork transcript", uuids=inherited, preserved=inherited[:2] == [M1, M2])
    show_transcript(G0, "gen1")
    G1 = str(uuid.uuid4())
    mark = bench.mark()
    proc = start("gen2", fork_args(G0, G1, cut_point(G0, M2)))
    turn(proc, command_id(12), "INDIA")
    ok = bench.history_check("INDIA", mark, ["ALPHA", "INDIA"], ["BRAVO", "CHARLIE", "HOTEL"])
    proc.close()
    first_parent = cut_point(G1, M1)
    bench.note("entry before M1", parent=first_parent, entry=next((r for r in chain_view(G1) if r["uuid"] == first_parent), None))
    empty_ok = False
    G2 = str(uuid.uuid4())
    if first_parent:
        args = fork_args(G1, G2, first_parent)
    else:
        args = ["--session-id", G2]
        bench.note("M1 has no parent: an empty history is just a new session")
    mark = bench.mark()
    proc = start("gen3", args)
    turn(proc, command_id(13), "JULIETT")
    empty_ok = bench.history_check("JULIETT", mark, ["JULIETT"], ["ALPHA", "BRAVO", "INDIA"])
    proc.close()
    proc = start("rw-first", ["--resume", G1])
    response = rewind(proc, M1, command_id(12))
    mark = bench.mark()
    turn(proc, command_id(14), "KILO")
    rw_empty = bench.history_check("KILO", mark, ["KILO"], ["ALPHA", "INDIA"])
    bench.note("rewind_conversation to M1 (in place, empty history)", response=response, ok=rw_empty)
    proc.close()
    bench.check("Q5", ok and empty_ok and inherited[:2] == [M1, M2], "inherited uuids are preserved; cut before inherited M2 works; before M1 = new session")

    # Q6: другая модель на форке.
    bench.section("q6_model_on_fork")
    H = str(uuid.uuid4())
    mark = bench.mark()
    proc = start("other-model", fork_args(P, H, cut_point(P, M2)), OTHER_MODEL)
    turn(proc, command_id(15), "LIMA")
    ok = bench.history_check("LIMA", mark, ["ALPHA", "LIMA"], ["BRAVO", "CHARLIE"])
    models = {e["model"] for e in bench.mock.requests[mark:]}
    bench.note("models seen by the provider", models=sorted(models))
    bench.check("Q6", ok and bench.request_with("LIMA", mark)["model"] == OTHER_MODEL, f"--model {OTHER_MODEL} on the fork")
    proc.close()

    # Q7: сообщение, влитое в идущий ход (send-now = ещё один user-кадр).
    bench.section("q7_steered")
    T = str(uuid.uuid4())
    proc = start("steer", ["--session-id", T])
    turn(proc, command_id(1), "ALPHA")
    proc.send(user(command_id(2), "msg-BRAVO RUNTOOL"))
    proc.wait(lambda f: f.get("type") == "assistant" and "tool_use" in json.dumps(f), 30, "tool_use", record=False)
    time.sleep(0.5)
    steered = command_id(3)
    proc.send(user(steered, "msg-CHARLIE"))
    result(proc)
    proc.close()
    rows = show_transcript(T, "steered")
    entry = find(T, steered)
    bench.note("how the steered message is recorded", type=entry and entry.get("type"), uuid=entry and entry.get("uuid"),
               is_command_id=bool(entry and entry.get("uuid") == steered),
               source_uuid=entry and (entry.get("attachment") or {}).get("source_uuid"),
               parentUuid=entry and entry.get("parentUuid"))
    N = str(uuid.uuid4())
    mark = bench.mark()
    proc = start("steer-fork", fork_args(T, N, cut_point(T, steered)))
    turn(proc, command_id(5), "ECHO")
    fork_ok = bench.history_check("ECHO", mark, ["ALPHA", "ECHO"], ["CHARLIE"])
    proc.close()
    proc = start("steer-rewind", ["--resume", T])
    bench.note("rewind_conversation to the steered command_id", response=rewind(proc, steered, steered))
    mark = bench.mark()
    turn(proc, command_id(4), "DELTA")
    entry = bench.request_with("DELTA", mark)
    bench.show_request(entry)
    rewound_ok = "msg-BRAVO" in entry["raw_history"] and "msg-CHARLIE" not in entry["raw_history"]
    bench.note("after rewind_conversation to the steered message: turn 2 is kept up to it", ok=rewound_ok)
    proc.close()
    bench.check("Q7", fork_ok and rewound_ok,
                "steered message is an attachment (source_uuid=command_id) inside turn 2; cut at it keeps turn 2 up to the tool result")

    # Q8: разрез перед сообщением, которое предшествует сжатию.
    bench.section("q8_compaction")
    C = str(uuid.uuid4())
    proc = start("compact", ["--session-id", C])
    for i, word in enumerate(["ALPHA", "BRAVO", "CHARLIE"]):
        turn(proc, command_id(i + 1), word)
    proc.send(user(str(uuid.uuid4()), "/compact"))
    proc.wait(lambda f: f.get("type") == "system" and f.get("subtype") == "compact_boundary", 60, "compact_boundary")
    result(proc)
    turn(proc, command_id(4), "DELTA")
    proc.close()
    show_transcript(C, "compacted")
    at = cut_point(C, M2)
    N = str(uuid.uuid4())
    mark = bench.mark()
    proc = start("compact-fork", fork_args(C, N, at))
    proc.send(user(command_id(5), "msg-ECHO"))
    try:
        frame = result(proc, 30)
        flag_ok = not frame.get("is_error")
        bench.note("fork before M2 (behind compaction) by flag", is_error=frame.get("is_error"), errors=frame.get("errors"))
        if flag_ok:
            flag_ok = bench.history_check("ECHO", mark, ["ALPHA", "ECHO"], ["BRAVO", "CHARLIE", "DELTA", "SUMMARY"])
    except (RuntimeError, TimeoutError) as error:
        flag_ok = False
        bench.note("fork before M2 (behind compaction) by flag failed", error=str(error)[-300:])
    proc.kill()
    rw = {}
    for label, extra in (("plain", {}), ("behind", {"allow_target_behind_compaction": True, "allow_summarized_target": True})):
        copy = str(uuid.uuid4())
        proc = start(f"copy-{label}", fork_args(C, copy))
        turn(proc, command_id(6), "FOXTROT")
        response = rewind(proc, M2, command_id(6), **extra)
        rw[label] = response.get("reason") or response.get("rewound")
        bench.note(f"rewind_conversation behind compaction ({label})", response=response)
        if response.get("rewound"):
            mark = bench.mark()
            turn(proc, command_id(7), "GOLF")
            rw[label + "_history_ok"] = bench.history_check("GOLF", mark, ["ALPHA", "GOLF"], ["BRAVO", "CHARLIE", "DELTA"])
        proc.close()
    # Разрез после сжатия: перед DELTA, первым сообщением за границей, и перед следующим.
    proc = start("compact-more", ["--resume", C])
    turn(proc, command_id(9), "SIERRA")
    proc.close()
    post = {}
    for label, target, has, lacks in (
        ("first_after_boundary", command_id(4), ["SUMMARY"], ["DELTA", "SIERRA"]),
        ("second_after_boundary", command_id(9), ["SUMMARY", "DELTA"], ["SIERRA"]),
    ):
        at = cut_point(C, target)
        bench.note(f"cut point {label}", entry=next((r for r in chain_view(C) if r["uuid"] == at), None))
        mark = bench.mark()
        proc = start(f"after-compact-{label}", fork_args(C, str(uuid.uuid4()), at))
        proc.send(user(command_id(8), "msg-HOTEL"))
        try:
            frame = result(proc, 30)
            if frame.get("is_error"):
                post[label] = frame.get("errors")
            elif len(bench.mock.requests) == mark:
                post[label] = f"no provider request, result: {frame.get('result')!r}"
            else:
                post[label] = bench.history_check("HOTEL", mark, [*has, "HOTEL"], lacks)
        except (RuntimeError, TimeoutError) as error:
            post[label] = str(error)[-300:]
        proc.kill()
    # Тот же разрез по ближайшей записи user/assistant вместо вложения.
    rows = chain_view(C)
    by_id = {r["uuid"]: r for r in rows}
    at = cut_point(C, command_id(4))
    while at and by_id[at]["type"] not in ("user", "assistant"):
        at = by_id[at]["parentUuid"]
    bench.note("nearest user/assistant entry before DELTA", entry=by_id.get(at))
    mark = bench.mark()
    proc = start("after-compact-nearest", fork_args(C, str(uuid.uuid4()), at))
    proc.send(user(command_id(10), "msg-TANGO"))
    frame = result(proc, 30)
    post["first_by_nearest_message"] = (
        bench.history_check("TANGO", mark, ["SUMMARY", "TANGO"], ["DELTA", "SIERRA"])
        if len(bench.mock.requests) > mark
        else f"no provider request, result: {frame.get('result')!r}, errors: {frame.get('errors')}"
    )
    proc.kill()
    bench.note("fork cut after the compaction boundary", **post)
    bench.verdict("Q8", "PASS" if flag_ok else "PARTIAL" if True in post.values() else "FAIL",
                  f"behind compaction by flag: {flag_ok}; rewind_conversation: {rw}; after compaction: {post}")
finally:
    bench.finish()
