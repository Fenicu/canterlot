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

# По умолчанию PWA живёт на http://localhost:8480: CSP называет ws и этот порт.
csp_names_the_websocket_origin_with_its_port() {
    fetch http://localhost/ >/dev/null || fail "статика не отдаётся: $(cat "$tmp/headers")"
    grep -i 'Content-Security-Policy:' "$tmp/headers" | grep -qF "connect-src 'self' ws://localhost:8480" \
        || fail "CSP без ws://localhost:8480: $(grep -i 'Content-Security-Policy:' "$tmp/headers")"
    ok csp_names_the_websocket_origin_with_its_port
}

# Изменяющий запрос PWA: без `X-Canterlot-Client: 1` хаб отвечает origin_rejected.
mutating_pwa_request_keeps_the_client_marker() {
    local body
    body=$(fetch --header 'Origin: http://localhost:8480' --header 'X-Canterlot-Client: 1' \
        --header 'Content-Type: application/json' --post-data '{}' \
        http://localhost/api/v1/auth/logout) \
        || fail "изменяющий запрос не прошёл: $(cat "$tmp/headers")"
    [[ $body == *'client=[1] '* ]] || fail "метка клиента не дошла до хаба: $body"
    ok mutating_pwa_request_keeps_the_client_marker
}

client_headers_of_the_family_are_stripped() {
    local body
    body=$(fetch --header 'X-Canterlot-Client: 1' \
        --header 'X-Canterlot-Proxy: forged' --header 'X-Canterlot-Client-Ip: 203.0.113.7' \
        --header 'X-Canterlot-Proxy-Leak: 1' --header 'x-canterlot-extra: forged' \
        --header 'Remote-User: owner' http://localhost/api/v1/me) \
        || fail "подделанный секрет прокси не заменён настоящим: $(cat "$tmp/headers")"
    [[ $body == *'extra=[] '* && $body == *'leak=[] '* && $body == *'remote=[]'* ]] \
        || fail "присланные клиентом заголовки дошли до хаба: $body"
    [[ $body != *203.0.113.7* && $body != *'ip=[] '* ]] \
        || fail "адрес клиента назначил не прокси: $body"
    ok client_headers_of_the_family_are_stripped
}

# Метка проходит только в том виде, в каком её шлёт PWA: ровно одно значение `1`.
other_client_markers_are_stripped() {
    local body
    body=$(fetch --header 'X-Canterlot-Client: forged' http://localhost/api/v1/me) \
        || fail "запрос не прошёл: $(cat "$tmp/headers")"
    [[ $body == *'client=[] '* ]] || fail "чужое значение метки дошло до хаба: $body"
    body=$(fetch --header 'X-Canterlot-Client: 1' --header 'X-Canterlot-Client: 1' \
        http://localhost/api/v1/me) || fail "запрос не прошёл: $(cat "$tmp/headers")"
    [[ $body == *'client=[] '* ]] || fail "двойная метка дошла до хаба одной: $body"
    ok other_client_markers_are_stripped
}

# В образе точку входа исполняет busybox ash, а не sh хоста: разбор проверяется и им.
entrypoint_parses_the_same_under_busybox() {
    docker exec "$web" sh -c 'mkdir -p /tmp/stub && printf "#!/bin/sh\necho \"\$CANTERLOT_SITE \$CANTERLOT_SNI\"\n" >/tmp/stub/caddy && chmod 755 /tmp/stub/caddy'
    parse() {
        docker exec -e CANTERLOT_TLS=acme -e CANTERLOT_ORIGIN="$1" -e CANTERLOT_ACME_EMAIL="$2" "$web" \
            sh -c 'PATH=/tmp/stub:$PATH sh /canterlot-entrypoint.sh' 2>"$tmp/headers"
    }
    local site origin
    site=$(parse 'HTTPS://[2001:DB8::1]:8443/' owner@example.com) || fail "busybox: $(cat "$tmp/headers")"
    [[ $site == '[2001:db8::1] 2001:db8::1' ]] || fail "busybox: site=$site"
    for origin in 'https://canterlot.lan {' $'https://canterlot.lan\n:80' 'https://{$HOME}' \
        'https://canterlot.lan"' 'https://canterlot.lan:65536' 'https://canterlot.lan/app'; do
        ! parse "$origin" '' >/dev/null || fail "busybox принял $(printf %q "$origin")"
    done
    ! parse https://canterlot.lan 'a@example.com }' >/dev/null || fail "busybox принял почту с пробелом"
    ok entrypoint_parses_the_same_under_busybox
}

# Правка общего маршрута касается и установщика: Caddy должен принимать все эталоны.
every_golden_caddyfile_adapts() {
    local file mode
    for mode in acme external self-signed; do
        docker cp "crates/canterlot-ctl/tests/golden/$mode/Caddyfile" "$web:/tmp/Caddyfile.$mode"
        docker exec "$web" caddy adapt --adapter caddyfile --config "/tmp/Caddyfile.$mode" \
            >/dev/null 2>"$tmp/headers" || fail "$mode не разбирается: $(cat "$tmp/headers")"
    done
    validate() {
        local file=$1 site=$2 sni=$3
        docker exec -e CANTERLOT_SITE="$site" -e CANTERLOT_SNI="$sni" \
            -e CANTERLOT_WS_ORIGIN="wss://$site" "$web" \
            caddy validate --adapter caddyfile --config "/etc/caddy/Caddyfile.$file" \
            >/dev/null 2>"$tmp/headers" || fail "образ web, $file ($site): $(cat "$tmp/headers")"
    }
    for file in off acme internal; do
        validate "$file" canterlot.example.internal canterlot.example.internal
    done
    # default_sni получает голый адрес: сайт в скобках, имя без них.
    validate internal '[2001:db8::1]' 2001:db8::1
    ok every_golden_caddyfile_adapts
}

authenticated_request_reaches_the_hub
csp_names_the_websocket_origin_with_its_port
mutating_pwa_request_keeps_the_client_marker
client_headers_of_the_family_are_stripped
other_client_markers_are_stripped
entrypoint_parses_the_same_under_busybox
every_golden_caddyfile_adapts
