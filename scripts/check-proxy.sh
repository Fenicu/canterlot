#!/usr/bin/env bash
set -euo pipefail
# Ссылка восстановления и её токен не должны попасть в трассировку, даже если скрипт
# запустили с bash -x: выключаем её до первой чувствительной команды.
set +x

# Приёмка развёртывания: Caddy пропускает к хабу только его собственный вход и вычищает
# поддельные заголовки. Запускается при развёртывании и после каждого изменения Caddy.
# Cookie владельца на диске не нужна.

usage() {
    cat >&2 <<'EOF'
Использование: check-proxy.sh <origin> [--positive [--installer]]

<origin> — внешний адрес, например https://hub.example.com.

Без флага — только проверки без сеанса:
  - GET /api/v1/me отвечает JSON 401 unauthenticated самого хаба (не 401/302/HTML от Caddy);
  - поддельные Remote-User (логин владельца), X-Canterlot-Proxy, X-Canterlot-Client-Ip
    и X-Forwarded-For не дают входа, и ни один ответ не несёт X-Canterlot-Proxy-Leak;
  - GET / отдаёт 200 и HTML.

--positive — дополнительно вход и выход: на хосте хаба (ssh HUB_SSH, как у scripts/deploy)
  выпускается ссылка восстановления, скрипт входит по ней во временный jar, проверяет
  /api/v1/me и адрес клиента в /api/v1/auth/sessions, выходит и удаляет jar. Ссылка
  остаётся только в переменной скрипта и нигде не печатается.
  Внимание: вход создаёт сеанс, владельцу придёт push о входе; новая ссылка отменяет
  прежнюю неиспользованную ссылку владельца.

--installer — хаб поставлен установщиком (compose): при --positive ссылка выпускается
  через docker compose на хосте HUB_SSH по раскладке установщика, без native-пути.
  Только вместе с --positive и не повторяется: без входа режим установщика не проверяется.

Окружение:
  EXPECTED_LOGIN  логин владельца: им подделывается Remote-User, с ним сверяется /api/v1/me
                  (без значения подделывается «owner»).
  HUB_SSH  хост хаба для --positive (умолчание — scripts/deploy/deploy.conf).
  HUB_CURRENT, HUB_CONFIG  пути native-хаба для --positive.
                  Для --installer не используются: пути берутся из раскладки установщика.
EOF
    exit 2
}

fail() {
    printf 'check-proxy: FAIL: %s\n' "$*" >&2
    exit 1
}

origin=""
positive=0
installer=0
while (($#)); do
    case "$1" in
        --positive)
            ((positive == 0)) || usage
            positive=1
            shift
            ;;
        --installer)
            ((installer == 0)) || usage
            installer=1
            shift
            ;;
        -h | --help) usage ;;
        -*) usage ;;
        *) [[ -z $origin ]] || usage; origin=${1%/}; shift ;;
    esac
done
[[ $origin =~ ^https?://[^/[:space:]]+$ ]] || usage
if ((installer && !positive)); then
    printf 'check-proxy: --installer requires --positive\n' >&2
    usage
fi
for tool in curl jq; do
    command -v "$tool" >/dev/null || { printf 'check-proxy: %s is required\n' "$tool" >&2; exit 2; }
done
forged_login=${EXPECTED_LOGIN:-owner}

work=$(mktemp -d)
body="$work/body"
headers="$work/headers"
jar="$work/jar"
signed_in=0

# Удаляются только файлы, созданные этим скриптом в собственном каталоге mktemp.
cleanup() {
    if ((signed_in)); then
        curl -sS --max-time 15 -o /dev/null -b "$jar" -c "$jar" \
            -H "Origin: $origin" -H 'X-Canterlot-Client: 1' \
            -X POST "$origin/api/v1/auth/logout" >/dev/null 2>&1 || true
    fi
    rm -f -- "$body" "$headers" "$jar"
    rmdir -- "$work" || printf 'check-proxy: WARN: temporary directory %s is not empty\n' "$work" >&2
}
trap cleanup EXIT

# request <метод> <путь> [аргументы curl…]: тело в $body, заголовки в $headers, код в stdout.
request() {
    local method=$1 path=$2
    shift 2
    : >"$headers"
    # При сбое соединения curl сам печатает код 000. В режиме установщика сетевые
    # ошибки curl печатают адрес, поэтому их не показываем; native-режим не меняем.
    if ((installer)); then
        curl -sS --max-time 15 -o "$body" -D "$headers" -w '%{http_code}' -X "$method" "$@" "$origin$path" 2>/dev/null || true
    else
        curl -sS --max-time 15 -o "$body" -D "$headers" -w '%{http_code}' -X "$method" "$@" "$origin$path" || true
    fi
}

has_header() { grep -qi "^$1:" "$headers"; }

no_leak() {
    if has_header X-Canterlot-Proxy-Leak; then
        fail "$1: the hub received Remote-User (X-Canterlot-Proxy-Leak): Caddy must strip Remote-*"
    fi
}

# Ответ — собственный JSON-401 хаба с одним из кодов $2… (а не вход Caddy).
expect_hub_401() {
    local label=$1 status=$2
    shift 2
    if has_header WWW-Authenticate; then
        fail "$label: HTTP $status with WWW-Authenticate: Caddy basic_auth still answers instead of the hub"
    fi
    [[ $status == 401 ]] || fail "$label: HTTP $status, expected the hub's 401"
    local codes
    codes=$(printf '%s\n' "$@" | jq -R . | jq -sc .)
    jq -e --argjson codes "$codes" '
        type == "object"
        and (.error | type == "object")
        and (.error.code as $c | $codes | index($c) != null)
        and (.error.correlation_id | type == "string")
    ' "$body" >/dev/null 2>&1 || fail "$label: 401 is not the hub's JSON error ($*): an auth layer in front of the hub?"
}

uuid_re='^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'

# --- без сеанса ---
status=$(request GET /api/v1/me)
expect_hub_401 "GET /api/v1/me without a session" "$status" unauthenticated
no_leak "GET /api/v1/me without a session"

# Только Remote-User: так виден пропуск Remote-* даже при верном секрете прокси (откат на <= 1.29).
status=$(request GET /api/v1/me -H "Remote-User: $forged_login" -H 'Remote-Groups: admins')
expect_hub_401 "forged Remote-User" "$status" unauthenticated
no_leak "forged Remote-User"

status=$(request GET /api/v1/me \
    -H "Remote-User: $forged_login" -H 'Remote-Groups: admins' \
    -H 'X-Canterlot-Proxy: forged' -H 'X-Canterlot-Client-Ip: 203.0.113.7' \
    -H 'X-Forwarded-For: 127.0.0.1')
expect_hub_401 "forged proxy headers" "$status" unauthenticated
no_leak "forged proxy headers"

status=$(request GET /)
[[ $status == 200 ]] || fail "GET / returned HTTP $status, expected 200 (the PWA shell is public)"
grep -qi '^content-type:[[:space:]]*text/html' "$headers" || fail "GET / is not HTML"

printf 'check-proxy: OK without a session (hub 401 unauthenticated, forged headers stripped, / is HTML)\n'
((positive)) || exit 0

# --- вход по одноразовой ссылке восстановления ---
deploy_lib="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/deploy/lib.sh"
# shellcheck disable=SC1090,SC1091 # lib.sh лежит в scripts/deploy и сам читает deploy.conf
source "$deploy_lib"

# Раскладка установщика фиксирована. hub — сервис compose (stack.rs), не имя контейнера:
# docker compose сам находит контейнер сервиса.
compose_file=/etc/canterlot/compose/compose.yaml
installer_bin=/opt/canterlot/hub/current/bin/canterlot-hub
installer_config=/etc/canterlot/hub/hub.toml
if ((installer)); then
    remote="docker compose -f $(shq "$compose_file") exec -T hub $(shq "$installer_bin") auth recovery-link --config $(shq "$installer_config") --minutes 5"
    link_error="the installer recovery link failed"
    parse_error="unexpected output of the installer recovery-link command (not printed)"
else
    remote="runuser -u canterlot -- $(shq "$HUB_CURRENT/bin/canterlot-hub") auth recovery-link --config $(shq "$HUB_CONFIG") --minutes 5"
    link_error="canterlot-hub auth recovery-link failed on $HUB_SSH"
    parse_error="unexpected output of canterlot-hub auth recovery-link (not printed)"
fi
# Трассировку выключаем ещё раз прямо перед ссылкой: источник мог включить её снова.
set +x
if ((installer)); then
    # Чужой stderr (ssh, compose) может содержать хост, ссылку или токен: не показываем.
    link=$(ssh_hub "$remote" 2>/dev/null) || fail "$link_error"
else
    link=$(ssh_hub "$remote") || fail "$link_error"
fi
if [[ ! $link =~ ^(https?://[^/#[:space:]]+)/recover#([A-Za-z0-9_-]{43})$ ]]; then
    link=""
    fail "$parse_error"
fi
link_origin=${BASH_REMATCH[1]}
token=${BASH_REMATCH[2]}
link=""
if ((installer)); then
    [[ $link_origin == "$origin" ]] || fail "the installer hub issues links for another origin ([auth].origin)"
else
    [[ $link_origin == "$origin" ]] || fail "the hub issues links for $link_origin, not $origin ([auth].origin)"
fi

: >"$jar"
status=$(printf '{"token":"%s"}' "$token" | request POST /api/v1/auth/recovery \
    -b "$jar" -c "$jar" -A canterlot-check-proxy \
    -H "Origin: $origin" -H 'X-Canterlot-Client: 1' -H 'Content-Type: application/json' \
    --data-binary @-)
token=""
[[ $status == 200 ]] || fail "POST /api/v1/auth/recovery returned HTTP $status"
signed_in=1
no_leak "POST /api/v1/auth/recovery"

status=$(request GET /api/v1/me -b "$jar" -c "$jar")
[[ $status == 200 ]] || fail "GET /api/v1/me with the new session returned HTTP $status"
jq -e --arg re "$uuid_re" '
    type == "object"
    and (keys == ["login", "owner_id", "session_id"])
    and (.owner_id | type == "string" and test($re))
    and (.session_id | type == "string" and test($re))
    and (.login | type == "string" and length > 0)
' "$body" >/dev/null || fail "unexpected body of /api/v1/me"
login=$(jq -r .login "$body")
session_id=$(jq -r .session_id "$body")
if [[ -n ${EXPECTED_LOGIN:-} && $login != "$EXPECTED_LOGIN" ]]; then
    fail "login differs from EXPECTED_LOGIN"
fi

status=$(request GET /api/v1/auth/sessions -b "$jar" -c "$jar")
[[ $status == 200 ]] || fail "GET /api/v1/auth/sessions returned HTTP $status"
jq -e --arg sid "$session_id" '.current_id == $sid and ([.sessions[] | select(.current and .id == $sid)] | length == 1)' \
    "$body" >/dev/null || fail "the sessions list does not mark this session as current"
client_ip=$(jq -r --arg sid "$session_id" '.sessions[] | select(.id == $sid) | .last_ip // ""' "$body")
# Пустой адрес — Caddy не передаёт header_up X-Canterlot-Client-Ip (или секрет прокси не совпал).
[[ -n $client_ip ]] || fail "the hub does not know the client IP of this session: add header_up X-Canterlot-Client-Ip to Caddy"
case $client_ip in
    10.* | 192.168.* | 172.1[6-9].* | 172.2[0-9].* | 172.3[01].* | 127.* | f[cd]*:* | ::1)
        if ((installer)); then
            # Адрес установщика не печатаем: предупреждение остаётся полезным без него.
            printf 'check-proxy: WARN: the hub sees a private client IP: fine from the LAN, a NAT/docker address otherwise\n' >&2
        else
            printf 'check-proxy: WARN: the hub sees a private client IP %s: fine from the LAN, a NAT/docker address otherwise\n' "$client_ip" >&2
        fi ;;
esac

status=$(request POST /api/v1/auth/logout -b "$jar" -c "$jar" -H "Origin: $origin" -H 'X-Canterlot-Client: 1')
[[ $status == 200 ]] || fail "POST /api/v1/auth/logout returned HTTP $status"
signed_in=0
status=$(request GET /api/v1/me -b "$jar" -c "$jar")
expect_hub_401 "GET /api/v1/me after logout" "$status" unauthenticated session_revoked

if ((installer)); then
    # Успех установщика не печатает адрес, логин, сеанс и адрес клиента.
    printf 'check-proxy: OK sign-in through the installer stack, logged out\n'
else
    printf 'check-proxy: OK sign-in (login %s, session %s, client IP %s), logged out\n' "$login" "$session_id" "$client_ip"
fi
