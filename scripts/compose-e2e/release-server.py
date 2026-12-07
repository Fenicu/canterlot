#!/usr/bin/env python3
"""Локальный источник выпусков для сквозной проверки (только stdlib).

Играет две роли GitHub, к которым ходят хаб и обновлялка:

  GET /repos/<owner>/<repo>/releases/latest       — API: тег, дата, заметки, список файлов;
  GET /<owner>/<repo>/releases/download/v<V>/<f>  — файл выпуска из каталога.

Каталог — `--root`: подкаталоги `vX.Y.Z`. «Последним» считается версия из файла
`latest` (его проверка переписывает между заходами), а без файла — старшая версия.
Файл `latest` меняется без перезапуска: сервер читает его на каждый запрос.
"""

import argparse
import hashlib
import json
import re
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

VERSION = re.compile(r"^v[0-9]+\.[0-9]+\.[0-9]+$")
DOWNLOAD = re.compile(r"^/[^/]+/[^/]+/releases/download/(v[0-9]+\.[0-9]+\.[0-9]+)/([^/]+)$")
LATEST = re.compile(r"^/repos/[^/]+/[^/]+/releases/latest$")
NOTES = """### Обновление

- Проверка обновления между двумя выпусками.
"""


def versions(root):
    found = []
    for path in root.iterdir():
        if path.is_dir() and VERSION.match(path.name):
            found.append(path.name)
    return sorted(found, key=version_key)


def version_key(tag):
    return tuple(int(part) for part in tag.lstrip("v").split("."))


def latest(root):
    marker = root / "latest"
    if marker.is_file():
        tag = marker.read_text().strip()
        return tag if (root / tag).is_dir() and VERSION.match(tag) else None
    found = versions(root)
    return found[-1] if found else None


def assets(directory):
    return sorted(path.name for path in directory.iterdir() if path.is_file())


def etag(body):
    return '"' + hashlib.sha256(body).hexdigest() + '"'


class Handler(BaseHTTPRequestHandler):
    server_version = "canterlot-e2e-release"

    @property
    def root(self):
        return Path(self.server.root)

    def log_message(self, fmt, *args):
        print(f"release-server: {self.address_string()} {fmt % args}", file=sys.stderr, flush=True)

    def send(self, status, body, content_type, headers=None):
        self.send_response(status)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(body)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if path == "/healthz":
            self.send(200, b"ok\n", "text/plain")
            return
        if LATEST.match(path):
            self.release()
            return
        match = DOWNLOAD.match(path)
        if match:
            self.asset(match.group(1), match.group(2))
            return
        self.send(404, b"not found\n", "text/plain")

    def release(self):
        tag = latest(self.root)
        if tag is None:
            self.send(404, b'{"message":"no release"}\n', "application/json")
            return
        directory = self.root / tag
        body = json.dumps(
            {
                "tag_name": tag,
                "name": tag,
                "draft": False,
                "prerelease": False,
                "published_at": "2026-12-07T10:00:00Z",
                "body": NOTES,
                "assets": [{"name": name, "size": (directory / name).stat().st_size}
                           for name in assets(directory)],
            },
            ensure_ascii=False,
        ).encode()
        current = etag(body)
        if self.headers.get("if-none-match") == current:
            self.send(304, b"", "application/json", {"etag": current})
            return
        self.send(200, body, "application/json", {"etag": current})

    def asset(self, tag, name):
        directory = self.root / tag
        if not VERSION.match(tag) or not re.fullmatch(r"[A-Za-z0-9._-]+", name):
            self.send(404, b"not found\n", "text/plain")
            return
        path = directory / name
        if not path.is_file():
            self.send(404, b"not found\n", "text/plain")
            return
        self.send(200, path.read_bytes(), "application/octet-stream")


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--port", type=int, default=8081)
    args = parser.parse_args(argv)
    args.root.mkdir(parents=True, exist_ok=True)
    server = ThreadingHTTPServer(("0.0.0.0", args.port), Handler)
    server.root = str(args.root)
    print(f"release-server: {args.root} on 0.0.0.0:{args.port}", flush=True)
    server.serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
