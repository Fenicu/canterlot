#!/usr/bin/env bash
# Прототип пробы (задача №447): собрать образы, поднять стенд, прогнать проверки, убрать.
#   run.sh build   — бинарники и PWA на хосте (Debian 13), образы cprobe-*
#   run.sh up      — стенд compose, вход владельца, тестовый репозиторий в /workspace
#   run.sh checks  — checks.py (можно перечислить разделы)
#   run.sh pwa     — PWA в headless Chromium, снимок в /tmp/cprobe-pwa.png
#   run.sh down    — down -v, образы cprobe-* и временные каталоги
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/cargo-sonnet-compose-probe}"
CTX=/tmp/cprobe-ctx
dc() { docker compose -f "$HERE/compose.yaml" "$@"; }

build() {
    local lease=()
    if command -v canterlot-worker >/dev/null; then
        lease=(canterlot-worker lease run --kind build --label compose-probe --)
    fi
    (cd "$REPO" && "${lease[@]}" cargo build -p canterlot-hub -p canterlot-worker)
    (cd "$REPO/web" && npm ci && npm run build)
    rm -rf "$CTX"
    mkdir -p "$CTX/hub" "$CTX/worker"
    # Отладочные символы в образах не нужны: размер ближе к выпуску.
    strip -o "$CTX/hub/canterlot-hub" "$CARGO_TARGET_DIR/debug/canterlot-hub"
    strip -o "$CTX/worker/canterlot-worker" "$CARGO_TARGET_DIR/debug/canterlot-worker"
    mkdir -p "$CTX/hub/web"
    cp -a "$REPO/web/build" "$CTX/hub/web/build"
    cp "$HERE/init.sh" "$CTX/hub/"
    cp "$HERE/worker-entry.sh" "$CTX/worker/"
    chmod 0755 "$CTX"/hub/canterlot-hub "$CTX"/worker/canterlot-worker "$CTX"/hub/init.sh "$CTX"/worker/worker-entry.sh
    docker build -t cprobe-hub -f "$HERE/Dockerfile.hub" "$CTX/hub"
    docker build -t cprobe-worker -f "$HERE/Dockerfile.worker" "$CTX/worker"
    docker images --format '{{.Repository}} {{.Size}}' | grep '^cprobe-'
}

up() {
    dc up -d
    for _ in $(seq 1 60); do
        curl -fsS http://localhost:18480/readyz >/dev/null 2>&1 && break
        read -rt 1 <> <(:) || true
    done
    python3 -B "$HERE/drive.py" login
    dc exec -T worker sh -c '
        set -e
        [ -d /workspace/repo/.git ] && exit 0
        git init -q -b main /workspace/repo
        cd /workspace/repo
        echo probe > README
        git add README
        git -c user.name=probe -c user.email=probe@example.invalid commit -qm init'
}

down() {
    dc down -v --remove-orphans
    docker image rm cprobe-hub cprobe-worker 2>/dev/null || true
    rm -rf /tmp/cprobe-ctx /tmp/cargo-sonnet-compose-probe
    rm -f /tmp/cprobe-session.json /tmp/cprobe-pwa.png
}

case "${1:-}" in
build) build ;;
up) up ;;
checks) shift; python3 -B "$HERE/checks.py" "$@" ;;
pwa) node "$HERE/pwa.mjs" ;;
down) down ;;
*)
    echo "usage: run.sh build|up|checks|pwa|down" >&2
    exit 2
    ;;
esac
