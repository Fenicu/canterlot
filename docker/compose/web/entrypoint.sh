#!/bin/sh
# Точка входа образа web: выбирает испечённый Caddyfile по CANTERLOT_TLS и передаёт Caddy
# адрес сайта из CANTERLOT_ORIGIN. Три файла Caddyfile.{off,acme,internal} печатает
# `canterlot aio-caddyfile`, поэтому установщик и образ делят один источник разметки.
#
# Окружение (контракт с compose.yaml):
#   CANTERLOT_TLS     off | acme | internal, по умолчанию off;
#   CANTERLOT_ORIGIN  origin PWA со схемой, по умолчанию http://localhost:8480;
#   CANTERLOT_ACME_EMAIL  необязательная почта ACME; Caddy читает её сам.
set -eu

mode=${CANTERLOT_TLS:-off}
case $mode in
    off | acme | internal) ;;
    *)
        echo "canterlot-web: CANTERLOT_TLS must be off, acme or internal, got '$mode'" >&2
        exit 1
        ;;
esac

origin=${CANTERLOT_ORIGIN:-http://localhost:8480}
case $origin in
    *://*) rest=${origin#*://} ;;
    *)
        echo "canterlot-web: CANTERLOT_ORIGIN must include a scheme, got '$origin'" >&2
        exit 1
        ;;
esac
# В адресе сайта Caddy нужен только хост: порт публикует compose, путь и слеш к сайту
# не относятся. Учётные данные из origin тоже отбрасываются.
rest=${rest%%/*}
case $rest in
    *@*) rest=${rest##*@} ;;
esac
case $rest in
    \[*\]:*) site=${rest%%]:*}] ;;
    \[*\]*) site=$rest ;;
    *:*) site=${rest%%:*} ;;
    *) site=$rest ;;
esac
if [ -z "$site" ]; then
    echo "canterlot-web: CANTERLOT_ORIGIN has no host, got '$origin'" >&2
    exit 1
fi

if [ "$mode" = off ]; then
    case $site in
        localhost | 127.0.0.1) ;;
        *)
            # Вне localhost защищённые cookie и WebAuthn требуют HTTPS; молча выдать
            # HTTP значило бы сломать вход без объяснения причины.
            echo "canterlot-web: CANTERLOT_TLS=off needs a localhost origin" >&2
            exit 1
            ;;
    esac
fi

CANTERLOT_SITE=$site
export CANTERLOT_SITE

if [ "$mode" = internal ]; then
    # Внутренний УЦ Caddy хранит корневой сертификат в caddy-data; путь не зависит от
    # имени сайта. Пользователь забирает файл из тома и ставит его на телефон.
    CANTERLOT_INTERNAL_CA_FILE=/data/caddy/pki/authorities/local/root.crt
    export CANTERLOT_INTERNAL_CA_FILE
    echo "canterlot-web: internal CA root: $CANTERLOT_INTERNAL_CA_FILE" >&2
fi

exec caddy run --config "/etc/caddy/Caddyfile.$mode" --adapter caddyfile
