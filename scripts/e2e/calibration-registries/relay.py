"""Локальный HTTP-релей. Срыв ответа происходит после успешного ответа хранилища."""

import http.client
import shutil
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from observe import HOST, REPOSITORY, TAG

FINAL_PATH = f"/v2/{REPOSITORY}/manifests/{TAG}"
BLOCK = 128 * 1024
HOP_HEADERS = {"connection", "transfer-encoding", "keep-alive", "proxy-connection",
               "te", "trailer", "upgrade", "expect"}


class Relay(ThreadingHTTPServer):
    daemon_threads = False
    request_queue_size = 32

    def __init__(self, backend, name, emit):
        super().__init__((HOST, 0), Forward)
        self.backend = backend
        self.name = name
        self.emit = emit
        self.events = []
        self.phase = "ready"
        self.fault = False
        self.cut = False
        self.pending = 0
        self.idle = threading.Condition()

    def process_request(self, request, client_address):
        with self.idle:
            self.pending += 1
        super().process_request(request, client_address)

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            with self.idle:
                self.pending -= 1
                self.idle.notify_all()

    def requests_since(self, index):
        with self.idle:
            if not self.idle.wait_for(lambda: self.pending == 0, timeout=15):
                raise RuntimeError("relay requests did not finish")
            return self.events[index:]


class Forward(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def forward(self):
        relay = self.server
        path = self.path.split("?", 1)[0]
        record = {"receiver": relay.name, "phase": relay.phase, "method": self.command, "path": path,
                  "request_bytes": 0, "upstream": None, "client": None, "start_ns": time.monotonic_ns()}
        drop_final = relay.fault and self.command == "PUT" and path == FINAL_PATH
        upstream = http.client.HTTPConnection(HOST, relay.backend, timeout=15)
        try:
            self.connection.settimeout(15)
            if not path.startswith("/v2/") or self.headers.get("Transfer-Encoding"):
                raise ValueError("unexpected registry request target or framing")
            length = int(self.headers.get("Content-Length", "0"))
            if length < 0:
                raise ValueError("negative request length")
            # Удерживаем повтор в том же вызове до независимой сверки получателя.
            if drop_final and relay.cut:
                record["request_bytes"] = len(self.rfile.read(length))
                self.send_response(409)
                self.send_header("Content-Length", "0")
                self.end_headers()
                record["client"] = 409
                return
            upstream.putrequest(self.command, self.path, skip_host=True, skip_accept_encoding=True)
            for key, value in self.headers.items():
                if key.lower() not in HOP_HEADERS:
                    upstream.putheader(key, value)
            upstream.endheaders()
            while record["request_bytes"] < length:
                data = self.rfile.read(min(BLOCK, length - record["request_bytes"]))
                if not data:
                    raise ValueError("incomplete sender request")
                record["request_bytes"] += len(data)
                upstream.send(data)
            with upstream.getresponse() as response:
                record["upstream"] = response.status
                record["upstream_ns"] = time.monotonic_ns()
                if drop_final and response.status == 201:
                    response.read()
                    relay.cut = True
                    record["client"] = "eof"
                    self.connection.shutdown(socket.SHUT_RDWR)
                    return
                self.send_response(response.status)
                for key, value in response.getheaders():
                    if key.lower() not in HOP_HEADERS:
                        self.send_header(key, value)
                self.end_headers()
                shutil.copyfileobj(response, self.wfile, BLOCK)
                record["client"] = response.status
        except (OSError, ValueError, http.client.HTTPException) as error:
            record["error"] = str(error)
        finally:
            upstream.close()
            record["end_ns"] = time.monotonic_ns()
            relay.events.append(record)
            relay.emit("request", **record)

    do_GET = do_HEAD = do_POST = do_PUT = do_PATCH = do_DELETE = forward
