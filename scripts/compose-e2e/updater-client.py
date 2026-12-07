#!/usr/bin/env python3
"""Клиент сокета обновлялки для сквозной проверки (только stdlib).

Ходит в `/run/updater/updater.sock` так же, как хаб: HTTP/1.1 JSON. Запускается
одноразовым контейнером с примонтированным томом сокета, потому что с хоста файл
доступен только root и группе 980.

Печатает `{"status": <код>, "body": <ответ>}` и выходит 0, если сервер ответил;
2 — если соединение не состоялось.
"""

import argparse
import http.client
import json
import socket
import sys


class UnixConnection(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=120)
        self.unix_path = path

    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self.unix_path)
        self.sock = sock


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", default="/run/updater/updater.sock")
    parser.add_argument("--method", default="GET")
    parser.add_argument("--path", default="/status")
    parser.add_argument("--body", default=None, help="JSON тела запроса")
    args = parser.parse_args(argv)

    connection = UnixConnection(args.socket)
    body = args.body.encode() if args.body is not None else None
    headers = {"host": "updater", "accept": "application/json"}
    if body is not None:
        headers["content-type"] = "application/json"
    try:
        connection.request(args.method, args.path, body=body, headers=headers)
        response = connection.getresponse()
        data = response.read()
    except (OSError, http.client.HTTPException) as error:
        print(f"updater-client: {type(error).__name__}: {error}", file=sys.stderr)
        return 2
    try:
        parsed = json.loads(data)
    except ValueError:
        parsed = data.decode(errors="replace")
    print(json.dumps({"status": response.status, "body": parsed}, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
