#!/usr/bin/env python3
"""Warm the speech engine over the unix socket and wait for ready."""
import json
import socket
import sys
import time


def one(path, payload):
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(10)
    sock.connect(path)
    data = json.dumps(payload).encode()
    sock.sendall(bytes([1]) + len(data).to_bytes(4, "big") + data)
    header = b""
    while len(header) < 5:
        part = sock.recv(5 - len(header))
        if not part:
            raise EOFError
        header += part
    length = int.from_bytes(header[1:], "big")
    body = b""
    while len(body) < length:
        part = sock.recv(length - len(body))
        if not part:
            raise EOFError
        body += part
    sock.close()
    return json.loads(body)


def main():
    path, timeout = sys.argv[1], float(sys.argv[2])
    started = time.time()
    one(path, {"type": "warm"})
    mode = None
    while time.time() - started < timeout:
        health = one(path, {"type": "health"})
        if health.get("mode"):
            mode = health["mode"]
        if health.get("engine") == "warm" or not health.get("ok", True):
            print(json.dumps({"ok": health.get("ok"), "engine": health.get("engine"),
                              "mode": mode, "ready_ms": int((time.time() - started) * 1000),
                              "health": health}, ensure_ascii=False))
            return 0
        time.sleep(0.2)
    print(json.dumps({"ok": False, "engine": "timeout", "mode": mode,
                      "ready_ms": int((time.time() - started) * 1000)}))
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
