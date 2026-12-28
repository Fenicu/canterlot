#!/usr/bin/python3
import http.server
import json
import os
from pathlib import Path
import select
import socket
import sys


bin_dir = Path(sys.argv[0]).parent
cli = Path(sys.argv[0]).name
args = sys.argv[1:]
root = bin_dir.parent
provider = "opencode-go"
env = {name: os.environ.get(name) for name in (
    "HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
    "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "TMPDIR", "PI_CODING_AGENT_DIR",
    "OPENCODE_CONFIG_DIR", "OPENCODE_CONFIG",
)}


def fixture_path(path):
    resolved = path.resolve()
    return resolved.is_relative_to(root) or any(
        resolved.is_relative_to(p) for p in allowed_read_roots
    )


def read(path):
    # Двойник читает только данные своего стенда, даже при неверной среде дочернего процесса.
    if not fixture_path(path):
        return ""
    return path.read_text() if path.is_file() else ""


def arg_path(name):
    if name in args:
        return args[args.index(name) + 1]
    return None


allowed_read_roots = [
    Path(value) for value in (root / "store-path").read_text().splitlines()
]
env["agent_arg"] = arg_path("--agent-dir")
env["session_arg"] = arg_path("--session-dir")
home = Path(env["HOME"] or "/")
agent = Path(env["agent_arg"] or env["PI_CODING_AGENT_DIR"] or home / ".pi/agent")
config = Path(env["OPENCODE_CONFIG_DIR"] or home / ".config/opencode")
config_text = read(Path(env["OPENCODE_CONFIG"] or config / "opencode.json"))
auth_text = read(agent / "auth.json")
login = (
    json.loads(auth_text).get(provider, {}).get("key", "") if auth_text and cli == "node"
    else read(home / "fixture-login").strip()
)
if cli == "opencode" and env["XDG_DATA_HOME"]:
    login = read(Path(env["XDG_DATA_HOME"]) / "opencode/fixture-login").strip() or login
managed = any("fixture-usage-marker-" in value for value in (
    auth_text, config_text, os.environ.get("OPENCODE_CONFIG_CONTENT", ""),
))
if cli == "opencode" and "{file:" in config_text and "/go-profiles/" in config_text:
    managed = True
credentials = sorted(name for name, value in os.environ.items() if (
    name.endswith(("_API_KEY", "_ACCESS_TOKEN", "_AUTH_TOKEN"))
    or value.startswith(("fixture-inherited-", "fixture-usage-marker-"))
))
private_tmp = Path(env["TMPDIR"] or "/tmp")
base = {
    "cli": cli, "pid": os.getpid(), "cwd": os.getcwd(), "argv": args,
    "env": env, "managed": managed, "credentials": credentials,
    "login": login if login in ("ready-main", "empty-main", "ready-pi", "unrelated") else "",
    "config": "fixture-unrelated-config" in config_text,
    "tmp_private": private_tmp.is_dir() and private_tmp.stat().st_mode & 0o077 == 0,
    "inherited": "CANTERLOT_TEST_INHERITED" in os.environ,
}


def record(operation, **details):
    row = {**base, "op": operation, **details}
    fd = os.open(root / "calls.jsonl", os.O_WRONLY | os.O_APPEND)
    try:
        os.write(fd, (json.dumps(row) + "\n").encode())
    finally:
        os.close(fd)
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as signal:
        signal.setblocking(False)
        try:
            signal.sendto(b"!", str(root / "calls.sock"))
        except (BlockingIOError, ConnectionRefusedError, FileNotFoundError):
            pass


if args == ["--version"]:
    record("version")
    print({"opencode": "2.6.3", "pi": "1.10.0", "claude": "2.1.326"}[cli])
elif cli == "codexbar":
    record("usage")
    assert args == ["usage", "--provider", "claude", "--format", "json", "--no-color"]
    print(json.dumps([{"provider": "claude", "usage": {
        "dataConfidence": "estimated",
        "primary": {"usedPercent": 60, "windowMinutes": 300,
                    "resetsAt": "2030-01-01T04:05:06.789Z"},
    }}]))
elif cli == "node":
    record("spawn")
    assert args and args[0].endswith(".mjs")
    model = {"provider": provider, "id": "pi-fixture"}
    for line in sys.stdin:
        request = json.loads(line)
        kind = request["type"]
        record(kind, provider=request.get("provider"), model=request.get("modelId"))
        if kind == "get_available_models":
            models = [model] if login or managed else []
            data = {"models": models}
        elif kind == "set_model":
            assert request["provider"] == provider and request["modelId"] == model["id"]
            data = model
        elif kind == "get_state":
            data = {"model": model, "thinkingLevel": "low"}
        elif kind == "get_available_thinking_levels":
            data = {"levels": ["high", "low"]}
        elif kind == "get_commands":
            data = {"commands": []}
        else:
            sys.exit(2)
        print(json.dumps({"id": request["id"], "type": "response",
                          "command": kind, "success": True, "data": data}), flush=True)
elif cli == "opencode" and args == ["serve", "--stdio", "--port", "0"]:
    record("spawn")
    if managed:
        # Прогрев управляемого OpenCode проверяет появление файла и его inode.
        database = Path(env["XDG_DATA_HOME"]) / "opencode/opencode.db"
        assert fixture_path(database)
        database.parent.mkdir(mode=0o700, exist_ok=True)
        database.touch(mode=0o600, exist_ok=True)

    class Catalog(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/api/integration/opencode":
                # Список моделей у CLI может остаться даже при пустом списке подключений.
                connections = [] if login in ("", "empty-main") else [
                    {"label": "fixture-private-connection", "status": {"status": "connected"}}
                ]
                record(self.path, connections=len(connections))
                data = {"connections": connections}
            elif self.path == "/api/model":
                record(self.path)
                data = [{"providerID": provider, "id": "opencode-fixture",
                         "title": "OpenCode fixture", "variants": [{"id": "high"}]}]
            elif self.path in ("/api/model/default", "/api/command", "/api/skill"):
                record(self.path)
                data = []
            else:
                record("unexpected-http", path=self.path)
                self.send_error(404)
                return
            body = json.dumps({"data": data}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            record("unexpected-http", path=self.path)
            self.send_error(405)

        def log_message(self, *_):
            pass

    with http.server.HTTPServer(("127.0.0.1", 0), Catalog) as server:
        print(json.dumps({"url": f"http://127.0.0.1:{server.server_port}"}), flush=True)
        while True:
            readable, _, _ = select.select([server, sys.stdin], [], [], 30)
            if not readable or sys.stdin in readable:
                if sys.stdin in readable and sys.stdin.readline():
                    record("unexpected-stdin")
                    sys.exit(2)
                break
            server.handle_request()
else:
    record("unexpected-cli")
    sys.exit(2)
