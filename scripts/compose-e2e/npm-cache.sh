#!/usr/bin/env bash
# Наполняет локальный реестр npm для сквозной проверки: архивы всех пакетов из
# lock-наборов --locks (по умолчанию cli/locks/*), нужные linux x64, раскладываются
# по путям registry.npmjs.org. Реестром служит статический сервер (compose.test.yaml):
# `npm ci` по lock-файлу берёт только архивы по `resolved`, а адрес registry.npmjs.org
# заменяет настроенным реестром.
#
#   scripts/compose-e2e/npm-cache.sh [--cache DIR] [--locks DIR]… [--public DIR]
#
# Кэш лежит вне всякого контекста сборки образов (по умолчанию /tmp/aio-test-npm-cache) и
# переживает прогоны: файл, чей sha512 совпал с lock-файлом, не качается заново.
# --locks повторяется: обновление ставит CLI прежнего выпуска, поэтому в проекцию идут
# наборы обоих выпусков. Один архив с разными integrity в двух наборах — отказ: молча
# выбранный digest показал бы не тот архив, чем проверено.
# --public — новый пустой каталог для публичной проекции: только архивы из lock-файлов,
# проверенные по integrity. Исходный кэш не меняется.
set -euo pipefail
export LC_ALL=C

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cache=/tmp/aio-test-npm-cache
locks=()
public=""
while (($#)); do
    case "$1" in
        --cache) cache=${2:?}; shift ;;
        --locks) locks+=("${2:?}"); shift ;;
        --public) public=${2:?}; shift ;;
        -h | --help) sed -n '2,16p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "npm-cache: unknown argument $1" >&2; exit 2 ;;
    esac
    shift
done
((${#locks[@]})) || locks=("$repo/cli/locks")
mkdir -p "$cache"

exec python3 -B - "$cache" "$public" "${locks[@]}" <<'PYEOF'
import base64
import hashlib
import json
import os
import shutil
import sys
import time
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

cache, public = Path(sys.argv[1]), (Path(sys.argv[2]) if sys.argv[2] else None)
locks = [Path(argument) for argument in sys.argv[3:]]
REGISTRY = "https://registry.npmjs.org/"


def wanted(entry):
    """Пакет ставится на linux x64: без ограничений или с ними в нашу пользу."""
    for key, ours in (("os", "linux"), ("cpu", "x64")):
        values = entry.get(key)
        if values and ours not in values and not all(v.startswith("!") and v != f"!{ours}" for v in values):
            return False
    return True


packages = {}
for root in locks:
    if not root.is_dir():
        sys.exit(f"npm-cache: no lock directory {root}")
    for lock in sorted(root.glob("*/package-lock.json")):
        for path, entry in json.loads(lock.read_text())["packages"].items():
            if not path or entry.get("link") or not wanted(entry):
                continue
            url, integrity = entry.get("resolved"), entry.get("integrity")
            if not url or not integrity:
                sys.exit(f"npm-cache: {lock}: {path} has no resolved or integrity")
            if not url.startswith(REGISTRY):
                sys.exit(f"npm-cache: {lock}: {path} resolves outside the configured registry: {url}")
            if url in packages and packages[url] != integrity:
                sys.exit(f"npm-cache: conflicting integrity for {url}: "
                         f"{packages[url]} and {integrity} in {lock}")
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


def public_parents(path, root):
    current = root
    for part in path.relative_to(root).parts:
        current = current / part
        current.chmod(0o755)


def stage(root):
    """Публичная проекция только архивов из lock-файлов, без изменения исходного кэша."""
    root = Path(root)
    if root.exists():
        if root.is_symlink() or not root.is_dir() or any(root.iterdir()):
            raise SystemExit(f"npm-cache: public directory {root} is not empty")
    else:
        root.mkdir(parents=True)
    root.chmod(0o755)
    for url, integrity in sorted(packages.items()):
        relative = urllib.parse.unquote(url[len(REGISTRY):])
        source = cache / relative
        if source.is_symlink() or not source.is_file() or not matches(source, integrity):
            raise SystemExit(f"npm-cache: {source} is missing, a symlink, or does not match {integrity}")
        target = root / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        public_parents(target.parent, root)
        shutil.copyfile(source, target)
        target.chmod(0o644)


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
    if partial.is_symlink():
        raise SystemExit(f"npm-cache: refusing to write through symlink {partial}")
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
if public is not None:
    stage(public)
total = sum(f.stat().st_size for f in cache.rglob("*.tgz"))
print(
    f"npm-cache: {len(packages)} packages ({sum(1 for size in downloaded if size)} downloaded) "
    f"in {cache}{f', public {public}' if public is not None else ''}, "
    f"{total / 1e6:.0f} MB, {time.monotonic() - started:.0f}s"
)
PYEOF
