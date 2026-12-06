#!/bin/sh
# Точка входа образа web: выбирает испечённый Caddyfile по CANTERLOT_TLS и передаёт Caddy
# адрес сайта, имя для default_sni и источник WebSocket из CANTERLOT_ORIGIN. Три файла Caddyfile.{off,acme,internal} печатает
# `canterlot aio-caddyfile`, поэтому установщик и образ делят один источник разметки.
#
# Caddy раскрывает `{$ПЕРЕМЕННАЯ}` до разбора файла, поэтому всё, что туда подставляется,
# сначала проверяется по списку допустимых символов: кавычки, скобки и пробелы меняли бы
# саму конфигурацию.
#
# Окружение (контракт с compose.yaml):
#   CANTERLOT_TLS     off | acme | internal, по умолчанию off;
#   CANTERLOT_ORIGIN  origin PWA вида scheme://host[:port], по умолчанию
#                     http://localhost:8480; off требует http, остальные режимы — https;
#   CANTERLOT_ACME_EMAIL  необязательная почта ACME.
set -eu
# Диапазоны в шаблонах case — только ASCII, какая бы локаль ни пришла из окружения.
LC_ALL=C

die() {
    echo "canterlot-web: $*" >&2
    exit 1
}

# Пробелы по краям отбрасывает и хаб.
trim() {
    value=${1#"${1%%[![:space:]]*}"}
    printf '%s' "${value%"${value##*[![:space:]]}"}"
}

mode=$(trim "${CANTERLOT_TLS-}")
mode=${mode:-off}
case $mode in
    off | acme | internal) ;;
    *) die "CANTERLOT_TLS must be off, acme or internal, got '$mode'" ;;
esac

given=$(trim "${CANTERLOT_ORIGIN-}")
given=${given:-http://localhost:8480}
invalid_origin() {
    die "CANTERLOT_ORIGIN must be scheme://host[:port], got '$given'"
}
origin=$(printf '%s' "$given" | tr 'A-Z' 'a-z')
case $origin in
    http://*) scheme=http ;;
    https://*) scheme=https ;;
    *://*) die "CANTERLOT_ORIGIN must use http or https, got '$given'" ;;
    *) die "CANTERLOT_ORIGIN must include a scheme, got '$given'" ;;
esac
authority=${origin#*://}
authority=${authority%/}

# Хост проверяется целиком: путь, запрос, учётные данные и всё прочее в него не входит
# и поэтому отвергается списком символов.
case $authority in
    \[*\]*)
        site=${authority%%]*}]
        address=${site#[}
        address=${address%]}
        case $address in
            *[!0-9a-f:.]*) invalid_origin ;;
            *:*) ;;
            *) invalid_origin ;;
        esac
        # default_sni не принимает скобки: там нужен голый адрес.
        sni=$address
        ;;
    *)
        site=${authority%%:*}
        case $site in
            '' | .* | -* | *..* | *[!a-z0-9._-]*) invalid_origin ;;
        esac
        sni=$site
        ;;
esac
tail=${authority#"$site"}
port=
case $tail in
    '') ;;
    :*)
        port=${tail#:}
        case $port in
            '' | *[!0-9]* | ??????*) invalid_origin ;;
        esac
        if [ "$port" -lt 1 ] || [ "$port" -gt 65535 ]; then
            invalid_origin
        fi
        ;;
    *) invalid_origin ;;
esac

if [ "$mode" = off ]; then
    case $site in
        localhost | 127.0.0.1) ;;
        *)
            # Вне localhost защищённые cookie и WebAuthn требуют HTTPS; молча выдать
            # HTTP значило бы сломать вход без объяснения причины.
            die "CANTERLOT_TLS=off needs a localhost origin"
            ;;
    esac
    [ "$scheme" = http ] || die "CANTERLOT_TLS=off needs an http origin, got '$given'"
else
    [ "$scheme" = https ] || die "CANTERLOT_TLS=$mode needs an https origin, got '$given'"
fi

# Адрес сайта Caddy — без порта: порт публикует compose. Источнику WebSocket в CSP нужны
# схема и опубликованный порт, как в origin браузера: без нулей впереди и порта по умолчанию.
while [ "${port#0}" != "$port" ]; do
    port=${port#0}
done
case $scheme:$port in
    http: | http:80) ws=ws://$site ;;
    https: | https:443) ws=wss://$site ;;
    http:*) ws=ws://$site:$port ;;
    *) ws=wss://$site:$port ;;
esac

CANTERLOT_SITE=$site
CANTERLOT_SNI=$sni
CANTERLOT_WS_ORIGIN=$ws
export CANTERLOT_SITE CANTERLOT_SNI CANTERLOT_WS_ORIGIN

if [ "$mode" = acme ]; then
    # Само значение не печатается: это личный адрес.
    email=$(trim "${CANTERLOT_ACME_EMAIL-}")
    if [ -n "$email" ]; then
        bad_email="CANTERLOT_ACME_EMAIL must be a plain email address"
        case $email in
            *[!A-Za-z0-9._%+@-]* | *@*@*) die "$bad_email" ;;
            ?*@?*) ;;
            *) die "$bad_email" ;;
        esac
    fi
    CANTERLOT_ACME_EMAIL=$email
    export CANTERLOT_ACME_EMAIL
fi

if [ "$mode" = internal ]; then
    # Внутренний УЦ Caddy хранит корневой сертификат в caddy-data; путь не зависит от
    # имени сайта. Пользователь забирает файл из тома и ставит его на телефон.
    CANTERLOT_INTERNAL_CA_FILE=/data/caddy/pki/authorities/local/root.crt
    export CANTERLOT_INTERNAL_CA_FILE
    echo "canterlot-web: internal CA root: $CANTERLOT_INTERNAL_CA_FILE" >&2
fi

exec caddy run --config "/etc/caddy/Caddyfile.$mode" --adapter caddyfile
