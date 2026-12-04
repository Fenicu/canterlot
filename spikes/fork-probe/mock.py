"""Заглушка провайдера для пробы разреза разговора: только loopback и stdlib.

Говорит на трёх протоколах: Anthropic Messages, OpenAI Responses и OpenAI Chat
Completions. Сохраняет тело каждого запроса: по нему видно, какую историю CLI
отдал модели. Ответ зависит только от последнего ввода пользователя: на слово
ALPHA модель отвечает ANSWER-ALPHA. SLOW растягивает ответ, RUNTOOL (только
Anthropic) один раз зовёт Bash `sleep 3`, чтобы было куда влить сообщение.

Заглушка же служит мёртвым прокси: всё, что CLI пытается отправить наружу,
получает отказ и попадает в список `refused`.
"""

import json
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

WORDS = (
    "ALPHA BRAVO CHARLIE DELTA ECHO FOXTROT GOLF HOTEL INDIA JULIETT KILO LIMA "
    "MIKE NOVEMBER OSCAR PAPA QUEBEC ROMEO SIERRA TANGO"
).split()
WORD = re.compile(r"\bmsg-(" + "|".join(WORDS) + r")\b")
SUMMARY = "COMPACT-SUMMARY of the earlier conversation."
REMINDER = re.compile(r"<system-reminder>.*?</system-reminder>", re.S)
WRAPPED = re.compile(
    r"<(environment_context|permissions instructions|permissions_instructions|"
    r"user_instructions|skills_instructions|recommended_plugins|collaboration_mode)>.*?</\1>",
    re.S,
)


def block_text(content):
    """Видимый текст одного сообщения любого из трёх протоколов."""
    if isinstance(content, str):
        return content
    out = []
    for block in content or []:
        kind = block.get("type")
        if "text" in block:
            out.append(block["text"])
        elif kind == "tool_use":
            out.append(f"[tool_use {block.get('name')}]")
        elif kind == "tool_result":
            out.append("[tool_result]")
        else:
            out.append(f"[{kind}]")
    return "\n".join(out)


def history(path, body):
    """Список (роль, текст) в том порядке, в каком его увидела модель."""
    out = []
    if path.endswith("/responses"):
        for item in body.get("input") or []:
            kind = item.get("type", "message")
            if kind == "message":
                out.append((item.get("role"), block_text(item.get("content"))))
            else:
                out.append((kind, str(item.get("name") or "")))
        return out
    for message in body.get("messages") or []:
        text = block_text(message.get("content"))
        for call in message.get("tool_calls") or []:
            text += f"[tool_call {call.get('function', {}).get('name')}]"
        out.append((message.get("role"), text))
    return out


def trim(role, text):
    """Убрать из доказательства системные промпты и служебные вставки CLI."""
    if role in ("system", "developer"):
        return f"[{role} prompt, {len(text)} chars]"
    text = REMINDER.sub("[system-reminder]", text)
    text = WRAPPED.sub(lambda m: f"[{m.group(1)}]", text)
    text = text.strip()
    if len(text) <= 240:
        return text
    return f"{text[:140]} …[{len(text)} chars]… {text[-80:]}"


def is_summary_request(turns):
    last = next((t for r, t in reversed(turns) if r == "user"), "")
    if last.lstrip().startswith("<conversation>"):  # Pi сворачивает историю в один ввод
        return True
    low = REMINDER.sub("", last).lower()
    return not WORD.search(last) and ("summar" in low or "compact" in low)


class Mock:
    def __init__(self, log_path):
        self.log_path = log_path
        self.requests = []
        self.refused = []
        self.lock = threading.Lock()
        mock = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def do_CONNECT(self):
                mock.refused.append(f"CONNECT {self.path}")
                self.reply_json(403, {"error": "no outside network in the probe"})

            def do_HEAD(self):
                self.reply_json(200, {})

            def do_GET(self):
                if self.path.startswith("http"):
                    mock.refused.append(f"GET {self.path.split('?')[0]}")
                self.reply_json(404, {"error": {"message": "not found"}})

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

            def do_POST(self):
                length = int(self.headers.get("content-length") or 0)
                raw = self.rfile.read(length)
                encoding = self.headers.get("content-encoding")
                if encoding == "gzip":
                    import gzip

                    raw = gzip.decompress(raw)
                try:
                    body = json.loads(raw)
                except (ValueError, UnicodeDecodeError):
                    body = {"unparsed_bytes": len(raw), "encoding": encoding}
                if self.path.startswith("http"):
                    mock.refused.append(f"POST {self.path.split('?')[0]}")
                    self.reply_json(403, {})
                    return
                path = self.path.split("?")[0]
                if path.endswith("/count_tokens"):
                    self.reply_json(200, {"input_tokens": 100})
                    return
                if not path.endswith(("/messages", "/responses", "/chat/completions")):
                    mock.refused.append(f"POST {path}")
                    self.reply_json(404, {"error": {"message": "not found"}})
                    return
                turns = history(path, body)
                mock.record(path, body, turns)
                try:
                    self.stream(path, body, turns)
                except (BrokenPipeError, ConnectionResetError):
                    pass
                self.close_connection = True

            def event(self, data, name=None):
                head = f"event: {name}\n" if name else ""
                self.wfile.write(f"{head}data: {json.dumps(data)}\n\n".encode())
                self.wfile.flush()

            def stream(self, path, body, turns):
                last_role, last_text = turns[-1] if turns else ("", "")
                users = [t for r, t in turns if r == "user"]
                said = REMINDER.sub("", users[-1]) if users else ""
                words = WORD.findall(said)
                # OpenCode принимает сводку только в формате своего шаблона.
                summary = f"## Objective\n- {SUMMARY}" if "## Objective" in last_text else SUMMARY
                text = (
                    summary
                    if is_summary_request(turns)
                    else f"ANSWER-{words[-1]}"
                    if words
                    else "ANSWER-NONE"
                )
                tool = (
                    path.endswith("/messages")
                    and "RUNTOOL" in said
                    and "[tool_result]" not in last_text
                    and any(t.get("name") == "Bash" for t in body.get("tools") or [])
                )
                slow = "SLOW" in said and "[tool_result]" not in last_text
                model = body.get("model", "")
                if body.get("stream") is False:
                    self.reply_json(
                        200,
                        {
                            "id": "msg_stub",
                            "type": "message",
                            "role": "assistant",
                            "model": model,
                            "content": [{"type": "text", "text": text}],
                            "stop_reason": "end_turn",
                            "usage": {"input_tokens": 100, "output_tokens": 10},
                        },
                    )
                    return
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("connection", "close")
                self.end_headers()
                number = len(mock.requests)
                if path.endswith("/messages"):
                    self.anthropic(model, text, tool, slow, number)
                elif path.endswith("/responses"):
                    self.openai_responses(model, text, slow, number)
                else:
                    self.chat(model, text, slow)

            def anthropic(self, model, text, tool, slow, number):
                usage = {"input_tokens": 100, "output_tokens": 1}
                self.event(
                    {
                        "type": "message_start",
                        "message": {
                            "id": f"msg_stub_{number}",
                            "type": "message",
                            "role": "assistant",
                            "model": model,
                            "content": [],
                            "stop_reason": None,
                            "stop_sequence": None,
                            "usage": usage,
                        },
                    },
                    "message_start",
                )
                if tool:
                    block = {"type": "tool_use", "id": f"toolu_stub_{number}", "name": "Bash", "input": {}}
                    delta = {
                        "type": "input_json_delta",
                        "partial_json": json.dumps({"command": "sleep 3", "description": "wait"}),
                    }
                else:
                    block = {"type": "text", "text": ""}
                    delta = {"type": "text_delta", "text": text}
                self.event({"type": "content_block_start", "index": 0, "content_block": block}, "content_block_start")
                if slow:
                    time.sleep(3)
                self.event({"type": "content_block_delta", "index": 0, "delta": delta}, "content_block_delta")
                self.event({"type": "content_block_stop", "index": 0}, "content_block_stop")
                self.event(
                    {
                        "type": "message_delta",
                        "delta": {"stop_reason": "tool_use" if tool else "end_turn", "stop_sequence": None},
                        "usage": {"output_tokens": 10},
                    },
                    "message_delta",
                )
                self.event({"type": "message_stop"}, "message_stop")

            def openai_responses(self, model, text, slow, number):
                rid, mid = f"resp_stub_{number}", f"msg_stub_{number}"
                self.event({"type": "response.created", "response": {"id": rid}})
                item = {"type": "message", "id": mid, "role": "assistant", "content": []}
                self.event({"type": "response.output_item.added", "output_index": 0, "item": item})
                if slow:
                    time.sleep(3)
                self.event(
                    {"type": "response.output_text.delta", "item_id": mid, "output_index": 0, "content_index": 0, "delta": text}
                )
                done = dict(item, content=[{"type": "output_text", "text": text}])
                self.event({"type": "response.output_item.done", "output_index": 0, "item": done})
                self.event(
                    {
                        "type": "response.completed",
                        "response": {
                            "id": rid,
                            "usage": {
                                "input_tokens": 100,
                                "input_tokens_details": None,
                                "output_tokens": 10,
                                "output_tokens_details": None,
                                "total_tokens": 110,
                            },
                        },
                    }
                )

            def chat(self, model, text, slow):
                def chunk(delta, finish=None, **extra):
                    frame = {
                        "id": "chatcmpl-stub",
                        "object": "chat.completion.chunk",
                        "created": 1,
                        "model": model,
                        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                    }
                    frame.update(extra)
                    self.event(frame)

                chunk({"role": "assistant"})
                if slow:
                    time.sleep(3)
                chunk({"content": text})
                chunk({}, "stop", usage={"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110})
                self.wfile.write(b"data: [DONE]\n\n")

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.server.handle_error = lambda request, address: None  # CLI рвёт CONNECT сам
        self.port = self.server.server_address[1]
        self.url = f"http://127.0.0.1:{self.port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def record(self, path, body, turns):
        with self.lock:
            entry = {
                "n": len(self.requests) + 1,
                "path": path,
                "model": body.get("model"),
                "messages": [{"role": r, "text": trim(r, t)} for r, t in turns],
                "last_user": next((t for r, t in reversed(turns) if r == "user"), ""),
                "raw_history": "\n".join(t for r, t in turns if r not in ("system", "developer")),
            }
            self.requests.append(entry)
            with open(self.log_path, "a") as log:
                log.write(json.dumps({"n": entry["n"], "path": path, "body": body}) + "\n")

    def close(self):
        self.server.shutdown()
        self.server.server_close()
