#!/usr/bin/env bash
# shellcheck disable=SC2015 # assert pattern: both branches always exit 0
# Прогон всей обвязки scripts/deploy/tests: юнит-проверки lib.sh и контракт фейкового
# pg_restore, затем тестовые наборы ПАРАЛЛЕЛЬНО (каждый в своём FAKE_ROOT, процессы и
# /proc-сканы изолированы по корню и exec id), а рядом с ними фоном — shellcheck,
# синтаксис python и статическая проверка pipe-lint. Провал любой из них валит прогон.
# Ничего не трогает прод: harness ходит только в temp-каталоги через fake-ssh
# (настоящие хосты — отказ).
# RUN_JOBS=N — сколько наборов одновременно (по умолчанию все); RUN_SUITES="a b" —
# только перечисленные наборы. Лог каждого набора: $RUN_LOG_DIR/<набор>.log.
set -euo pipefail

HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEPLOY_DIR="$(cd "${HARNESS_DIR}/.." && pwd)"
cd "${DEPLOY_DIR}/../.."

# shellcheck disable=SC1091 # путь к scripts/lease.sh задаётся рабочей копией
source scripts/lease.sh
lease_self_wrap build "deploy tests" bash "$PWD/scripts/deploy/tests/run.sh" "$@"

log() { printf '[harness-run %s] %s\n' "$(date -u +%H:%M:%S)" "$*"; }
STARTED="$(date +%s)"
RUN_LOG_DIR="${RUN_LOG_DIR:-$(mktemp -d /tmp/canterlot-deploy-run.XXXXXX)}"
mkdir -p "${RUN_LOG_DIR}"

# Статические проверки идут фоном рядом с наборами, а не перед ними: последовательно они
# стоили 88–120 с стенного времени. Их провал валит прогон так же, как провал набора.
# Итог каждой — в static-<имя>.status, не в .rc: .rc гейт читает как упавший набор.
STATIC_NAMES=()
STATIC_PIDS=()
static_check() {
    local name="$1"
    shift
    (
        s="$(date +%s)"
        rc=0
        "$@" >"${RUN_LOG_DIR}/static-${name}.log" 2>&1 || rc=$?
        printf '%s %s\n' "${rc}" "$(( $(date +%s) - s ))" >"${RUN_LOG_DIR}/static-${name}.status"
    ) &
    STATIC_PIDS+=("$!")
    STATIC_NAMES+=("${name}")
}
python_syntax() {
    local py
    for py in scripts/deploy/config-check.py scripts/deploy/ownership-check.py scripts/deploy/spec-shape.py \
        scripts/deploy/installer-evidence.py scripts/deploy/installer-payload.py \
        scripts/deploy/expectations.py scripts/deploy/tests/pipe-lint.py \
        scripts/deploy/installer-maintenance.py scripts/deploy/tests/maintenance-prepare-test.py \
        scripts/deploy/tests/maintenance-rpc.py; do
        python3 -I -c "import ast, sys; ast.parse(open(sys.argv[1]).read())" "${py}" || return 1
    done
}
log "static checks in the background: shellcheck, python syntax, pipe-lint (SIGPIPE, wait loops, && break, source, self-match, run_write)"
static_check shellcheck shellcheck scripts/check-proxy.sh scripts/release.sh scripts/publish-release.sh scripts/compose/release-assets.sh scripts/deploy/*.sh scripts/deploy/tests/*.sh scripts/deploy/tests/fake-bin/*
static_check python-syntax python_syntax
static_check pipe-lint python3 -I scripts/deploy/tests/pipe-lint.py
# #78/#79: матрица compose и раздельный runner проверяются и в гейте, а не только в
# check.sh при правках compose: их интерфейс — часть выпуска.
static_check compose-list bash scripts/compose-e2e/test-list.sh
static_check compose-runner python3 -B scripts/compose-e2e/test-runner.py

log "lib unit checks (in a child bash: lib.sh sets -e and must not leak into this runner)"
bash -c '
set -euo pipefail
source scripts/deploy/lib.sh
fail() { echo "[harness-run] $*"; exit 1; }
sha_match 8be10fce886b 8be10fce || fail "sha_match full-vs-short failed"
sha_match 8be10fce 8be10fce886b || fail "sha_match short-vs-full failed"
sha_match d3efc1e d3efc1e || fail "sha_match equal failed"
if sha_match d3efc1e ba35992; then fail "sha_match different passed (must fail)"; fi
if sha_match "" d3efc1e; then fail "sha_match empty passed (must fail)"; fi
if sha_match abc abcdef1; then fail "sha_match short passed (must fail)"; fi
if sha_match UNREADABLE d3efc1e; then fail "sha_match unreadable passed (must fail)"; fi
for ok in 8be10fce886b 8be10fce886b8be10fce886b8be10fce886b8be1; do
    is_release_id "${ok}" || fail "release id rejected: ${ok}"
done
for bad in "" 8be10fce 8be10fce886g "'"'"';>PWN;#xxxx" rel000000001; do
    if is_release_id "${bad}"; then fail "bad release id accepted: ${bad}"; fi
done
in_lines b "$(printf "a\nb\nc")" || fail "in_lines missed b"
if in_lines bb "$(printf "a\nb")"; then fail "in_lines matched a substring"; fi
'
log "lib unit checks OK"

# Контракт подменённого pg_restore: -f /dev/null только читает дамп и базу не трогает.
# Стенду cutover здесь нечего делать — нужны сам файл дампа и фейковая база.
log "fake pg_restore -f /dev/null is read-only"
pgroot="$(mktemp -d /tmp/canterlot-fake-pg.XXXXXX)"
mkdir -p "${pgroot}/state" "${pgroot}/fake-bin"
cp scripts/deploy/tests/fake-bin/pg_restore "${pgroot}/fake-bin/"
printf 'TOC-LINE-01\nTOC-LINE-02 _sqlx_migrations table\npayload-in-dump\n' >"${pgroot}/readonly.dump"
printf 'MIGR_MAX=40\nFAILED=0\npayload-predump\n' >"${pgroot}/state/db.txt"
cp "${pgroot}/state/db.txt" "${pgroot}/db-before.txt"
: >"${pgroot}/state/calls.log"
if ! FAKE_ROOT="${pgroot}" "${pgroot}/fake-bin/pg_restore" -f /dev/null "${pgroot}/readonly.dump" >/dev/null 2>&1; then
    rm -rf "${pgroot}"
    echo '[harness-run] fake pg_restore: -f /dev/null failed' >&2
    exit 1
fi
if ! cmp -s "${pgroot}/db-before.txt" "${pgroot}/state/db.txt"; then
    rm -rf "${pgroot}"
    echo '[harness-run] fake pg_restore: -f /dev/null changed the fake database' >&2
    exit 1
fi
if ! grep -q '^pg_restore .*-f /dev/null ' "${pgroot}/state/calls.log"; then
    rm -rf "${pgroot}"
    echo '[harness-run] fake pg_restore: -f /dev/null not logged as read-only' >&2
    exit 1
fi
rm -rf "${pgroot}"
log "fake pg_restore contract OK"

ALL_SUITES="changed lint token fastpath fastcutover fastguards guardrails invariants site-env preflight stage retain verify dryrun rehearse rollback-db cutover cutover-signals cutover-guarantees geoip speech check-proxy maintenance-prepare maintenance-handoff release release-fast release-signals release-installer release-installer-window release-split"
SUITES="${RUN_SUITES:-${ALL_SUITES}}"
JOBS="${RUN_JOBS:-0}"
log "suites: ${SUITES} (logs in ${RUN_LOG_DIR}, jobs ${JOBS:-all})"

declare -A PIDS=()
run_suite() {
    local t="$1" s rc=0
    s="$(date +%s)"
    # Фоновый набор в неинтерактивном bash наследует SIGINT/SIGQUIT=SIG_IGN:
    # ловушки INT в тестах cutover и в проверяемом скрипте тогда не срабатывают.
    # env возвращает оба сигнала к умолчанию до запуска набора.
    env --default-signal=INT,QUIT bash "scripts/deploy/tests/test-${t}.sh" \
        >"${RUN_LOG_DIR}/${t}.log" 2>&1 || rc=$?
    printf '%s %s\n' "${rc}" "$(( $(date +%s) - s ))" >"${RUN_LOG_DIR}/${t}.rc"
}
running() {
    local n=0 t
    for t in "${!PIDS[@]}"; do
        if kill -0 "${PIDS[${t}]}" 2>/dev/null; then n=$((n + 1)); fi
    done
    printf '%s' "${n}"
}
for t in ${SUITES}; do
    if [ "${JOBS}" != "0" ]; then
        while [ "$(running)" -ge "${JOBS}" ]; do sleep 0.2; done
    fi
    run_suite "${t}" &
    PIDS[${t}]=$!
done
pass=0
fail=0
for t in ${SUITES}; do
    wait "${PIDS[${t}]}" || true
    read -r rc secs <"${RUN_LOG_DIR}/${t}.rc"
    if [ "${rc}" = "0" ]; then
        pass=$((pass + 1))
        log "suite ${t}: PASS in ${secs}s ($(grep -c '^PASS' "${RUN_LOG_DIR}/${t}.log" || true) checks)"
    else
        fail=$((fail + 1))
        log "SUITE FAILED: ${t} (rc ${rc}, ${secs}s); failures:"
        grep -E '^FAIL' "${RUN_LOG_DIR}/${t}.log" | sed 's/^/    /' || tail -5 "${RUN_LOG_DIR}/${t}.log" | sed 's/^/    /'
    fi
done
static_fail=0
for i in "${!STATIC_NAMES[@]}"; do
    name="${STATIC_NAMES[${i}]}"
    wait "${STATIC_PIDS[${i}]}" || true
    rc=missing secs=0
    if [ -f "${RUN_LOG_DIR}/static-${name}.status" ]; then
        read -r rc secs <"${RUN_LOG_DIR}/static-${name}.status"
    fi
    if [ "${rc}" = "0" ]; then
        log "static ${name}: clean in ${secs}s"
    else
        static_fail=$((static_fail + 1))
        log "STATIC CHECK FAILED: ${name} (rc ${rc}, ${secs}s); output:"
        tail -n 40 "${RUN_LOG_DIR}/static-${name}.log" | sed 's/^/    /'
    fi
done
log "suites passed: ${pass}, failed: ${fail}; static checks failed: ${static_fail}; total $(( $(date +%s) - STARTED ))s"
[ "${fail}" = "0" ] && [ "${static_fail}" = "0" ]
