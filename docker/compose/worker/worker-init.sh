#!/bin/sh
# Одноразовый сервис worker-init (от root): отдаёт том worker-home пользователю воркера
# CANTERLOT_UID:GID, в том числе после смены uid, и пустой каталог проектов, который
# docker создал от root на месте отсутствующего bind-каталога.
#
# Окружение: CANTERLOT_UID и CANTERLOT_GID (по умолчанию 1000; 0 запрещён: агенты в
# режиме bypass получили бы root на томах).
set -eu

die() {
    echo "worker-init: $*" >&2
    exit 1
}

id_of() {
    value=$(printf '%s' "${1-}" | tr -d '[:space:]')
    value=${value:-1000}
    case $value in
        '' | *[!0-9]* | 0 | ??????????*) die "$2 must be a non-zero numeric id, got '$value'" ;;
    esac
    printf '%s' "$value"
}

uid=$(id_of "${CANTERLOT_UID-}" CANTERLOT_UID)
gid=$(id_of "${CANTERLOT_GID-}" CANTERLOT_GID)
home=/home/canterlot

# Обход только внутри тома (-xdev); ссылки не разыменовываются: chown -R по умолчанию
# идёт с -P, а -h меняет владельца самой ссылки.
if [ -n "$(find "$home" -xdev \( ! -uid "$uid" -o ! -gid "$gid" \) -print -quit)" ]; then
    echo "worker-init: giving $home to $uid:$gid" >&2
    chown -R -h "$uid:$gid" "$home"
fi
chmod 0750 "$home"

if [ -d /workspace ] && [ "$(stat -c %u /workspace)" = 0 ] && [ -z "$(ls -A /workspace)" ]; then
    echo "worker-init: giving the empty /workspace to $uid:$gid" >&2
    chown "$uid:$gid" /workspace
fi
