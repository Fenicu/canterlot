#!/usr/bin/env bash
# Наполняет локальный реестр npm для сквозной проверки: архивы всех пакетов из
# cli/locks/*, нужные linux x64, раскладываются по путям registry.npmjs.org. Реестром
# служит статический сервер (compose.test.yaml): `npm ci` по lock-файлу берёт только
# архивы по `resolved`, а адрес registry.npmjs.org заменяет настроенным реестром.
#
#   scripts/compose-e2e/npm-cache.sh [--cache DIR] [--locks DIR]
#
# Кэш лежит вне всякого контекста сборки образов (по умолчанию /tmp/aio-test-npm-cache) и
# переживает прогоны: файл, чей sha512 совпал с lock-файлом, не качается заново.
set -euo pipefail
export LC_ALL=C

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cache=/tmp/aio-test-npm-cache
locks="$repo/cli/locks"
while (($#)); do
    case "$1" in
        --cache) cache=${2:?}; shift ;;
        --locks) locks=${2:?}; shift ;;
        -h | --help) sed -n '2,10p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "npm-cache: unknown argument $1" >&2; exit 2 ;;
    esac
    shift
done
[[ -d "$locks" ]] || { echo "npm-cache: no lock directory $locks" >&2; exit 1; }
mkdir -p "$cache"

exec python3 -B - "$cache" "$locks" <<'PYEOF'
import base64
import hashlib
import json
import os
import sys
import time
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

cache, locks = Path(sys.argv[1]), Path(sys.argv[2])
REGISTRY = "https://registry.npmjs.org/"


def wanted(entry):
    """Пакет ставится на linux x64: без ограничений или с ними в нашу пользу."""
    for key, ours in (("os", "linux"), ("cpu", "x64")):
        values = entry.get(key)
        if values and ours not in values and not all(v.startswith("!") and v != f"!{ours}" for v in values):
            return False
    return True


packages = {}
for lock in sorted(locks.glob("*/package-lock.json")):
    for path, entry in json.loads(lock.read_text())["packages"].items():
        if not path or entry.get("link") or not wanted(entry):
            continue
        url, integrity = entry.get("resolved"), entry.get("integrity")
        if not url or not integrity:
            sys.exit(f"npm-cache: {lock}: {path} has no resolved or integrity")
        if not url.startswith(REGISTRY):
            sys.exit(f"npm-cache: {lock}: {path} resolves outside registry.npmjs.org: {url}")
        packages[url] = integrity
if not packages:
    sys.exit("npm-cache: lock files list no packages")


def matches(file, integrity):
    algorithm, _, value = integrity.partition("-")
    digest = hashlib.new(algorithm)
    with file.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return base64.b64encode(digest.digest()).decode() == value


def fetch(item):
    url, integrity = item
    relative = urllib.parse.unquote(url[len(REGISTRY):])
    if relative.startswith("/") or ".." in relative.split("/"):
        raise SystemExit(f"npm-cache: unsafe path in {url}")
    target = cache / relative
    if target.is_file() and matches(target, integrity):
        return 0
    target.parent.mkdir(parents=True, exist_ok=True)
    partial = target.with_name(target.name + ".part")
    for attempt in range(1, 4):
        try:
            with urllib.request.urlopen(url, timeout=120) as reply, partial.open("wb") as out:
                for block in iter(lambda: reply.read(1 << 20), b""):
                    out.write(block)
            if not matches(partial, integrity):
                raise OSError("integrity mismatch")
            os.replace(partial, target)
            return target.stat().st_size
        except OSError as error:
            if attempt == 3:
                raise SystemExit(f"npm-cache: {url}: {error}")
            time.sleep(attempt * 5)


started = time.monotonic()
with ThreadPoolExecutor(max_workers=8) as pool:
    downloaded = list(pool.map(fetch, sorted(packages.items())))
total = sum(f.stat().st_size for f in cache.rglob("*.tgz"))
print(
    f"npm-cache: {len(packages)} packages ({sum(1 for size in downloaded if size)} downloaded) "
    f"in {cache}, {total / 1e6:.0f} MB, {time.monotonic() - started:.0f}s"
)
PYEOF
