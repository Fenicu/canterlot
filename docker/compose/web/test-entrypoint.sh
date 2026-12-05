#!/usr/bin/env bash
# Проверки entrypoint образа web с подставным caddy: выбор Caddyfile по CANTERLOT_TLS,
# адрес сайта из CANTERLOT_ORIGIN и экспорт пути корневого сертификата внутреннего УЦ.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../../.."
entrypoint=docker/compose/web/entrypoint.sh

# Литеральный путь: тест удаляет только свой каталог и только с меткой.
tmp=/tmp/canterlot-aio-web-entrypoint-test
if [[ -e "$tmp" ]]; then
    [[ -f "$tmp/.canterlot-aio-web-entrypoint-test" ]] || {
        echo "FATAL: $tmp занят не этим тестом" >&2
        exit 1
    }
    rm -rf "$tmp"
fi
mkdir -p "$tmp/bin"
: >"$tmp/.canterlot-aio-web-entrypoint-test"
trap 'rm -rf /tmp/canterlot-aio-web-entrypoint-test' EXIT

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
ok() { printf 'ok %s\n' "$*"; }

capture=$tmp/capture
out=$tmp/out
err=$tmp/err

# caddy только записывает аргументы и окружение: файлы Caddyfile в тесте не нужны.
cat >"$tmp/bin/caddy" <<'STUB'
#!/bin/sh
printf 'args=%s\n' "$*" >"$CAPTURE"
printf 'site=%s\n' "${CANTERLOT_SITE-<unset>}" >>"$CAPTURE"
printf 'ca=%s\n' "${CANTERLOT_INTERNAL_CA_FILE-<unset>}" >>"$CAPTURE"
exit 0
STUB
chmod 0755 "$tmp/bin/caddy"

status=0
run() {
    : >"$capture"
    : >"$out"
    : >"$err"
    status=0
    env -i PATH="$tmp/bin:$PATH" CAPTURE="$capture" "$@" sh "$entrypoint" \
        >"$out" 2>"$err" || status=$?
}

expect_line() {
    local want=$1 file=$2
    grep -qxF -- "$want" "$file" || fail "нет строки «$want» в $file: $(cat "$file")"
}

expect_arg() { expect_line "args=$1" "$capture"; }
expect_site() { expect_line "site=$1" "$capture"; }
expect_ca() { expect_line "ca=$1" "$capture"; }

entrypoint_off_refuses_lan_origin() {
    run CANTERLOT_TLS=off CANTERLOT_ORIGIN=https://canterlot.lan
    [[ $status -ne 0 ]] || fail "off с нелокальным origin завершился успешно"
    expect_line "canterlot-web: CANTERLOT_TLS=off needs a localhost origin" "$err"
    [[ ! -s "$capture" ]] || fail "caddy запущен при отказе"
    ok entrypoint_off_refuses_lan_origin
}

entrypoint_off_accepts_loopback_origin() {
    run CANTERLOT_TLS=off CANTERLOT_ORIGIN=http://127.0.0.1:8480
    [[ $status -eq 0 ]] || fail "off с 127.0.0.1 отказал: $(cat "$err")"
    expect_arg "run --config /etc/caddy/Caddyfile.off --adapter caddyfile"
    expect_site 127.0.0.1
    ok entrypoint_off_accepts_loopback_origin
}

entrypoint_off_is_the_default() {
    run
    [[ $status -eq 0 ]] || fail "режим по умолчанию отказал: $(cat "$err")"
    expect_arg "run --config /etc/caddy/Caddyfile.off --adapter caddyfile"
    expect_site localhost
    ok entrypoint_off_is_the_default
}

entrypoint_acme_sets_site() {
    run CANTERLOT_TLS=acme CANTERLOT_ORIGIN=https://canterlot.lan:8443
    [[ $status -eq 0 ]] || fail "acme отказал: $(cat "$err")"
    expect_arg "run --config /etc/caddy/Caddyfile.acme --adapter caddyfile"
    expect_site canterlot.lan
    expect_ca "<unset>"
    ok entrypoint_acme_sets_site
}

entrypoint_origin_with_path_sets_host() {
    run CANTERLOT_TLS=acme CANTERLOT_ORIGIN=https://canterlot.lan/app
    [[ $status -eq 0 ]] || fail "origin с путём отказал: $(cat "$err")"
    expect_site canterlot.lan
    ok entrypoint_origin_with_path_sets_host
}

entrypoint_origin_with_trailing_slash_sets_host() {
    run CANTERLOT_TLS=acme CANTERLOT_ORIGIN=https://canterlot.lan/
    [[ $status -eq 0 ]] || fail "origin со слешем отказал: $(cat "$err")"
    expect_site canterlot.lan
    ok entrypoint_origin_with_trailing_slash_sets_host
}

entrypoint_internal_exports_root_ca_path() {
    run CANTERLOT_TLS=internal CANTERLOT_ORIGIN=https://canterlot.lan
    [[ $status -eq 0 ]] || fail "internal отказал: $(cat "$err")"
    expect_arg "run --config /etc/caddy/Caddyfile.internal --adapter caddyfile"
    expect_site canterlot.lan
    expect_ca /data/caddy/pki/authorities/local/root.crt
    grep -qF '/data/caddy/pki/authorities/local/root.crt' "$err" \
        || fail "путь к корневому сертификату не напечатан"
    ok entrypoint_internal_exports_root_ca_path
}

entrypoint_internal_with_path_sets_host() {
    run CANTERLOT_TLS=internal CANTERLOT_ORIGIN=https://canterlot.lan/
    [[ $status -eq 0 ]] || fail "internal со слешем отказал: $(cat "$err")"
    expect_site canterlot.lan
    ok entrypoint_internal_with_path_sets_host
}

entrypoint_refuses_unknown_tls_mode() {
    run CANTERLOT_TLS=external CANTERLOT_ORIGIN=https://canterlot.lan
    [[ $status -ne 0 ]] || fail "неизвестный режим TLS принят"
    grep -qF 'CANTERLOT_TLS must be off, acme or internal' "$err" \
        || fail "нет сообщения о неизвестном режиме: $(cat "$err")"
    ok entrypoint_refuses_unknown_tls_mode
}

entrypoint_refuses_origin_without_scheme() {
    run CANTERLOT_TLS=internal CANTERLOT_ORIGIN=canterlot.lan
    [[ $status -ne 0 ]] || fail "origin без схемы принят"
    grep -qF 'CANTERLOT_ORIGIN must include a scheme' "$err" \
        || fail "нет сообщения о схеме: $(cat "$err")"
    ok entrypoint_refuses_origin_without_scheme
}

entrypoint_off_refuses_lan_origin
entrypoint_off_accepts_loopback_origin
entrypoint_off_is_the_default
entrypoint_acme_sets_site
entrypoint_origin_with_path_sets_host
entrypoint_origin_with_trailing_slash_sets_host
entrypoint_internal_exports_root_ca_path
entrypoint_internal_with_path_sets_host
entrypoint_refuses_unknown_tls_mode
entrypoint_refuses_origin_without_scheme
