#!/usr/bin/env bash
# Проверки entrypoint образа web с подставным caddy: выбор Caddyfile по CANTERLOT_TLS,
# адрес сайта из CANTERLOT_ORIGIN и экспорт пути корневого сертификата внутреннего УЦ.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../../.."
entrypoint=docker/compose/web/entrypoint.sh

# Свой каталог на каждый прогон: параллельные прогоны (гейт и сессии агентов на одной
# машине) не удаляют файлы друг друга.
tmp=$(mktemp -d /tmp/canterlot-aio-web-entrypoint-test.XXXXXX)
trap 'rm -rf -- "$tmp"' EXIT
mkdir -p "$tmp/bin"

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
printf 'sni=%s\n' "${CANTERLOT_SNI-<unset>}" >>"$CAPTURE"
printf 'ca=%s\n' "${CANTERLOT_INTERNAL_CA_FILE-<unset>}" >>"$CAPTURE"
printf 'ws=%s\n' "${CANTERLOT_WS_ORIGIN-<unset>}" >>"$CAPTURE"
printf 'email=%s\n' "${CANTERLOT_ACME_EMAIL-<unset>}" >>"$CAPTURE"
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
expect_sni() { expect_line "sni=$1" "$capture"; }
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

# Отказ: код не ноль, названа переменная, caddy не запущен.
expect_refusal() {
    local what=$1 message=$2
    [[ $status -ne 0 ]] || fail "$what: значение принято: $(cat "$capture")"
    grep -qF -- "$message" "$err" || fail "$what: нет «$message»: $(cat "$err")"
    [[ ! -s "$capture" ]] || fail "$what: caddy запущен при отказе"
}

# Caddy раскрывает `{$CANTERLOT_SITE}` до разбора файла: кавычки, скобки и пробелы в
# значении меняли бы конфигурацию. Принимается только scheme://host[:port], как у хаба.
entrypoint_refuses_malformed_origins() {
    local mode origin
    for mode in acme internal; do
        for origin in \
            'https://canterlot.lan {' 'https://canter lot.lan' $'https://canterlot.lan\n:80' \
            $'https://canterlot.lan\ttls' 'https://canterlot.lan"' "https://canterlot.lan'" \
            'https://canterlot.lan`' 'https://canterlot.lan}' 'https://{$HOME}' \
            'https://canterlot.lan,example.org' 'https://*.lan' 'https://' 'https:///' \
            'https://.lan' 'https://-x.lan' 'https://a..lan' 'https://canterlot.lan:' \
            'https://canterlot.lan:0' 'https://canterlot.lan:65536' 'https://canterlot.lan:84a' \
            'https://canterlot.lan:443:1' 'https://[2001:db8::1' 'https://[2001:db8::g]' \
            'https://[canterlot.lan]' 'https://[2001:db8::1]x' 'https://owner@canterlot.lan' \
            'https://canterlot.lan/app' 'https://canterlot.lan//' 'https://canterlot.lan?x=1' \
            'https://canterlot.lan#x' 'https://canterlot.lan\' 'https://сайт.рф'; do
            run CANTERLOT_TLS="$mode" CANTERLOT_ORIGIN="$origin"
            expect_refusal "$mode $(printf %q "$origin")" 'CANTERLOT_ORIGIN must be scheme://host[:port]'
        done
    done
    run CANTERLOT_TLS=acme CANTERLOT_ORIGIN=ftp://canterlot.lan
    expect_refusal ftp 'CANTERLOT_ORIGIN must use http or https'
    ok entrypoint_refuses_malformed_origins
}

entrypoint_refuses_scheme_that_contradicts_tls_mode() {
    run CANTERLOT_TLS=off CANTERLOT_ORIGIN=https://localhost:8480
    expect_refusal off 'CANTERLOT_TLS=off needs an http origin'
    run CANTERLOT_TLS=acme CANTERLOT_ORIGIN=http://canterlot.lan
    expect_refusal acme 'CANTERLOT_TLS=acme needs an https origin'
    run CANTERLOT_TLS=internal CANTERLOT_ORIGIN=http://canterlot.lan
    expect_refusal internal 'CANTERLOT_TLS=internal needs an https origin'
    ok entrypoint_refuses_scheme_that_contradicts_tls_mode
}

entrypoint_exports_canonical_host() {
    local origin site
    while read -r origin site; do
        run CANTERLOT_TLS=internal CANTERLOT_ORIGIN="$origin"
        [[ $status -eq 0 ]] || fail "$origin отказал: $(cat "$err")"
        expect_site "$site"
    done <<'CASES'
HTTPS://Canterlot.LAN:8443/ canterlot.lan
https://192.0.2.10 192.0.2.10
https://my_host-1.example.internal. my_host-1.example.internal.
https://[2001:DB8::1]:8443 [2001:db8::1]
CASES
    # Пробелы по краям хаб отбрасывает; образ web делает так же.
    run CANTERLOT_TLS=internal CANTERLOT_ORIGIN='  https://canterlot.lan '
    [[ $status -eq 0 ]] || fail "пробелы по краям: $(cat "$err")"
    expect_site canterlot.lan
    ok entrypoint_exports_canonical_host
}

# Почта тоже подставляется в Caddyfile до разбора.
entrypoint_restricts_acme_email() {
    local email
    for email in 'owner@example.com"' 'ow ner@example.com' $'owner@example.com\n}' \
        '{$HOME}@example.com' 'owner@exa{mple.com' 'owner' 'owner@' '@example.com' \
        'a@b@example.com' 'owner@example.com\'; do
        run CANTERLOT_TLS=acme CANTERLOT_ORIGIN=https://canterlot.lan CANTERLOT_ACME_EMAIL="$email"
        expect_refusal "email $(printf %q "$email")" 'CANTERLOT_ACME_EMAIL must be a plain email address'
    done
    for email in '' 'Owner.Name+acme_1@mail.example-host.com'; do
        run CANTERLOT_TLS=acme CANTERLOT_ORIGIN=https://canterlot.lan CANTERLOT_ACME_EMAIL="$email"
        [[ $status -eq 0 ]] || fail "почта «$email» отклонена: $(cat "$err")"
        expect_line "email=$email" "$capture"
    done
    # Вне acme почта в файл не подставляется и запуску не мешает.
    run CANTERLOT_ACME_EMAIL='not an email'
    [[ $status -eq 0 ]] || fail "off отказал из-за почты: $(cat "$err")"
    ok entrypoint_restricts_acme_email
}

# Источник WebSocket для CSP сохраняет опубликованный порт и берёт схему от origin.
entrypoint_exports_websocket_origin() {
    local mode origin ws
    while read -r mode origin ws; do
        run CANTERLOT_TLS="$mode" CANTERLOT_ORIGIN="$origin"
        [[ $status -eq 0 ]] || fail "$origin отказал: $(cat "$err")"
        expect_line "ws=$ws" "$capture"
    done <<'CASES'
off http://localhost:8480 ws://localhost:8480
off http://127.0.0.1:80/ ws://127.0.0.1
acme https://canterlot.lan:8443 wss://canterlot.lan:8443
acme HTTPS://Canterlot.LAN:443 wss://canterlot.lan
internal https://canterlot.lan:08443 wss://canterlot.lan:8443
internal https://canterlot.lan:80 wss://canterlot.lan:80
internal https://[2001:db8::1]:8443 wss://[2001:db8::1]:8443
CASES
    run
    expect_line "ws=ws://localhost:8480" "$capture"
    ok entrypoint_exports_websocket_origin
}

# default_sni не принимает скобки IPv6: имя для него — голый адрес; для имени и IPv4
# оно совпадает с адресом сайта.
entrypoint_exports_bare_sni_for_ipv6() {
    local origin site sni
    while read -r origin site sni; do
        run CANTERLOT_TLS=internal CANTERLOT_ORIGIN="$origin"
        [[ $status -eq 0 ]] || fail "$origin отказал: $(cat "$err")"
        expect_site "$site"
        expect_sni "$sni"
    done <<'CASES'
https://[2001:db8::1]:8443 [2001:db8::1] 2001:db8::1
HTTPS://[2001:DB8::2]/ [2001:db8::2] 2001:db8::2
https://192.0.2.10 192.0.2.10 192.0.2.10
https://canterlot.lan canterlot.lan canterlot.lan
CASES
    ok entrypoint_exports_bare_sni_for_ipv6
}

entrypoint_off_refuses_lan_origin
entrypoint_off_accepts_loopback_origin
entrypoint_off_is_the_default
entrypoint_acme_sets_site
entrypoint_origin_with_trailing_slash_sets_host
entrypoint_internal_exports_root_ca_path
entrypoint_internal_with_path_sets_host
entrypoint_refuses_unknown_tls_mode
entrypoint_refuses_origin_without_scheme
entrypoint_refuses_malformed_origins
entrypoint_refuses_scheme_that_contradicts_tls_mode
entrypoint_exports_canonical_host
entrypoint_exports_bare_sni_for_ipv6
entrypoint_restricts_acme_email
entrypoint_exports_websocket_origin
