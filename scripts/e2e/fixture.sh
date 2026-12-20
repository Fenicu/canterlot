#!/usr/bin/env bash
# Из корня, в сценарии с set -eu:
#   source scripts/e2e/fixture.sh
#   fixture_init m1 "$product_version" "$product_sha" "$test_sha" || exit $?
#   # Запустить свой двойник на 127.0.0.1:0 и получить порт после привязки.
#   fixture_probe "$port" || exit $?
#   # Только теперь проверять поведение по E2E_URL. Пример: bash scripts/e2e/test-fixture.sh
#
# Один вызов fixture_init на роль и попытку. E2E_ROOT остаётся у сценария:
# home, tmp, db, repo, journal — пустые каталоги, не готовые службы;
# inputs — идентичность, сюда же добавить команду, режим, входы и замены;
# sender и receiver — факты сторон, results — ожидания и исходы.
# Только синтетические данные. Сценарий отдельно проверяет происхождение бинарников,
# изоляцию сети, профилей, БД и доступов до запуска. Разные пути не защищают
# свидетельство от перезаписи процессом с теми же правами.

fixture_init() {
    local LC_ALL=C
    unset E2E_ROOT E2E_ROLE E2E_URL
    if [[ $# != 4 || ! $1 =~ ^[a-zA-Z0-9_-]+$ || ! $2 =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ||
          ! $3 =~ ^[0-9a-f]{40}$ || ! $4 =~ ^[0-9a-f]{40}$ ]]; then
        echo 'fixture setup: expected ROLE VERSION PRODUCT_SHA TEST_SHA' >&2
        return 2
    fi
    E2E_ROOT=$(mktemp -d /tmp/e2e.XXXXXXXX) || return 2
    E2E_ROLE=$1
    export E2E_ROOT E2E_ROLE
    mkdir "$E2E_ROOT"/{home,tmp,db,repo,journal,inputs,sender,receiver,results} || return 2
    printf 'attempt=%s\nrole=%s\nproduct_version=%s\nproduct_sha=%s\ntest_sha=%s\n' \
        "${E2E_ROOT##*/}" "$1" "$2" "$3" "$4" >"$E2E_ROOT/inputs/identity" || return 2
}

# Вход — только порт собственного двойника, не URL из окружения.
fixture_url() {
    if [[ $# != 1 || ! $1 =~ ^[1-9][0-9]{0,4}$ || $1 -gt 65535 ]]; then
        echo 'fixture setup: invalid loopback port' >&2
        return 2
    fi
    printf 'http://127.0.0.1:%s\n' "$1"
}

# Один контроль на попытку. До ответа 204 получатель дописывает в receiver/control
# строку «GET /control/<роль>/<попытка>» с LF по фактическому запросу.
# Код 2 — неисправный стенд, а не отказ продукта. Нужен также предметный контроль.
fixture_probe() {
    local LC_ALL=C base path status
    unset E2E_URL
    base=$(fixture_url "$@") || return 2
    if [[ ! ${E2E_ROOT:-} =~ ^/tmp/e2e\.[a-zA-Z0-9]{8}$ || ! ${E2E_ROLE:-} =~ ^[a-zA-Z0-9_-]+$ ||
          ! -d $E2E_ROOT/sender || -e $E2E_ROOT/sender/endpoint || -e $E2E_ROOT/receiver/control ]]; then
        echo 'fixture setup: expected a fresh run' >&2
        return 2
    fi
    path="/control/$E2E_ROLE/${E2E_ROOT##*/}"
    printf '%s\n' "$base" >"$E2E_ROOT/sender/endpoint" || return 2
    printf 'GET %s\n' "$path" >"$E2E_ROOT/sender/request" || return 2
    # Не читать настройки curl, не ходить через прокси и не следовать перенаправлениям.
    if ! status=$(curl -q --noproxy '*' -sS -m 5 -o /dev/null -w '%{http_code}' "$base$path"); then
        echo 'fixture setup: control request failed' >&2
        return 2
    fi
    printf '%s\n' "$status" >"$E2E_ROOT/sender/status" || return 2
    if [[ $status != 204 ]]; then
        echo "fixture setup: expected HTTP 204, got $status" >&2
        return 2
    fi
    if ! cmp -s "$E2E_ROOT/sender/request" "$E2E_ROOT/receiver/control"; then
        echo 'fixture setup: receiver record mismatch' >&2
        return 2
    fi
    export E2E_URL=$base
}
