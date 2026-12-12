#!/usr/bin/env python3
"""espeak-ng из закреплённого локального образа для машин без системного движка.

Проверки compose-e2e зовут `espeak-ng` через PATH. Обёртка запускает тот же espeak-ng в
контейнере без сети и без монтирования каталогов: `-w FILE` превращается в `--stdout`, а
файл пишет уже обёртка. Образ обязан быть задан точным id в CANTERLOT_E2E_ESPEAK_IMAGE;
тег не принимается, чтобы движок не подменили между прогонами.
"""
from __future__ import annotations

import os
import re
import subprocess
import sys

IMAGE_RE = re.compile(r"^sha256:[0-9a-f]{64}$")


def fail(message: str):
    print(f"espeak-ng: {message}", file=sys.stderr)
    raise SystemExit(2)


def main(argv: list[str]) -> int:
    image = os.environ.get("CANTERLOT_E2E_ESPEAK_IMAGE", "")
    if not IMAGE_RE.fullmatch(image):
        fail("CANTERLOT_E2E_ESPEAK_IMAGE must be an exact sha256 image id")
    args: list[str] = []
    output: str | None = None
    index = 0
    while index < len(argv):
        argument = argv[index]
        if argument == "-w" or argument.startswith("-w="):
            if output is not None:
                fail("-w is given more than once")
            if argument == "-w":
                index += 1
                if index >= len(argv):
                    fail("-w has no file")
                value = argv[index]
            else:
                value = argument[3:]
            if not value:
                fail("-w has no file")
            output = value
        else:
            args.append(argument)
        index += 1
    if output is not None:
        args.append("--stdout")
    command = ["docker", "run", "--rm", "--pull", "never", "--network", "none",
               "--read-only", "--tmpfs", "/tmp:rw,nosuid,nodev,size=8m",
               "--user", f"{os.getuid()}:{os.getgid()}", "-e", "HOME=/tmp", image, *args]
    if output is None:
        return subprocess.run(command).returncode
    try:
        done = subprocess.run(command, stdout=subprocess.PIPE)
    except FileNotFoundError:
        fail("docker is not installed")
    if done.returncode != 0:
        return done.returncode
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_CLOEXEC", 0) \
        | getattr(os, "O_NOFOLLOW", 0)
    try:
        descriptor = os.open(output, flags, 0o644)
    except OSError as error:
        fail(f"cannot write {output}: {error.strerror}")
    try:
        with os.fdopen(descriptor, "wb") as handle:
            handle.write(done.stdout)
    except OSError as error:
        fail(f"cannot write {output}: {error.strerror}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
