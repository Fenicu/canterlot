#!/bin/sh
# Точка входа образа воркера (от CANTERLOT_UID:GID, не от root). Перед запуском
# воркера ставит закреплённые выпуском CLI в том worker-home; сбой установки воркер не
# останавливает: CLI без версии показывается «не установлен», повтор — перезапуск воркера.
#
# Окружение (контракт с compose.yaml):
#   HOME                        /home/canterlot, том worker-home;
#   XDG_RUNTIME_DIR             tmpfs 0700 пользователя воркера;
#   CANTERLOT_CLI_<ИМЯ>         необязательная версия вместо закреплённой (CLAUDE, CODEX,
#                               OPENCODE, PI); пустое значение — как отсутствующее.
set -eu

manifest=/usr/share/canterlot/cli-manifest.json
prefix=${HOME:?HOME is not set}/.local/share/canterlot-cli

# compose передаёт незаданные переменные пустыми, а `cli ensure` считает пустую версию
# ошибкой.
for name in CLAUDE CODEX OPENCODE PI; do
    eval "value=\${CANTERLOT_CLI_$name-}"
    if [ -z "$value" ]; then
        unset "CANTERLOT_CLI_$name"
    fi
done

# uid не из образа: запись passwd через nss_wrapper, иначе ssh и Node не знают пользователя.
uid=$(id -u)
gid=$(id -g)
if ! getent passwd "$uid" >/dev/null 2>&1; then
    nss_dir=${XDG_RUNTIME_DIR:-/tmp}/canterlot-nss
    mkdir -p "$nss_dir"
    printf 'canterlot:x:%s:%s:canterlot:%s:/bin/bash\n' "$uid" "$gid" "$HOME" >"$nss_dir/passwd"
    getent group >"$nss_dir/group"
    if ! getent group "$gid" >/dev/null 2>&1; then
        printf 'canterlot:x:%s:\n' "$gid" >>"$nss_dir/group"
    fi
    for lib in /usr/lib/x86_64-linux-gnu/libnss_wrapper.so /usr/lib/*/libnss_wrapper.so; do
        if [ -f "$lib" ]; then
            LD_PRELOAD=$lib
            NSS_WRAPPER_PASSWD=$nss_dir/passwd
            NSS_WRAPPER_GROUP=$nss_dir/group
            export LD_PRELOAD NSS_WRAPPER_PASSWD NSS_WRAPPER_GROUP
            break
        fi
    done
fi

if [ "${1-}" = canterlot-worker ] && [ "${2-}" = run ]; then
    mkdir -p "$prefix"
    if ! canterlot-worker cli ensure --manifest "$manifest" --prefix "$prefix"; then
        echo "canterlot-worker: cli ensure failed; starting without new CLI installs" >&2
    fi
fi

exec "$@"
