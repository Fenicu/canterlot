"""Заглушка провайдера для пробы в compose: mock.py из fork-probe плюс вызовы инструментов.

Директивы в тексте сообщения пользователя:

    CALL[<regex имени>]{"json": "аргументы"}ENDCALL  — один раз вызвать инструмент и
        вернуть его результат ответом «TOOLRESULT: …»;
    CALL[!<пространство>|<имя>]{…}ENDCALL  — то же без проверки списка инструментов
        (отложенные инструменты Claude Code и Codex);
    NAP=<секунды>  — задержать ответ (для прерывания).

Без директив отвечает как mock.py. Всё, что CLI шлёт мимо провайдера (заглушка
стоит прокси), получает отказ и пишется в журнал строкой «refused».
"""

import json
import re
import sys
import threading
import time
from http.server import ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "fork-probe"))
import mock  # noqa: E402

CALL = re.compile(r"CALL\[([^\]]+)\](\{.*?\})ENDCALL", re.S)
NAP = re.compile(r"NAP=(\d+)")


def listen_everywhere(_address, handler):
    return ThreadingHTTPServer(("0.0.0.0", 8090), handler)


mock.ThreadingHTTPServer = listen_everywhere
stub = mock.Mock("/tmp/requests.jsonl")
Base = stub.server.RequestHandlerClass


def tool_names(path, body):
    """[(namespace | None, имя)] инструментов запроса любого из трёх протоколов."""
    out = []
    for tool in body.get("tools") or []:
        if tool.get("type") == "namespace":
            out += [(tool.get("name"), inner.get("name")) for inner in tool.get("tools") or []]
        elif path.endswith("/chat/completions"):
            out.append((None, tool.get("function", {}).get("name")))
        else:
            out.append((None, tool.get("name") or tool.get("type")))
    return out


def flat(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return " ".join(flat(c.get("text") or c.get("content") or "") if isinstance(c, dict) else str(c) for c in content)
    return json.dumps(content)


def steps(path, body):
    """Последовательность ('user', текст) и ('result', текст) в порядке истории."""
    out = []
    if path.endswith("/responses"):
        for item in body.get("input") or []:
            kind = item.get("type", "message")
            if kind == "message" and item.get("role") == "user":
                out.append(("user", mock.block_text(item.get("content"))))
            elif kind.endswith("_output"):
                out.append(("result", flat(item.get("output", item.get("tools")))))
        return out
    for message in body.get("messages") or []:
        content = message.get("content")
        if message.get("role") == "tool":
            out.append(("result", flat(content)))
        elif message.get("role") == "user":
            results = [b for b in content if isinstance(b, dict) and b.get("type") == "tool_result"] if isinstance(content, list) else []
            for block in results:
                out.append(("result", ("[is_error] " if block.get("is_error") else "") + flat(block.get("content"))))
            text = mock.block_text([b for b in content if b.get("type") == "text"] if isinstance(content, list) else content)
            if text:
                out.append(("user", text))
    return out


def plan(path, body):
    """('call', ns, имя, аргументы) | ('text', строка) | None, и задержка."""
    seq = steps(path, body)
    asked = None
    for index, (kind, text) in enumerate(seq):
        if kind == "user" and (CALL.search(text) or NAP.search(text) or "msg-" in text):
            asked = index
    if asked is None:
        return None, 0
    said = seq[asked][1]
    done = [text for kind, text in seq[asked + 1 :] if kind == "result"]
    nap = NAP.search(said)
    delay = int(nap.group(1)) if nap and not done else 0
    call = CALL.search(said)
    if not call:
        return None, delay
    names = tool_names(path, body)
    if done:
        return ("text", "TOOLRESULT: " + done[-1][:1200]), delay
    if call.group(1).startswith("!") and names:
        # Инструмент не в списке запроса (отложенный): «!пространство|имя».
        namespace, _, name = call.group(1)[1:].rpartition("|")
        return ("call", namespace or None, name, json.loads(call.group(2))), delay
    for namespace, name in names:
        if name and re.fullmatch(call.group(1), name):
            return ("call", namespace, name, json.loads(call.group(2))), delay
    if names:
        return ("text", "NOTOOL; offered: " + ", ".join(str(n) for _, n in names)), delay
    return None, delay


seen_tools = set()
lock = threading.Lock()


class Handler(Base):
    def stream(self, path, body, turns):
        names = tool_names(path, body)
        key = (path, tuple(names))
        with lock:
            fresh = key not in seen_tools
            seen_tools.add(key)
        if fresh:
            print(json.dumps({"request": path, "model": body.get("model"), "tools": [f"{ns or ''}{n}" for ns, n in names]}), flush=True)
        action, delay = plan(path, body)
        print(json.dumps({"turn": path, "action": action[0] if action else None, "nap": delay,
                          "tool": action[2] if action and action[0] == "call" else None}), flush=True)
        if delay:
            time.sleep(delay)
        if action is None or body.get("stream") is False:
            return super().stream(path, body, turns)
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("connection", "close")
        self.end_headers()
        number = len(stub.requests)
        if path.endswith("/messages"):
            self.say_anthropic(body.get("model", ""), action, number)
        elif path.endswith("/responses"):
            self.say_responses(action, number)
        else:
            self.say_chat(body.get("model", ""), action, number)

    def say_anthropic(self, model, action, number):
        if action[0] == "text":
            return self.anthropic(model, action[1], False, False, number)
        _, _, name, args = action
        self.event({"type": "message_start", "message": {
            "id": f"msg_stub_{number}", "type": "message", "role": "assistant", "model": model, "content": [],
            "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 100, "output_tokens": 1}}}, "message_start")
        self.event({"type": "content_block_start", "index": 0, "content_block": {
            "type": "tool_use", "id": f"toolu_stub_{number}", "name": name, "input": {}}}, "content_block_start")
        self.event({"type": "content_block_delta", "index": 0, "delta": {
            "type": "input_json_delta", "partial_json": json.dumps(args)}}, "content_block_delta")
        self.event({"type": "content_block_stop", "index": 0}, "content_block_stop")
        self.event({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": None},
                    "usage": {"output_tokens": 10}}, "message_delta")
        self.event({"type": "message_stop"}, "message_stop")

    def say_responses(self, action, number):
        if action[0] == "text":
            return self.openai_responses("", action[1], False, number)
        _, namespace, name, args = action
        rid = f"resp_stub_{number}"
        self.event({"type": "response.created", "response": {"id": rid}})
        item = {"type": "function_call", "id": f"fc_{number}", "call_id": f"call_stub_{number}",
                "name": name, "arguments": json.dumps(args)}
        if name == "tool_search":
            # У Codex поиск отложенных инструментов — отдельный вид вызова.
            item = {"type": "tool_search_call", "call_id": f"call_stub_{number}", "execution": "client", "arguments": args}
        if namespace:
            item["namespace"] = namespace
        self.event({"type": "response.output_item.done", "output_index": 0, "item": item})
        self.event({"type": "response.completed", "response": {"id": rid, "usage": {
            "input_tokens": 100, "input_tokens_details": None, "output_tokens": 10,
            "output_tokens_details": None, "total_tokens": 110}}})

    def say_chat(self, model, action, number):
        if action[0] == "text":
            return self.chat(model, action[1], False)
        _, _, name, args = action

        def chunk(delta, finish=None, **extra):
            self.event({"id": "chatcmpl-stub", "object": "chat.completion.chunk", "created": 1, "model": model,
                        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}], **extra})

        chunk({"role": "assistant"})
        chunk({"tool_calls": [{"index": 0, "id": f"call_stub_{number}", "type": "function",
                               "function": {"name": name, "arguments": json.dumps(args)}}]})
        chunk({}, "tool_calls", usage={"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110})
        self.wfile.write(b"data: [DONE]\n\n")


stub.server.RequestHandlerClass = Handler
print("stub listening on 8090", flush=True)

reported = 0
while True:
    time.sleep(1)
    for line in stub.refused[reported:]:
        print(json.dumps({"refused": line}), flush=True)
    reported = len(stub.refused)
