"""Приёмник Gotify с журналом, независимым от состояния хаба и PostgreSQL."""

import json
import os
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


class Receiver(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path not in ("/source/message", "/winner/message"):
            self.send_error(404)
            return
        if self.headers.get("X-Gotify-Key") != "x1-synthetic-receiver":
            self.send_error(403)
            return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        with self.server.journal.open("a", encoding="utf-8") as file:
            file.write(json.dumps({"path": self.path, "body": body}) + "\n")
            file.flush()
            os.fsync(file.fileno())
        print(json.dumps({"path": self.path, "body": body}), flush=True)
        if body["title"] == "X1 lost receipt готов":
            # Приём уже записан. Родитель закрывает барьер после остановки отправителя.
            assert sys.stdin.buffer.read(1) == b"x"
            self.close_connection = True
            return
        self.send_response(204)
        self.end_headers()


with HTTPServer(("127.0.0.1", 0), Receiver) as server:
    server.journal = Path(sys.argv[1])
    print(server.server_port, flush=True)
    server.serve_forever()
