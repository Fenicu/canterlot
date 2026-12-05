#!/usr/bin/env bash
# Проверки образа web настоящим Caddy: эталонный Caddyfile (его равенство выводу
# `canterlot aio-caddyfile` держит Rust-тест) и entrypoint.sh в контейнере базового образа,
# вместо хаба — второй Caddy, который, как хаб, пускает только с секретом прокси.
#
# Нужен docker. Без него (контейнер гейта) тест пропускается и говорит об этом.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

image=caddy:2.11-alpine
if ! docker info >/dev/null 2>&1; then
    echo "skip: web caddy test needs docker, and docker is not available here"
    exit 0
fi

tmp=$(mktemp -d /tmp/canterlot-aio-web-caddy.XXXXXX)
# Имена контейнеров и сети уникальны на прогон; убираются только свои, по именам.
id=aio-test-web-$(basename "$tmp" | tr -cd 'A-Za-z0-9' | tail -c 6 | tr 'A-Z' 'a-z')-$$
net=$id-net
hub=$id-hub
web=$id-web
cleanup() {
    docker rm -f "$web" "$hub" >/dev/null 2>&1 || true
    docker network rm "$net" >/dev/null 2>&1 || true
    rm -rf -- "$tmp"
}
trap cleanup EXIT

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    docker logs "$web" 2>&1 | tail -n 20 >&2 || true
    exit 1
}
ok() { printf 'ok %s\n' "$*"; }

# Секрет — только для теста, длиной не меньше требуемой хабом.
secret=fixture-proxy-secret-0000000000000000

mkdir -p "$tmp/hub/etc/caddy"
cat >"$tmp/hub/etc/caddy/Caddyfile" <<EOF
{
    auto_https off
    admin off
}

:8080 {
    @authenticated header X-Canterlot-Proxy $secret
    respond @authenticated "accepted client=[{header.X-Canterlot-Client}] ip=[{header.X-Canterlot-Client-Ip}] extra=[{header.X-Canterlot-Extra}] leak=[{header.X-Canterlot-Proxy-Leak}] remote=[{header.Remote-User}]"
    respond "refused: proxy secret" 401
}
EOF

# Дерево образа web: то, что в него положит сборка, плюс том proxy-secret по пути монтирования.
root=$tmp/web
mkdir -p "$root/etc/caddy" "$root/run/secrets/proxy" "$root/srv/canterlot-web/build"
cp crates/canterlot-ctl/tests/golden/aio/Caddyfile.{off,acme,internal} "$root/etc/caddy/"
cp docker/compose/web/entrypoint.sh "$root/canterlot-entrypoint.sh"
printf '%s' "$secret" >"$root/run/secrets/proxy/secret"
echo '<!doctype html><title>fixture</title>' >"$root/srv/canterlot-web/build/200.html"

docker network create "$net" >/dev/null
docker create --name "$hub" --network "$net" --network-alias hub-upstream "$image" >/dev/null
docker cp "$tmp/hub/." "$hub:/"
docker start "$hub" >/dev/null

docker create --name "$web" --network "$net" -e CANTERLOT_ORIGIN=http://localhost:8480 \
    "$image" sh /canterlot-entrypoint.sh >/dev/null
docker cp "$root/." "$web:/"
docker start "$web" >/dev/null

# Ответ любой из сторон: тело в stdout, заголовки и ошибки в $tmp/headers.
fetch() {
    docker exec "$web" wget -S -O - -T 5 "$@" 2>"$tmp/headers"
}

# Ждём ответа, а не паузы: любой статус HTTP значит, что Caddy уже слушает.
listening() {
    fetch "$1" >/dev/null || grep -q 'HTTP/1\.' "$tmp/headers"
}
deadline=$((SECONDS + 60))
until listening http://127.0.0.1/ && listening http://hub-upstream:8080/; do
    [[ "$(docker inspect -f '{{.State.Running}}' "$web")" == true ]] || fail "caddy web остановился"
    ((SECONDS < deadline)) || fail "caddy не начал слушать: $(cat "$tmp/headers")"
done

authenticated_request_reaches_the_hub() {
    local body
    body=$(fetch http://localhost/api/v1/me) \
        || fail "хаб отказал запросу через прокси: $(cat "$tmp/headers")"
    [[ $body == accepted* ]] || fail "неожиданный ответ: $body"
    ok authenticated_request_reaches_the_hub
}

authenticated_request_reaches_the_hub
