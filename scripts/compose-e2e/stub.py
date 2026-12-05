"""Заглушка провайдера для сквозной проверки compose-установки: только stdlib.

Говорит на трёх протоколах: Anthropic Messages (`…/messages`), OpenAI Responses
(`…/responses`) и OpenAI Chat Completions (`…/chat/completions`). Ответ зависит только
от последнего ввода пользователя: на `msg-BRAVO` модель отвечает `ANSWER-BRAVO`.

Директивы в тексте ввода:

    CALL[<regex имени>]{"json": "аргументы"}ENDCALL  один раз вызвать инструмент и вернуть
        его результат ответом «TOOLRESULT: …»;
    CALL[!<пространство>|<имя>]{…}ENDCALL  то же без проверки списка инструментов
        (отложенные инструменты Claude Code и Codex);
    NAP=<секунды>  задержать ответ, чтобы остановить сессию посреди хода.

Заглушка служит и мёртвым прокси: всё, что CLI пытается отправить мимо провайдера,
получает отказ и пишется в журнал строкой «refused». `GET /healthz` — готовность.
"""

import gzip
import json
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = 8090
CALL = re.compile(r"CALL\[([^\]]+)\](\{.*?\})ENDCALL", re.S)
NAP = re.compile(r"NAP=(\d+)")
WORD = re.compile(r"\bmsg-([A-Z]+)\b")
REMINDER = re.compile(r"<system-reminder>.*?</system-reminder>", re.S)
LOCK = threading.Lock()
SERVED = 0


def log(**entry):
    print(json.dumps(entry, ensure_ascii=False), flush=True)


def block_text(content):
    """Видимый текст одного сообщения любого из трёх протоколов."""
    if isinstance(content, str):
        return content
    out = []
    for block in content or []:
        if not isinstance(block, dict):
            out.append(str(block))
        elif "text" in block:
            out.append(block["text"])
    return "\n".join(out)


def flat(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return " ".join(
            flat(c.get("text") or c.get("content") or "") if isinstance(c, dict) else str(c)
            for c in content
        )
    return json.dumps(content, ensure_ascii=False)


def steps(path, body):
    """Последовательность ('user', текст) и ('result', текст) в порядке истории."""
    out = []
    if path.endswith("/responses"):
        for item in body.get("input") or []:
            kind = item.get("type", "message")
            if kind == "message" and item.get("role") == "user":
                out.append(("user", block_text(item.get("content"))))
            elif kind.endswith("_output"):
                out.append(("result", flat(item.get("output", item.get("tools")))))
        return out
    for message in body.get("messages") or []:
        content = message.get("content")
        if message.get("role") == "tool":
            out.append(("result", flat(content)))
        elif message.get("role") == "user":
            if isinstance(content, list):
                for block in content:
                    if isinstance(block, dict) and block.get("type") == "tool_result":
                        prefix = "[is_error] " if block.get("is_error") else ""
                        out.append(("result", prefix + flat(block.get("content"))))
                text = block_text(
                    [b for b in content if isinstance(b, dict) and b.get("type") == "text"]
                )
            else:
                text = content or ""
            if text:
                out.append(("user", text))
    return out


def tool_names(path, body):
    """[(пространство | None, имя)] инструментов запроса любого из трёх протоколов."""
    out = []
    for tool in body.get("tools") or []:
        if tool.get("type") == "namespace":
            out += [(tool.get("name"), inner.get("name")) for inner in tool.get("tools") or []]
        elif path.endswith("/chat/completions"):
            out.append((None, tool.get("function", {}).get("name")))
        else:
            out.append((None, tool.get("name") or tool.get("type")))
    return out


def plan(path, body):
    """(действие, задержка). Действие: ('text', строка) или ('call', ns, имя, аргументы)."""
    seq = steps(path, body)
    asked = None
    for index, (kind, text) in enumerate(seq):
        if kind == "user" and (CALL.search(text) or NAP.search(text) or WORD.search(REMINDER.sub("", text))):
            asked = index
    if asked is None:
        return ("text", "ANSWER-NONE"), 0
    said = REMINDER.sub("", seq[asked][1])
    done = [text for kind, text in seq[asked + 1 :] if kind == "result"]
    nap = NAP.search(said)
    delay = int(nap.group(1)) if nap and not done else 0
    words = WORD.findall(said)
    plain = ("text", f"ANSWER-{words[-1]}" if words else "ANSWER-NONE")
    call = CALL.search(said)
    if not call:
        return plain, delay
    if done:
        return ("text", "TOOLRESULT: " + done[-1][:1500]), delay
    names = tool_names(path, body)
    if not names:
        # Служебные запросы CLI (заголовок сессии, проверка) идут без инструментов.
        return plain, delay
    if call.group(1).startswith("!"):
        namespace, _, name = call.group(1)[1:].rpartition("|")
        return ("call", namespace or None, name, json.loads(call.group(2))), delay
    for namespace, name in names:
        if name and re.fullmatch(call.group(1), name):
            return ("call", namespace, name, json.loads(call.group(2))), delay
    return ("text", "NOTOOL; offered: " + ", ".join(str(n) for _, n in names)), delay


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply_json(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.send_header("connection", "close")
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)
        self.close_connection = True

    def refuse(self, what):
        log(refused=what)
        self.reply_json(403, {"error": "no outside network in the test"})

    def do_CONNECT(self):
        self.refuse(f"CONNECT {self.path}")

    def do_HEAD(self):
        self.reply_json(200, {})

    def do_GET(self):
        if self.path == "/healthz":
            return self.reply_json(200, {"ok": True})
        if self.path.startswith("http"):
            return self.refuse(f"GET {self.path.split('?')[0]}")
        self.reply_json(404, {"error": {"message": "not found"}})

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        if self.headers.get("content-encoding") == "gzip":
            raw = gzip.decompress(raw)
        if self.path.startswith("http"):
            return self.refuse(f"POST {self.path.split('?')[0]}")
        try:
            body = json.loads(raw)
        except (ValueError, UnicodeDecodeError):
            body = {}
        path = self.path.split("?")[0]
        if path.endswith("/count_tokens"):
            return self.reply_json(200, {"input_tokens": 100})
        if not path.endswith(("/messages", "/responses", "/chat/completions")):
            log(refused=f"POST {path}")
            return self.reply_json(404, {"error": {"message": "not found"}})
        try:
            self.answer(path, body)
        except (BrokenPipeError, ConnectionResetError):
            pass
        self.close_connection = True

    def answer(self, path, body):
        global SERVED
        with LOCK:
            SERVED += 1
            number = SERVED
        action, delay = plan(path, body)
        log(
            turn=path,
            model=body.get("model"),
            action=action[0],
            tool=action[2] if action[0] == "call" else None,
            text=action[1][:60] if action[0] == "text" else None,
            nap=delay,
        )
        model = body.get("model", "")
        if body.get("stream") is False:
            return self.reply_json(
                200,
                {
                    "id": f"msg_stub_{number}",
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [{"type": "text", "text": action[1] if action[0] == "text" else "ok"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 100, "output_tokens": 10},
                },
            )
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("connection", "close")
        self.end_headers()
        if delay:
            self.wfile.flush()
            time.sleep(delay)
        if path.endswith("/messages"):
            self.anthropic(model, action, number)
        elif path.endswith("/responses"):
            self.openai_responses(action, number)
        else:
            self.chat(model, action, number)

    def event(self, data, name=None):
        head = f"event: {name}\n" if name else ""
        self.wfile.write(f"{head}data: {json.dumps(data)}\n\n".encode())
        self.wfile.flush()

    def anthropic(self, model, action, number):
        message = {
            "id": f"msg_stub_{number}",
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [],
            "stop_reason": None,
            "stop_sequence": None,
            "usage": {"input_tokens": 100, "output_tokens": 1},
        }
        self.event({"type": "message_start", "message": message}, "message_start")
        if action[0] == "call":
            _, _, name, args = action
            block = {"type": "tool_use", "id": f"toolu_stub_{number}", "name": name, "input": {}}
            delta = {"type": "input_json_delta", "partial_json": json.dumps(args)}
            stop = "tool_use"
        else:
            block = {"type": "text", "text": ""}
            delta = {"type": "text_delta", "text": action[1]}
            stop = "end_turn"
        self.event({"type": "content_block_start", "index": 0, "content_block": block}, "content_block_start")
        self.event({"type": "content_block_delta", "index": 0, "delta": delta}, "content_block_delta")
        self.event({"type": "content_block_stop", "index": 0}, "content_block_stop")
        self.event(
            {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None},
             "usage": {"output_tokens": 10}},
            "message_delta",
        )
        self.event({"type": "message_stop"}, "message_stop")

    def openai_responses(self, action, number):
        rid = f"resp_stub_{number}"
        self.event({"type": "response.created", "response": {"id": rid}})
        if action[0] == "call":
            _, namespace, name, args = action
            item = {"type": "function_call", "id": f"fc_{number}", "call_id": f"call_stub_{number}",
                    "name": name, "arguments": json.dumps(args)}
            if name == "tool_search":
                # У Codex поиск отложенных инструментов — отдельный вид вызова.
                item = {"type": "tool_search_call", "call_id": f"call_stub_{number}",
                        "execution": "client", "arguments": args}
            if namespace:
                item["namespace"] = namespace
        else:
            mid = f"msg_stub_{number}"
            start = {"type": "message", "id": mid, "role": "assistant", "content": []}
            self.event({"type": "response.output_item.added", "output_index": 0, "item": start})
            self.event({"type": "response.output_text.delta", "item_id": mid, "output_index": 0,
                        "content_index": 0, "delta": action[1]})
            item = dict(start, content=[{"type": "output_text", "text": action[1]}])
        self.event({"type": "response.output_item.done", "output_index": 0, "item": item})
        usage = {"input_tokens": 100, "input_tokens_details": None, "output_tokens": 10,
                 "output_tokens_details": None, "total_tokens": 110}
        self.event({"type": "response.completed", "response": {"id": rid, "usage": usage}})

    def chat(self, model, action, number):
        def chunk(delta, finish=None, **extra):
            self.event({"id": "chatcmpl-stub", "object": "chat.completion.chunk", "created": 1,
                        "model": model, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                        **extra})

        usage = {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}
        chunk({"role": "assistant"})
        if action[0] == "call":
            _, _, name, args = action
            chunk({"tool_calls": [{"index": 0, "id": f"call_stub_{number}", "type": "function",
                                   "function": {"name": name, "arguments": json.dumps(args)}}]})
            chunk({}, "tool_calls", usage=usage)
        else:
            chunk({"content": action[1]})
            chunk({}, "stop", usage=usage)
        self.wfile.write(b"data: [DONE]\n\n")


def main():
    server = ThreadingHTTPServer(("0.0.0.0", PORT), Handler)
    server.daemon_threads = True
    # CLI рвёт CONNECT и долгие ответы сам.
    server.handle_error = lambda request, address: None
    log(listening=PORT)
    server.serve_forever()


if __name__ == "__main__":
    main()
