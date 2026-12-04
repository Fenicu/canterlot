#!/usr/bin/env bash
# shellcheck disable=SC2016 # remote scripts expand their own positional args
# При sourcing ничего не исполнять: скрипт запускает боевой выкат только как
# программа (урок 1.16.1: source cutover-скрипта остановил воркер).
if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
    return 0
fi
# Выкат релиза одним прогоном: ворота и общая предпроверка, свежий vzdump при
# работающих хабе и воркере, ворота и инвентарь сессий заново, стоп воркера,
# стоп хаба (он единственный клиент базы), pg_dump при остановленных воркере и
# хабе (проверенный чтением каждого байта), flip и старт хаба на новом релизе,
# flip и старт воркера до state="live", затем flip PWA и один
# recreate Caddy (мягко), диктовка, слияние старых чанков PWA, обслуживание,
# проверка, чистка.
#
# Три режима, один путь:
#   cutover.sh SHA --dry-run   [--shadow] [--allow-skipped] [--source DIR] [--dist DIR]
#       только чтение: preflight и target-check против ЦЕЛИ, verify против
#       развёрнутой базы, обслуживание, план; печатает токен подтверждения.
#   cutover.sh SHA --rehearse  [--shadow] [--source DIR] [--dist DIR] [--state FILE]
#       репетиция: ВЕСЬ путь записи против живой системы, но каждая запись идёт
#       через run_write и только печатается (WOULD-WRITE); все чтения, ожидания,
#       разборы и циклы — настоящие, включая ожидание старта воркера с пустым
#       MainPID, MainPID=0 и ENOENT на переходе exec. Общая с боевым прогоном
#       предпроверка — preflight и target-check цели, поэтому репетиция строгое
#       надмножество dry-run. Печатает токен.
#   cutover.sh --execute SHA --confirm TOKEN [--source DIR] [--dist DIR] [--state FILE]
#       боевой прогон. Токен — из dry-run или репетиции того же релиза и того же
#       плана (хэш plan_text), не старше 2 часов.
#   cutover.sh --execute SHA --fast [--source DIR] [--dist DIR] [--state FILE]
#       боевой прогон без токена и без vzdump, для выпуска без миграций и без правок
#       обвязки выката. Токен заменяет не вера в аргумент, а пересчёт здесь же из
#       --source (fastpath_eval в lib.sh): развёрнутые hub/web/worker на одном релизе,
#       он предок цели, в git diff нет ни миграций, ни scripts/deploy и скриптов выпуска;
#       база уже на последней миграции релиза. Иначе отказ до первой записи
#       (fast_path_refused). Всё остальное — ворота, предпроверка, инвентарь, стоп,
#       pg_dump с проверкой чтения — те же, что у боевого прогона по токену.
#   --skip-ct-backup (репетиция, dry-run, боевой прогон по токену): без vzdump; допустим,
#       только если миграции не менялись (пересчёт оттуда же); план и токен привязаны
#       к флагу. Точка отката — проверенный pg_dump после стопа воркера.
#
# Политика отката (решение владельца: никакой автоматики по базе), по записанным
# фактам (vzdump, стоп воркера, проверенный дамп, ссылка хаба, живой новый воркер):
# - До flip хаба: база не тронута. Хаб, если его уже остановили под дамп, поднимается на
#   прежнем релизе (сверка ссылки и старт — одно действие под замком хоста; ссылка не та —
#   хаб стоит, needs_owner, а STOP печатает команду старта, которая сама сверяет ссылку),
#   затем рестарт воркера на его собственном предыдущем релизе (пара заведомо совместимая);
#   если воркер ещё не останавливали (vzdump и повторные ворота), — ничего. Простой хаба
#   считается от его стопа перед дампом.
# - С flip хаба и дальше: СТОП и доклад. Никаких действий с базой, никакого
#   flip назад; воркер останавливаем и оставляем остановленным (его сессии живут
#   в сопровождениях). Печатаем точное состояние и ручные команды восстановления
#   (таблица Task 12), включая восстановление дампа этого прогона.
#   Ручной откат базы — только scripts/deploy/rollback-db.sh, никогда отсюда.
# - Откат хаба на релиз без собственного входа (1.29 и раньше): сначала вернуть
#   блок входа в Caddy (basic_auth или forward_auth), потом flip. Старый хаб верит
#   Remote-User от прокси с секретом, и без блока входа его подделка — вход владельцем.
#   Перед стартом старого хаба из hub.toml убираются [auth] и
#   [http.ws].session_check_interval (deny_unknown_fields: иначе он не стартует), а
#   ждущие пуши входа отменяются: старый хаб не читает строку пуша без разговора.
#   Воркер ниже этого релиза не стартует с [execution].delegate_mcp_servers.
# - PWA идёт после доказанно живого воркера; её ошибки мягкие всегда: записать,
#   вернуть предыдущий build, продолжить; воркер ради неё не гасится никогда.
# - Новый воркер доказанно жив (подключился к новому хабу): только вперёд. В блоке
#   STOP обычный шаг — только возврат PWA; откат хаба, базы или воркера — лишь
#   «reviewed recovery, causes state_divergence» (журналы могли уйти дальше дампа).
# - Диктовка (canterlot-speech) мягкая всегда: после старта воркера юнит
#   перезапускается (не дольше SPEECH_RESTART_TIMEOUT) или, если в релизе нет
#   бинаря, останавливается и выключается; итог только в отчёте, токен и откат
#   от неё не зависят.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source-path=SCRIPTDIR
# shellcheck source=lib.sh
source "${SCRIPT_DIR}/lib.sh"

SHA=""
EXECUTE_ID=""
CONFIRM=""
SOURCE_DIR=""
DIST_BASE=""
STATE_FILE=""
DRY_RUN=0
REHEARSE=0
ALLOW_SKIPPED=0
SHADOW=0
ALLOW_SAME_TARGET=0
FAST=0
SKIP_VZDUMP=0
VZDUMP_SKIP_REASON=""
FASTPATH_REASONS=""
PLAN_HASH=""
PHASE=""
# --- файл результата: машиночитаемый итог любого выхода (его читает release.sh) ---
# Путь: --result FILE; иначе рядом с логом, если stdout — файл; иначе в $TMPDIR.
RESULT_FILE=""
RESULT_WRITTEN=0
RESULT_SIGNAL=""
RESULT_TOKEN=""
RESULT_TOKEN_UNTIL=""
RESULT_RECOVERY=""
RESULT_STOP_BLOCK=""
RESULT_STARTED="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
RESULT_LOG="$(readlink "/proc/$$/fd/1" 2>/dev/null)" || RESULT_LOG=""
[ -f "${RESULT_LOG}" ] || RESULT_LOG=""
DEPLOY_SOFT_LOG=""
DEPLOY_FAIL_LOG=""
DEPLOY_HARD_LOG=""
VZDUMP_STARTED=0
VZDUMP_DONE=0
WORKER_STOPPED=0
DUMP_VERIFIED=0
HUB_FLIPPED=0
WORKER_PROVEN=0
result_mode() {
    if [ "${DRY_RUN:-0}" = "1" ]; then printf dry-run
    elif [ "${REHEARSE:-0}" = "1" ]; then printf rehearse
    else printf execute; fi
}
result_path() {
    if [ -n "${RESULT_FILE}" ]; then return 0; fi
    if [ -n "${RESULT_LOG}" ]; then
        RESULT_FILE="${RESULT_LOG%.log}.result"
    else
        RESULT_FILE="${TMPDIR:-/tmp}/canterlot-cutover-${SHA:-unknown}-$(result_mode)-$(date -u +%Y%m%dT%H%M%SZ).result"
    fi
}
# Мягкие ошибки этого прогона и дочерних скриптов (verify, retain) пишутся по одной
# строке в файл рядом с результатом: soft() — вид шага, speech_soft() — speech.
# Жёсткие ошибки — строкой на событие HARD-FAIL: так в результат попадают и отказы
# дочерних скриптов, у которых свой процесс и свой счётчик.
result_soft_log_start() {
    result_path
    DEPLOY_SOFT_LOG="${RESULT_FILE}.soft"
    DEPLOY_FAIL_LOG="${RESULT_FILE}.codes"
    DEPLOY_HARD_LOG="${RESULT_FILE}.hard"
    export DEPLOY_SOFT_LOG DEPLOY_FAIL_LOG DEPLOY_HARD_LOG
    : >"${DEPLOY_SOFT_LOG}"
    : >"${DEPLOY_FAIL_LOG}"
    : >"${DEPLOY_HARD_LOG}"
}
result_soft_kind() {
    case "$1" in
        pwa | pwa-done) printf pwa ;;
        merging-chunks) printf chunk_merge ;;
        verifying) printf verify ;;
        worker-*) printf worker ;;
        *) printf '%s' "$1" ;;
    esac
}
one_line() { printf '%s' "$1" | tr '\n\r=' '  :'; }
# Мягкие ошибки прогона вместе с дочерними (общий файл; диктовка не в счёт): по ним,
# а не по счётчику этого процесса, решаются PASS и токен.
soft_total() {
    if [ -n "${DEPLOY_SOFT_LOG}" ] && [ -f "${DEPLOY_SOFT_LOG}" ]; then
        grep -cvx speech "${DEPLOY_SOFT_LOG}" || true
    else
        printf '%s\n' "${SOFT_FAILURES}"
    fi
}
# Жёсткие ошибки прогона вместе с дочерними (общий файл): по нему, а не по счётчику
# этого процесса, пишется hard_failures в результат.
hard_total() {
    if [ -n "${DEPLOY_HARD_LOG}" ] && [ -f "${DEPLOY_HARD_LOG}" ]; then
        wc -l <"${DEPLOY_HARD_LOG}" | tr -d ' '
    else
        printf '%s\n' "${HARD_FAILURES}"
    fi
}
# $1 статус, $2 код выхода. Пишется один раз; провал записи только печатается.
write_result() {
    local status="$1" code="$2" soft_n=0 speech_n=0 kinds="" k n restore=0 codes="" hard_n=0
    [ "${RESULT_WRITTEN}" = "0" ] || return 0
    RESULT_WRITTEN=1
    result_path
    hard_n="$(hard_total)"
    if [ -n "${DEPLOY_SOFT_LOG}" ] && [ -f "${DEPLOY_SOFT_LOG}" ]; then
        speech_n="$(grep -cx speech "${DEPLOY_SOFT_LOG}" || true)"
        soft_n="$(grep -cvx speech "${DEPLOY_SOFT_LOG}" || true)"
        while read -r n k; do
            [ -n "${k:-}" ] || continue
            kinds="${kinds:+${kinds},}${k}:${n}"
        done < <(grep -vx speech "${DEPLOY_SOFT_LOG}" | while read -r k; do result_soft_kind "${k}"; printf '\n'; done | LC_ALL=C sort | uniq -c)
    fi
    if [ -n "${DEPLOY_FAIL_LOG}" ] && [ -f "${DEPLOY_FAIL_LOG}" ]; then
        codes="$(LC_ALL=C sort -u "${DEPLOY_FAIL_LOG}" | paste -sd, -)"
    fi
    # Простой и точки восстановления — только у боевого прогона: репетиция ничего не останавливает.
    if [ "$(result_mode)" = "execute" ]; then restore=1; fi
    {
        printf '%s=%s\n' \
            format 1 \
            mode "$(result_mode)" \
            status "${status}" \
            exit_code "${code}" \
            signal "${RESULT_SIGNAL}" \
            release "${SHA:-}" \
            plan "${PLAN_HASH:-}" \
            token "$([ "${status}" = pass ] && printf '%s' "${RESULT_TOKEN}")" \
            token_valid_until "$([ "${status}" = pass ] && printf '%s' "${RESULT_TOKEN_UNTIL}")" \
            started_at "${RESULT_STARTED}" \
            finished_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
            phase "${PHASE:-}" \
            confirm "$(if [ "${FAST}" = "1" ]; then printf fast; elif [ "$(result_mode)" = "execute" ]; then printf token; fi)" \
            vzdump_done "$(yn "$((VZDUMP_DONE * restore))")" \
            vzdump_skipped "$(yn "${SKIP_VZDUMP}")" \
            vzdump_skip_reason "$(one_line "${VZDUMP_SKIP_REASON}")" \
            worker_stopped "$(yn "$((WORKER_STOPPED * restore))")" \
            dump_verified "$(yn "$((DUMP_VERIFIED * restore))")" \
            hub_flipped "$(yn "$((HUB_FLIPPED * restore))")" \
            worker_live "$(yn "$((WORKER_PROVEN * restore))")" \
            recovery "${RESULT_RECOVERY}" \
            hard_failures "${hard_n}" \
            soft_failures "${soft_n}" \
            soft_by_kind "${kinds}" \
            fail_codes "${codes}" \
            speech_soft_failures "${speech_n}" \
            speech_summary "$(one_line "${SPEECH_SUMMARY:-}")" \
            web_release "${WEB_SHA_EFF:-}" \
            worker_downtime_s "$([ "${restore}" = "1" ] && printf '%s' "${WORKER_DOWNTIME:-}")" \
            hub_interruption_s "$([ "${restore}" = "1" ] && printf '%s' "${HUB_INTERRUPTION:-}")" \
            worker_stop_at "$([ "${restore}" = "1" ] && printf '%s' "${WORKER_STOP_ISO:-}")" \
            vzdump_notes "$([ "$((VZDUMP_DONE * restore))" = "1" ] && printf 'pre-%s-%s' "${SHA}" "${RUN_TS}")" \
            vzdump_archive "$([ "$((VZDUMP_DONE * restore))" = "1" ] && printf '%s' "${VZ_ARCHIVE:-}")" \
            pg_system_identifier "$([ "${restore}" = "1" ] && printf '%s' "${DB_SYSID:-}")" \
            pg_database_oid "$([ "${restore}" = "1" ] && printf '%s' "${DB_OID:-}")" \
            dump "$([ "$((DUMP_VERIFIED * restore))" = "1" ] && printf '%s/%s' "${HUB_BACKUP_DIR}" "${RUN_DUMP}")" \
            stop_block "${RESULT_STOP_BLOCK}" \
            log "${RESULT_LOG}"
    } >"${RESULT_FILE}" 2>/dev/null || log "could not write the result file ${RESULT_FILE}"
    if [ -n "${DEPLOY_SOFT_LOG}" ]; then rm -f "${DEPLOY_SOFT_LOG}"; fi  # lint: local-temp
    if [ -n "${DEPLOY_FAIL_LOG}" ]; then rm -f "${DEPLOY_FAIL_LOG}" "${DEPLOY_FAIL_LOG}.handled"; fi  # lint: local-temp
    if [ -n "${DEPLOY_HARD_LOG}" ]; then rm -f "${DEPLOY_HARD_LOG}"; fi  # lint: local-temp
    log "result file: ${RESULT_FILE} (status ${status})"
}
yn() { if [ "$1" = "1" ]; then printf yes; else printf no; fi; }
# Выход до ловушки прогона (аргументы, токен, предпроверка, ворота): ничего на
# проде не тронуто — боевой прогон отказал, dry-run и репетиция не прошли.
result_exit() {
    local rc=$?
    trap '' INT TERM HUP
    restore_run_streams
    set +e
    if declare -F release_reservations >/dev/null; then release_reservations; fi
    if [ -n "${REHEARSE_COUNT_FILE:-}" ]; then rm -f "${REHEARSE_COUNT_FILE}"; fi  # lint: local-temp
    if [ "${rc}" != "0" ] && [ "${FAIL_EXPLAINED}" = "0" ]; then fail_code unknown; fi
    if [ "${rc}" = "0" ]; then
        write_result "$([ "$(result_mode)" = "execute" ] && printf "done" || printf pass)" 0
    elif [ "$(result_mode)" = "execute" ]; then
        write_result refused "${rc}"
    else
        write_result fail "${rc}"
    fi
    exit "${rc}"
}
# Обработчик сигнала и EXIT bash выполняет с перенаправлениями той команды, на которой
# прервался: TERM на команде с >/dev/null (flip билда PWA) отправлял весь STOP-доклад в
# /dev/null, и прогон выходил с кодом 1 молча. Исходные потоки запоминаются здесь, а
# обработчики первым делом возвращают их.
exec {RUN_STDOUT}>&1 {RUN_STDERR}>&2
restore_run_streams() { exec 1>&"${RUN_STDOUT}" 2>&"${RUN_STDERR}"; }
trap result_exit EXIT
# Перевод строки и «)» в конце ловушек сигналов — обход ошибки bash 5.2: сигнал, ждущий
# обработки, пока оболочка разбирает подстановку $(...), заставляет разбирать и строку
# ловушки как её продолжение. Без «)» это «unexpected EOF while looking for matching `)'»:
# обработчик не выполняется, имя сигнала теряется. В обычном случае первая строка выходит
# из оболочки, и до «)» разбор не доходит, поэтому обработчик обязан кончаться exit.
# Хвост идёт из переменной: строку ловушки с буквальной «)» не разбирает shellcheck.
SIGNAL_TRAP_TAIL=$'\n)'
trap 'RESULT_SIGNAL=INT; exit 130'"${SIGNAL_TRAP_TAIL}" INT
trap 'RESULT_SIGNAL=TERM; exit 143'"${SIGNAL_TRAP_TAIL}" TERM
trap 'RESULT_SIGNAL=HUP; exit 129'"${SIGNAL_TRAP_TAIL}" HUP
while (($#)); do
    case "$1" in
        --source) SOURCE_DIR="$2"; shift 2 ;;
        --dist) DIST_BASE="$2"; shift 2 ;;
        --state) STATE_FILE="$2"; shift 2 ;;
        --dry-run) DRY_RUN=1; shift ;;
        --rehearse) REHEARSE=1; shift ;;
        --allow-skipped) ALLOW_SKIPPED=1; shift ;;
        --shadow) SHADOW=1; shift ;;
        --execute) EXECUTE_ID="$2"; shift 2 ;;
        --confirm) CONFIRM="$2"; shift 2 ;;
        --fast) FAST=1; shift ;;
        --skip-ct-backup) SKIP_VZDUMP=1; shift ;;
        --result) RESULT_FILE="$2"; shift 2 ;;
        -*) die "unknown flag: $1" ;;
        *) SHA="$(short_sha "$1")"; shift ;;
    esac
done
XDG_RUNTIME_DIR="/run/user/$(id -u)"
export XDG_RUNTIME_DIR
result_soft_log_start

[ "${DRY_RUN}${REHEARSE}" != "11" ] || die "--dry-run and --rehearse are separate modes: pick one"
[ "${FAST}" = "0" ] || [ "${DRY_RUN}${REHEARSE}" = "00" ] || die "--fast belongs to the real run (--execute): a dry-run or rehearsal has no token to replace (use --skip-ct-backup there)"
[ "${FAST}" = "0" ] || [ -z "${CONFIRM}" ] || die "--fast replaces --confirm: pass one of them"
# Целевой релиз НИКОГДА не подменяется развёрнутым: dry-run и репетиция проверяют
# именно цель, а развёрнутый релиз — это база.
if [ "${DRY_RUN}" = "1" ] || [ "${REHEARSE}" = "1" ]; then
    [ -z "${EXECUTE_ID}" ] || SHA="$(short_sha "${EXECUTE_ID}")"
    [ -n "${SHA}" ] || die "dry-run needs the TARGET sha: cutover.sh SHA --dry-run|--rehearse (the deployed release is only the baseline, never a substitute)"
    [ -z "${CONFIRM}" ] || die "--confirm belongs to the real run (--execute), not to --dry-run/--rehearse"
else
    # Боевой прогон — только явным --execute и только с токеном свежего dry-run или
    # репетиции. Позиционный SHA в боевом режиме не принимается: опечатка в
    # аргументе не должна останавливать прод.
    [ -n "${EXECUTE_ID}" ] || die "real cutover requires --execute <release-id>; run --dry-run or --rehearse first and pass its CONFIRM token with --confirm"
    [ -z "${SHA}" ] || [ "$(short_sha "${SHA}")" = "$(short_sha "${EXECUTE_ID}")" ] \
        || die "--execute ${EXECUTE_ID} contradicts positional sha ${SHA}"
    SHA="$(short_sha "${EXECUTE_ID}")"
    require_release_id "${SHA}"
    [ -n "${CONFIRM}" ] || [ "${FAST}" = "1" ] || die "real cutover requires --confirm <token> printed by --dry-run or --rehearse of the same plan within $((CONFIRM_TTL / 3600)) h"
    [ "${SHADOW}" = "0" ] || die "--shadow is a dry-run/rehearsal flag and cannot be used for a real cutover"
fi
require_release_id "${SHA}"
if [ "${SHADOW}" = "1" ]; then
    ALLOW_SAME_TARGET=1
    log "shadow mode: the target ${SHA} may already be deployed; equality is allowed and noted"
fi
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
SOURCE_DIR="${SOURCE_DIR:-${REPO_ROOT}}"
DIST="${DIST_BASE:-${REPO_ROOT}/dist}/${SHA}"
if [ "${REHEARSE}" = "1" ]; then
    STATE_FILE="${STATE_FILE:-/tmp/canterlot-rehearse-${SHA}.state}"
else
    STATE_FILE="${STATE_FILE:-/tmp/canterlot-deploy-${SHA}.state}"
fi

# Боевой прогон держит замок от начала (до чтения базового состояния и предпроверки) до выхода:
# второй cutover или rollback-db не может ни пройти те же проверки, ни принять чужой flip за свой.
if [ "${DRY_RUN}" = "0" ] && [ "${REHEARSE}" = "0" ]; then
    PHASE="lock"
    take_deploy_lock "this cutover"
    PHASE=""
fi
# План и его хэш считаются ДО любого действия, одинаково во всех режимах.
BASE_HUB="$(deployed_sha hub)"
BASE_WEB="$(deployed_sha web)"
BASE_WORKER="$(deployed_sha worker)"
# --fast и --skip-ct-backup: условия пересчитывает skip_eligibility ниже (после предпроверки
# цели, до первой записи); здесь флаги только входят в хэш плана.
[ "${FAST}" = "0" ] || SKIP_VZDUMP=1
PLAN_VZ=""
CHECKOUT_HEAD=""
if [ "${SKIP_VZDUMP}" = "1" ]; then
    PLAN_VZ="skip-ct-backup"
    # Проверяемый чекаут входит в план обоих режимов пропуска: предпроверка читает структуры
    # конфигов из него, и токен репетиции по одному коммиту не должен открывать прогон по другому.
    CHECKOUT_HEAD="$(git -C "${SOURCE_DIR}" rev-parse HEAD 2>/dev/null)" || die "cannot read the checkout identity (git rev-parse HEAD) of ${SOURCE_DIR}"
    [[ "${CHECKOUT_HEAD}" =~ ^[0-9a-f]{40}$ ]] || die "the checkout identity of ${SOURCE_DIR} is not a full commit id"
fi
PLAN_HASH="$(plan_hash "${SHA}" "${DIST}" "${BASE_HUB}" "${BASE_WEB}" "${BASE_WORKER}" "${PLAN_VZ}" "${CHECKOUT_HEAD}")"
if [ "${FAST}" = "0" ] && [ "${DRY_RUN}" = "0" ] && [ "${REHEARSE}" = "0" ]; then
    # Проверка токена — до любой записи: phase=token в результате это доказывает.
    PHASE="token"
    if ! TOKEN_PROBLEM="$(confirm_token_check "${CONFIRM}" "${SHA}" "${PLAN_HASH}")"; then
        fail_mark
        case "${TOKEN_PROBLEM}" in
            *"token expired"*) fail_code token_expired ;;
            *"plan changed"*) fail_code token_plan_changed ;;
            *) fail_code token_invalid ;;
        esac
        die_after "refusing the real cutover: ${TOKEN_PROBLEM}"
    fi
    log "confirm token accepted: release ${SHA}, plan ${PLAN_HASH}, issued $(date -u -d "@${CONFIRM%%-*}" +%H:%M:%S) UTC"
fi
if [ "${REHEARSE}" = "1" ]; then
    export DEPLOY_MODE=rehearse
    REHEARSE_COUNT_FILE="$(mktemp)"
    export REHEARSE_COUNT_FILE
    log "REHEARSAL: target ${SHA}; baseline (deployed): hub=${BASE_HUB} web=${BASE_WEB} worker=${BASE_WORKER}; plan ${PLAN_HASH}; every write is printed as WOULD-WRITE and NOT executed"
fi
if [ "${DRY_RUN}" = "1" ]; then
    DRY_BASE_HUB="${BASE_HUB}"
    DRY_BASE_WEB="${BASE_WEB}"
    DRY_BASE_WORKER="${BASE_WORKER}"
    log "dry-run mode: TARGET ${SHA}; baseline (deployed): hub=${DRY_BASE_HUB} web=${DRY_BASE_WEB} worker=${DRY_BASE_WORKER}; printing the plan, no writes"
fi

# Чек-лист владельца: проверки со входом остаются за ним (решение владельца),
# кроме check-proxy: его положительная проверка входит сама по одноразовой ссылке.
# Печатается в конце каждого режима.
owner_checklist() {
    # Печать в закрытый канал лога (EPIPE) не валит прогон.
    cat <<EOF || true
=== owner checklist: authenticated checks (the toolkit does not do these) ===
  [ ] scripts/check-proxy.sh ${SITE_ORIGIN} --positive (operator, with EXPECTED_LOGIN set): hub 401 without
      a session, forged Remote-User/X-Canterlot-* stripped, sign-in by a one-off recovery link into a temp jar,
      a real client IP in the sessions list, logout; the owner gets one sign-in push from it
  [ ] owner signs in to the PWA with the password or a passkey (own sign-in, no Caddy prompt);
      the update banner shows release ${SHA}
  [ ] GET ${SITE_ORIGIN}/api/v1/config in the signed-in PWA reports the new version
  [ ] open a live session: timeline renders, send a message, a reply arrives
  [ ] the release's own new features (CHANGES.rst for this version)
  [ ] paste the result of each line into the deploy log section ("Left for the owner")
EOF
}
# Токен печатается только при PASS: провалившийся прогон не даёт права на боевой.
print_token() {
    local now token until
    now="$(date -u +%s)"
    token="$(confirm_token "${SHA}" "${PLAN_HASH}" "${now}")"
    until="$(date -u -d "@$((now + CONFIRM_TTL))" '+%Y-%m-%d %H:%M UTC')"
    RESULT_TOKEN="${token}"
    RESULT_TOKEN_UNTIL="$(date -u -d "@$((now + CONFIRM_TTL))" +%Y-%m-%dT%H:%M:%SZ)"
    printf '  CONFIRM=%s   # plan %s, valid until %s\n' "${token}" "${PLAN_HASH}" "${until}"
    printf '  real run:  scripts/deploy/cutover.sh --execute %s --confirm %s%s --source %s --dist %s\n' \
        "${SHA}" "${token}" "$([ "${SKIP_VZDUMP}" = "1" ] && printf ' --skip-ct-backup')" "${SOURCE_DIR}" "${DIST_BASE:-${REPO_ROOT}/dist}"
}

# Провал осмотра БД — громкая смерть, а не пустой результат.
hub_psql() { ssh_hub "runuser -u canterlot -- psql -h '${HUB_PG_SOCKET}' -d '${HUB_PG_DB}' -tAc \"$1\"" || die "hub DB query failed"; }
# Вариант без die: для отчёта, где провал запроса — тоже данные.
hub_psql_soft() { ssh_hub "runuser -u canterlot -- psql -h '${HUB_PG_SOCKET}' -d '${HUB_PG_DB}' -tAc \"$1\"" 2>/dev/null || echo UNKNOWN; }

# --- пропуск репетиции и vzdump (--fast, --skip-ct-backup): проверки до первой записи ---
# Условия пересчитываются здесь из --source и живой системы, а не берутся у вызывающего.
# Отказ быстрому пути (fast_path_refused, phase=eligibility) — это «иди полным путём», он
# случается до резервов, остановок и дампов. Расхождение базы с бинарём (migration_mismatch)
# и чужая база (db_identity) — обычный жёсткий отказ без перехода на полный путь.
ELIG_WHAT=""
fast_refuse() {
    PHASE="eligibility"
    fail_mark
    fail_code fast_path_refused
    die_after "refusing ${ELIG_WHAT}: $1"
}
# База, которую смотрят проверка, дамп и восстановление, — та, к которой подключён работающий
# хаб: в ней есть клиентские соединения пользователя хаба. Иначе при нескольких кластерах дамп
# и проверка могли бы взять одну базу, а хаб работать с другой.
# Идентификатор кластера, проверенный до остановок: перед pg_dump он перечитывается и обязан совпасть.
DB_SYSID_CHECKED=""
# $1: fast — пути с пропуском vzdump, full — полный путь. Полный путь тоже сверяет базу до первой
# остановки (иначе сокет второго кластера с копией той же базы прошёл бы сверку миграций, а дамп
# стал бы снимком чужой базы), но без источника идентичности идёт дальше: это первый выпуск, его
# дамп и запишет идентичность для следующих.
db_identity_check() {
    local mode="${1:-fast}" n id sys expected="${HUB_PG_SYSTEM_ID:-}" last
    # Источник ожидаемого идентификатора кластера: закреплённый HUB_PG_SYSTEM_ID или запись, которую
    # оставил последний дамп. Нет ни того, ни другого — быстрому пути нечем доказать кластер (число
    # соединений того же пользователя ничего не доказывает): отказ, дальше полный путь, он запишет её.
    if [ -z "${expected}" ]; then
        last="$(ssh_hub "ls -1t '${HUB_BACKUP_DIR}'/*.identity 2>/dev/null" | sed -n 1p)" || last=""
        if [ -n "${last}" ]; then
            expected="$(ssh_hub "cat '${last}'" 2>/dev/null | sed -n 's/^system_identifier=\([0-9][0-9]*\)$/\1/p' | sed -n 1p)" || expected=""
        fi
    fi
    if [ -z "${expected}" ] && [ "${mode}" = "fast" ]; then
        fast_refuse "no identity source for the cluster (neither a pinned HUB_PG_SYSTEM_ID nor a readable .identity file next to an earlier dump in ${HUB_BACKUP_DIR}): the full path takes a dump and records one"
    fi
    n="$(hub_psql "select count(*) from pg_stat_activity where datname = current_database() and usename = '${HUB_PG_USER}' and backend_type = 'client backend' and pid <> pg_backend_pid()")"
    case "${n}" in
        '' | *[!0-9]* | 0)
            PHASE="eligibility"
            fail_mark
            fail_code db_identity
            die_after "no connection of the running hub (user ${HUB_PG_USER}) in database ${HUB_PG_DB} on socket ${HUB_PG_SOCKET}: this may not be the database the hub runs on" ;;
    esac
    id="$(pg_identity)" || { PHASE="eligibility"; fail_mark; fail_code db_identity; die_after "cannot read the cluster identity of ${HUB_PG_DB} on ${HUB_PG_SOCKET}"; }
    sys="${id% *}"
    DB_SYSID_CHECKED="${sys}"
    if [ -z "${expected}" ]; then
        log "database identity: no identity source yet (no pinned HUB_PG_SYSTEM_ID, no .identity next to an earlier dump): first release on this cluster, ${HUB_PG_DB} on ${HUB_PG_SOCKET} has system identifier ${sys} and ${n} connection(s) of the running hub (user ${HUB_PG_USER}); this run's dump records it"
        return 0
    fi
    if [ "${sys}" != "${expected}" ]; then
        PHASE="eligibility"
        fail_mark
        fail_code db_identity
        die_after "the cluster at ${HUB_PG_SOCKET} has system identifier ${sys}, but ${expected} is expected (pinned or recorded with the last dump): this is not the cluster of the running hub"
    fi
    log "database identity: ${HUB_PG_DB} on ${HUB_PG_SOCKET} has system identifier ${sys} as expected and ${n} connection(s) of the running hub (user ${HUB_PG_USER}); dump and restore use the same socket and database"
}
# Полный путь: новые миграции накатит хаб цели, поэтому версии, которых в базе ещё нет, — норма. Но
# расхождение уже применённых миграций с бинарём цели (другая контрольная сумма, версия, которой
# в бинаре нет, неуспешная строка) sqlx не прощает: хаб после flip вышел бы с migration_error при
# остановленном воркере. Сверка та же, что у путей с пропуском, и тоже до первой записи; токен при
# расхождении не выдаётся. Манифест не напечатан — сверить нечем, это тоже отказ.
# Максимальная версия манифеста бинаря цели; не разобран — ненулевой код.
manifest_max() {
    python3 -I -c 'import json,sys; print(max(int(m["version"]) for m in json.loads(sys.argv[1])["migrations"]))' "$1" 2>/dev/null
}
# migrations_last из RELEASE артефакта без ведущих нулей; пусто, если не читается.
release_migrations_last() {
    sed -n 's/^migrations_last=\([0-9]*\).*/\1/p' "${DIST}/RELEASE" 2>/dev/null | sed -n 1p | sed 's/^0*//' || true
}
applied_migrations_check() {
    local manifest rows cmp why="" code="" saved_phase="${PHASE}"
    # База — та, на которой работает хаб, и тот же кластер: до сверки миграций и до любой остановки.
    db_identity_check full
    # dry-run до заливки цели: бинаря ещё нет, сверка не выполнена — тот же пропуск NOT RUN, что у
    # остальных проверок цели (без --allow-skipped dry-run не проходит). Боевой прогон и репетиция
    # сюда без залитой цели не доходят: target-check отказывает раньше.
    if [ "${DRY_RUN}" = "1" ] && ! ssh_hub "test -x '${HUB_RELEASES}/${SHA}/bin/canterlot-hub'"; then
        log "NOT RUN: applied migrations vs the target hub manifest (hub ${SHA} is not staged)"
        # С --allow-skipped пропуск признан явно, как у target-check; без него dry-run не проходит.
        [ "${ALLOW_SKIPPED}" = "1" ] || NOT_RUN=1
        return 0
    fi
    PHASE="eligibility"
    local man_max rel_last
    rel_last="$(release_migrations_last)"
    if ! manifest="$(ssh_hub "runuser -u '${HUB_SERVICE_USER}' -- timeout ${MANIFEST_TIMEOUT} '${HUB_RELEASES}/${SHA}/bin/canterlot-hub' migrations manifest --json")"; then
        why="the target hub binary cannot print its migrations manifest (as ${HUB_SERVICE_USER}, within ${MANIFEST_TIMEOUT} s): the applied migrations cannot be compared with it"
    elif ! man_max="$(manifest_max "${manifest}")"; then
        why="the migrations manifest of the target hub binary is not understood"
    elif [ -z "${rel_last}" ] || [ "${man_max}" != "${rel_last}" ]; then
        # Та же сверка артефакта, что на путях с пропуском, и тоже до токена: иначе репетиция
        # проверила бы прежний максимум, а боевой прогон нашёл бы дефект после стопа воркера.
        code="manifest_release_mismatch"
        why="invalid artifact: the target hub binary embeds migrations up to ${man_max}, but RELEASE says migrations_last ${rel_last:-unreadable}"
    else
        rows="$(hub_psql "select version::text || ' ' || encode(checksum, 'hex') || ' ' || success::int::text from _sqlx_migrations order by version")"
        if ! cmp="$(python3 -I "${SCRIPT_DIR}/migration-compare.py" "${manifest}" "${rows}" 2>&1)"; then
            why="the migrations manifest could not be compared with the database: ${cmp}"
        else
            case "${cmp}" in
                equal) log "applied migrations: the live database equals the target hub manifest (same versions and checksums, all successful)" ;;
                pending*) log "applied migrations: every applied migration matches the target hub binary (same checksums, all successful); pending ${cmp#pending } (the new hub applies them after the flip)" ;;
                *)
                    code="migration_mismatch"
                    why="the live database and the target hub binary disagree on migrations (${cmp#mismatch }): manual review, not a release" ;;
            esac
        fi
    fi
    if [ -n "${why}" ]; then
        if [ "${DRY_RUN}" = "1" ]; then
            # dry-run записывает отказ и показывает остальные проверки; токена при жёсткой ошибке нет.
            hard_code "${code:-unknown}" "${why}"
        else
            fail_mark
            [ -z "${code}" ] || fail_code "${code}"
            die_after "${why}: refusing before any write"
        fi
    fi
    PHASE="${saved_phase}"
}
skip_eligibility() {
    local live_full target_full fp reh vz tb manifest rows cmp n rel_last man_max saved_phase="${PHASE}"
    if [ "${FAST}" != "1" ] && [ "${SKIP_VZDUMP}" != "1" ]; then
        applied_migrations_check
        return 0
    fi
    if [ "${FAST}" = "1" ]; then ELIG_WHAT="the fast path"; else ELIG_WHAT="to skip the vzdump"; fi
    PHASE="eligibility"
    local comp now base
    for comp in hub web worker; do
        now="$(deployed_sha "${comp}")"
        case "${comp}" in hub) base="${BASE_HUB}" ;; web) base="${BASE_WEB}" ;; *) base="${BASE_WORKER}" ;; esac
        [ "${now}" = "${base}" ] || fast_refuse "the ${comp} link changed during the preflight (was ${base}, now ${now})"
    done
    if ! BASELINE_WHY="$(baseline_verify "${BASE_HUB}" "${BASE_WEB}" "${BASE_WORKER}" 2>&1)"; then
        fast_refuse "the live baseline is inconsistent: ${BASELINE_WHY}"
    fi
    live_full="$(deployed_source_full "${BASE_HUB}")" || live_full=""
    target_full="$(sed -n 's/^source=\([0-9a-f]\{40\}\)$/\1/p' "${DIST}/RELEASE" 2>/dev/null | sed -n 1p)" || target_full=""
    fp="$(fastpath_eval "${SOURCE_DIR}" "${target_full}" "${live_full}" "${BASE_HUB}" "${BASE_WEB}" "${BASE_WORKER}")"
    reh="$(printf '%s\n' "${fp}" | sed -n 's/^rehearsal=//p')"
    vz="$(printf '%s\n' "${fp}" | sed -n 's/^vzdump=//p')"
    FASTPATH_REASONS="$(printf '%s\n' "${fp}" | sed -n 's/^reasons=//p')"
    [ "${vz}" = "skip" ] || fast_refuse "${FASTPATH_REASONS}"
    [ "${FAST}" = "0" ] || [ "${reh}" = "skip" ] || fast_refuse "a rehearsal and a token are needed: ${FASTPATH_REASONS}"
    # Чекаут и исполняемая обвязка — это цель, в обоих режимах пропуска (в быстром вместе с классификацией).
    tb="$(python3 -I "${SCRIPT_DIR}/toolkit-bound.py" "${SOURCE_DIR}" "${target_full}" "${SCRIPT_DIR}" 2>&1)" \
        || fast_refuse "the checkout and the executing toolkit are not bound to the target: ${tb}"
    db_identity_check fast
    # Бинарь цели — чужой для этого прогона код: запускается от учётной записи службы под пределом
    # времени, не от root (проверка байтов залитого дерева сделана target-check до этого).
    manifest="$(ssh_hub "runuser -u '${HUB_SERVICE_USER}' -- timeout ${MANIFEST_TIMEOUT} '${HUB_RELEASES}/${SHA}/bin/canterlot-hub' migrations manifest --json")" \
        || fast_refuse "the target hub binary cannot print its migrations manifest (as ${HUB_SERVICE_USER}, within ${MANIFEST_TIMEOUT} s)"
    # Манифест обязан сходиться с RELEASE артефакта ДО любой записи: расхождение — негодный артефакт.
    rel_last="$(release_migrations_last)"
    man_max="$(manifest_max "${manifest}")" \
        || fast_refuse "the migrations manifest of the target hub binary is not understood"
    if [ -z "${rel_last}" ] || [ "${man_max}" != "${rel_last}" ]; then
        PHASE="eligibility"
        fail_mark
        fail_code manifest_release_mismatch
        die_after "invalid artifact: the target hub binary embeds migrations up to ${man_max}, but RELEASE says migrations_last ${rel_last:-unreadable}: stopping before any write"
    fi
    rows="$(hub_psql "select version::text || ' ' || encode(checksum, 'hex') || ' ' || success::int::text from _sqlx_migrations order by version")"
    cmp="$(python3 -I "${SCRIPT_DIR}/migration-compare.py" "${manifest}" "${rows}" 2>&1)" \
        || fast_refuse "the migrations manifest could not be compared with the database: ${cmp}"
    case "${cmp}" in
        equal) ;;
        pending*) fast_refuse "the target hub binary embeds migrations the database has not applied (versions ${cmp#pending }): the full path (rehearsal and vzdump) is needed" ;;
        *)
            PHASE="eligibility"
            fail_mark
            fail_code migration_mismatch
            die_after "the live database and the target hub binary disagree on migrations (${cmp#mismatch }): manual review, not a release" ;;
    esac
    n="$(printf '%s\n' "${manifest}" | grep -o '"version"' | wc -l | tr -d ' ')"
    VZDUMP_SKIP_REASON="the target hub manifest (${n} migrations) equals the live database's applied migrations (same versions and checksums, all successful, none pending)"
    if [ "${FAST}" = "1" ]; then
        log "fast path: no confirm token, no rehearsal, no vzdump; recomputed from ${SOURCE_DIR}: ${FASTPATH_REASONS}; ${VZDUMP_SKIP_REASON}; the checkout and the executing toolkit are bound to ${target_full:0:12}; every gate and preflight check of the real run still runs; plan ${PLAN_HASH}"
    else
        log "vzdump skip allowed: ${VZDUMP_SKIP_REASON}"
    fi
    PHASE="${saved_phase}"
}

# --- сугубо читаемые проверки, общие для dry-run и боевого прогона ---
read_gates() {
    log "read gates for target ${SHA}"
    [ "$(systemctl --user show "${WORKER_UNIT}" -p KillMode --value 2>/dev/null)" = "process" ] \
        || { soft "worker unit KillMode is not process"; return 1; }
    log "gate: worker KillMode=process"
    LIVE_N="$(hub_psql "select count(*) from executions where state='running'")"
    log "gate: ${LIVE_N} live executions"
    if [ "${LIVE_N}" != "0" ]; then
        CONV_LIST="$(hub_psql "select distinct conversation_id::text from executions where state='running'" | sed "s/^/'/" | sed "s/$/'/" | paste -sd, -)"
        OPEN_SI="$(hub_psql "select count(*) from commands where conversation_id in (${CONV_LIST}) and kind in ('interrupt','stop_execution') and delivery_state != 'completed'")"
        [ "${OPEN_SI}" = "0" ] || { soft "open stop/interrupt: ${OPEN_SI}"; return 1; }
        log "gate: no open stop/interrupt"
    fi
    COMPACTIONS_TABLE=""
    if ! COMPACTIONS_TABLE="$(hub_psql "select count(*) from information_schema.tables where table_name='compactions'")"; then
        soft "cannot query compactions table"
        return 1
    fi
    if [ "${COMPACTIONS_TABLE}" = "1" ]; then
        OPEN_COMP="$(hub_psql "select count(*) from compactions where finished_at is null")"
        [ "${OPEN_COMP}" = "0" ] || { soft "open compactions: ${OPEN_COMP}"; return 1; }
        log "gate: no open compaction"
    fi
    # Присваивание отдельно: провал deployed_sha внутри [ "$(...)" ] читался бы
    # как «не совпало» и ворота молча проходили. В dry-run то же ворота: боевой
    # прогон на уже развёрнутую цель отказал бы, и dry-run обязан это показать.
    GATE_HUB_NOW="$(deployed_sha hub)" || { soft "cannot read the deployed hub release"; return 1; }
    GATE_WEB_NOW="$(deployed_sha web)" || { soft "cannot read the deployed web release"; return 1; }
    GATE_WORKER_NOW="$(deployed_sha worker)" || { soft "cannot read the deployed worker release"; return 1; }
    if [ "${ALLOW_SAME_TARGET}" = "1" ]; then
        log "shadow dry-run: deployed hub=${GATE_HUB_NOW} web=${GATE_WEB_NOW} worker=${GATE_WORKER_NOW} (equality with the target allowed)"
    else
        [ "${GATE_HUB_NOW}" != "${SHA}" ] || { soft "hub already on ${SHA}"; return 1; }
        [ "${GATE_WEB_NOW}" != "${SHA}" ] || { soft "web already on ${SHA}"; return 1; }
        [ "${GATE_WORKER_NOW}" != "${SHA}" ] || { soft "worker already on ${SHA}"; return 1; }
    fi
    if assert_no_remote_proc "${PROXMOX_SSH}" "vzdump" "vzdump"; then
        log "gate: no vzdump running"
    else
        if [ "$?" -eq 2 ]; then soft "cannot inspect for vzdump (ssh failed)"; else soft_code vzdump_busy "vzdump running"; fi
        return 1
    fi
    # Провал осмотра — жёсткое «нельзя продолжать», а не молчаливое «всё чисто».
    # pvesh запускается отдельно: иначе упавший pvesh дал бы пустой grep и был бы
    # прочитан как «блокировки нет».
    CT_STATUS=""
    if ! CT_NODE_OUT="$(check_ct_node 2>&1)"; then
        soft "${CT_NODE_OUT}"
        return 1
    fi
    log "gate: ${CT_NODE_OUT}"
    if ! CT_STATUS="$(ssh_pmx "pvesh get /nodes/${PROXMOX_NODE}/lxc/${HUB_CTID}/status/current --output-format json")"; then
        soft "cannot query CT lock state (pvesh/ssh failed)"
        return 1
    fi
    CT_LOCK="$(printf '%s' "${CT_STATUS}" | grep -o 'lock[^,]*' | sed -n 1p || true)"
    # Блокировка backup — это идущий vzdump (плановый бэкап); остальные — нет.
    case "${CT_LOCK}" in
        *backup*) soft_code vzdump_busy "CT locked: ${CT_LOCK}"; return 1 ;;
        ?*) soft_code ct_locked "CT locked: ${CT_LOCK}"; return 1 ;;
    esac
    log "gate: no vzdump, no CT lock"
    # readyz проверяется внутри CT: dev VM -> 8080 режет nftables по дизайну.
    if [ "$(ssh_hub "curl -fsS -m 5 'http://${HUB_IP}:8080/readyz'" 2>/dev/null)" = '{"status":"ok"}' ]; then
        log "gate: hub readyz ok"
    else
        soft_code hub_readyz "hub readyz not ok from the CT"; return 1
    fi
    UTC_HOUR="$(date -u +%H:%M)"
    if [[ "${UTC_HOUR}" > "02:45" && "${UTC_HOUR}" < "03:45" ]]; then
        soft_code backup_window "inside the 03:30 backup window"
        return 1
    fi
    log "gate: outside the 03:30 backup window"
    return 0
}

pwa_read_gates() {
    log "pwa read gates"
    ssh_web "cd '${WEB_COMPOSE_DIR}' && docker compose config --quiet" || { soft "compose config invalid"; return 1; }
    [ "$(ssh_web "docker exec caddy printenv GODEBUG")" = "tlsmlkem=0" ] || { soft "GODEBUG not tlsmlkem=0"; return 1; }
    WEB_SHA_LIVE="$(deployed_sha web)" || { soft "cannot read the deployed web release"; return 1; }
    if ! sha_match "$(container_pwa_sha)" "${WEB_SHA_LIVE}"; then
        soft "container version.json ($(container_pwa_sha)) is not release ${WEB_SHA_LIVE}"; return 1
    fi
    log "gate: container version.json matches deployed web release"
    # Проверка в запущенном контейнере, без создания: тот же Caddyfile, те же маунты.
    ssh_web "docker exec caddy caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile" \
        || { soft "caddy validate failed"; return 1; }
    log "gate: caddy validate ok"
    return 0
}
# --- конец читаемых проверок ---

# Превью слияния старых чанков: сколько файлов из каждого источника недостаёт
# цели (чтение). Используется dry-run и репетицией.
merge_preview() {
    local target="$1" sources counts line
    if ! sources="$(web_merge_sources "${target}")"; then
        soft "cannot list web releases for the chunk merge preview"
        return
    fi
    if [ -z "${sources}" ]; then
        log "chunk merge preview: no older web release to merge into ${target}"
        return
    fi
    # shellcheck disable=SC2086 # sources — список имён релизов через пробел
    if ! counts="$(web_merge_counts "${target}" ${sources})"; then
        soft "cannot count old chunks for the merge preview"
        return
    fi
    while IFS= read -r line; do
        [ -n "${line}" ] || continue
        # shellcheck disable=SC2086 # строка «релиз файлов пропущено»
        set -- ${line}
        log "chunk merge preview: from $1: $2 immutable files, $3 missing in ${target} (would be copied, no clobber)"
    done <<<"${counts}"
}

if [ "${DRY_RUN}" = "1" ]; then
    # Доказательно только чтение, но читаемых проверок должно быть столько же,
    # сколько в боевом прогоне: preflight (конфиги, ownership, журналы) и verify
    # (два чтения, тики, CSP, сайты) выполняются целиком. Ничего не пишется:
    # state-файл не передаём, spec_compat только печатается.
    PHASE="dry-run"
    export DEPLOY_SOFT_KIND=dry-run
    SOFT_BEFORE="$(soft_total)"
    HARD_BEFORE="${HARD_FAILURES}"
    NOT_RUN=0
    if ! run_child "${SCRIPT_DIR}/preflight.sh" "${SHA}" --dry-run --source "${SOURCE_DIR}" \
            --dist "${DIST_BASE:-${REPO_ROOT}/dist}"; then
        hard "preflight --dry-run failed"
        NOT_RUN=1
    fi
    # Цель: dist, залитые каталоги на каждом хосте, версии, миграции, CSP.
    TARGET_EXTRA=()
    [ "${ALLOW_SKIPPED}" = "0" ] || TARGET_EXTRA=(--allow-skipped)
    if ! run_child "${SCRIPT_DIR}/target-check.sh" "${SHA}" --source "${SOURCE_DIR}" \
            --dist "${DIST_BASE:-${REPO_ROOT}/dist}" "${TARGET_EXTRA[@]}"; then
        hard "target-check failed for ${SHA}"
        NOT_RUN=1
    fi
    skip_eligibility
    read_gates || log "dry-run: a read gate above reported a problem (see SOFT-FAIL)"
    pwa_read_gates || log "dry-run: a pwa gate above reported a problem (see SOFT-FAIL)"
    log "dry-run: baseline checks below run against the DEPLOYED release (hub=${DRY_BASE_HUB}); the target was checked above"
    log "dry-run: session PID/tick snapshot (read-only):"
    DRY_LIVE_IDS=""
    if ! DRY_LIVE_IDS="$(hub_psql "select id::text from executions where state='running' order by 1")"; then
        soft "cannot list live executions for the dry-run snapshot"
    else
        for exec_id in ${DRY_LIVE_IDS:-}; do
            log "exec ${exec_id}: $(proc_ticks "${exec_id}" | grep supervise | sed -n 1p)"
        done
    fi
    maintenance_check "${DRY_LIVE_IDS}" "${DRY_BASE_WEB}"
    merge_preview "${SHA}"
    GEOIP_RC=0
    # Путь спрашивается у выкатываемого релиза: у развёрнутого команды geoip path может не быть.
    GEOIP_WHY="$(geoip_due "${HUB_RELEASES}/${SHA}/bin/canterlot-hub")" || GEOIP_RC=$?
    case "${GEOIP_RC}" in
        0) log "dry-run: geoip: ${GEOIP_WHY}; the real run would run canterlot-hub geoip update (soft)" ;;
        1) log "dry-run: geoip: ${GEOIP_WHY}; no update needed" ;;
        *) log "dry-run: geoip: ${GEOIP_WHY}; the real run would record a soft failure" ;;
    esac
    # Диктовка: только чтение и план; её состояние dry-run не проваливает.
    speech_plan "${SHA}"
    log "dry-run: speech: ${SPEECH_UNIT}: ${SPEECH_STATE}"
    case "${SPEECH_ACTION}" in
        restart) log "dry-run: speech: ${SPEECH_REASON}; the real run restarts ${SPEECH_UNIT} after the worker is live (bounded to ${SPEECH_RESTART_TIMEOUT} s) and asks health (soft)" ;;
        disable) log "dry-run: speech: ${SPEECH_REASON}; the real run stops and disables ${SPEECH_UNIT} (soft)" ;;
        skip) log "dry-run: speech: ${SPEECH_REASON}; the real run leaves ${SPEECH_UNIT} alone" ;;
        *) log "dry-run: speech: ${SPEECH_REASON}; the real run would record a speech soft failure (never blocks the release)" ;;
    esac
    VERIFY_EXTRA=()
    [ "${ALLOW_SKIPPED}" = "0" ] || VERIFY_EXTRA=(--allow-skipped)
    if ! run_child "${SCRIPT_DIR}/verify.sh" --dry-run --dist "${DIST_BASE:-${REPO_ROOT}/dist}" "${VERIFY_EXTRA[@]}"; then
        hard "verify --dry-run failed"
        NOT_RUN=1
    fi
    if [ "${SKIP_VZDUMP}" = "1" ]; then
        DRY_VZ_STEP="no vzdump (skipped, no migration changed); read gates and the session inventory again before the stop"
    else
        DRY_VZ_STEP="fresh vzdump (notes pre-${SHA}-<ts>) while hub and worker run; then read gates and the session inventory again"
    fi
    cat <<EOF
dry-run plan for ${SHA} (write steps are NOT RUN by design):
  baseline (deployed): hub=${DRY_BASE_HUB} web=${DRY_BASE_WEB} worker=${DRY_BASE_WORKER}
  target checked read-only: dist (SHA256SUMS, source=, versions, glibc, openapi, EXPECT), staged dirs on every host, migrations, CSP
  NOT RUN (write steps, never executed by a dry-run; --rehearse prints each one as WOULD-WRITE):
   - preflight snapshot/state file
   - ${DRY_VZ_STEP}
   - worker stop (systemctl --user stop ${WORKER_UNIT}); session processes keep running
   - hub stop (systemctl stop ${HUB_UNIT}) before the dump: the hub is the only database client and stays down
     through the dump, its verification and the flip
   - quiesced pg_dump canterlot-pre-${SHA}-<ts>.dump, verified
   - hub flip: cd ${HUB_BASE} && ln -s releases/${SHA} + mv -T; start ${HUB_UNIT} once (systemctl restart)
   - worker flip + start, state=live wait (worker down time ends here)
   - PWA after the worker is live (soft): canterlot.env.${SHA}, flip build, 'docker compose up -d ${WEB_CONTAINER}'
   - old _app/immutable chunk merge; verify.sh twice (the read-only verify gates above did run)
   - precompressed Content-Encoding probe (would start a one-off loopback Caddy inside the container)
   - geoip: canterlot-hub geoip update on the hub when [auth.geoip].path (canterlot-hub geoip path) is missing or older than ${GEOIP_MAX_AGE_DAYS} days (soft)
   - speech: restart ${SPEECH_UNIT} (bounded to ${SPEECH_RESTART_TIMEOUT} s) + health, or stop and disable it when ${SHA} has no canterlot-speech (soft, never blocks)
   - retention (retain.sh --apply --keep ${SHA} ...)
  WOULD RUN (only if the gates pass and the token matches this plan):
EOF
    plan_text "${SHA}" "${DIST}" "${BASE_HUB}" "${BASE_WEB}" "${BASE_WORKER}" "${PLAN_VZ}" | sed 's/^/   | /'
    if [ "${SKIP_VZDUMP}" = "1" ]; then
        echo "  rollback point would be: this run's quiesced pg_dump (manual restore only, see report on failure); no vzdump"
    else
        echo "  rollback points would be: this run's vzdump + pg_dump (manual restore only, see report on failure)"
    fi
    if [ "${NOT_RUN}" != "0" ] && [ "${ALLOW_SKIPPED}" = "0" ]; then
        log "dry-run FAIL: a read-only preflight/verify gate did not run (use --allow-skipped only to acknowledge a known gap)"
    fi
    if [ "${NOT_RUN}" != "0" ] && [ "${ALLOW_SKIPPED}" = "1" ]; then
        log "dry-run: read-only gate gaps explicitly allowed (--allow-skipped)"
    fi
    SOFT_NOW="$(soft_total)"
    if [ "${SOFT_NOW}" != "${SOFT_BEFORE}" ] || [ "${HARD_FAILURES}" != "${HARD_BEFORE}" ] || [ "${NOT_RUN}" != "0" ]; then
        log "dry-run FAIL: ${HARD_FAILURES} hard, ${SOFT_NOW} soft failures (with child scripts), not-run=${NOT_RUN}; no confirm token"
        write_result fail 1
        exit 1
    fi
    owner_checklist
    trap '' INT TERM HUP
    print_token
    log "dry-run PASS: every read-only preflight/verify gate ran, nothing written"
    write_result pass 0
    exit 0
fi


# --- боевой прогон и репетиция ниже: один и тот же код. ---
# В репетиции каждая запись проходит через run_write и печатается; чтения после
# неё видят живое (неизменённое) состояние, поэтому ожидаемые значения после
# записи — «как сейчас»: *_EXPECT ниже.
# Общая предпроверка репетиции и боевого прогона: preflight и target-check цели
# (dist, залитые каталоги на каждом хосте, бинари, openapi, EXPECT, база не впереди).
# Репетиция поэтому строгое надмножество dry-run; пропуски (NOT RUN) не допускаются.
PHASE="preflight"
export DEPLOY_SOFT_KIND=preflight
log "common preflight: preflight.sh and target-check.sh for ${SHA}"
fail_mark
run_child "${SCRIPT_DIR}/preflight.sh" "${SHA}" --source "${SOURCE_DIR}" --dist "${DIST_BASE:-${REPO_ROOT}/dist}" --state "${STATE_FILE}" \
    || die_after "preflight failed for ${SHA}: refusing before any write"
fail_mark
run_child "${SCRIPT_DIR}/target-check.sh" "${SHA}" --source "${SOURCE_DIR}" --dist "${DIST_BASE:-${REPO_ROOT}/dist}" \
    || die_after "target check failed for ${SHA}: refusing before any write"
skip_eligibility

# CSP, который уйдёт в canterlot.env.<sha>, обязан быть выведен из финального PWA-билда
# этого же dist: проверка до любого изменения (урок 1.5.0).
if CSP_BUILD_OUT="$(check_csp_matches_build)"; then
    log "CSP vs final build: ${CSP_BUILD_OUT}"
else
    die "CSP is not derived from the final PWA build, refusing before any flip: ${CSP_BUILD_OUT}"
fi

# Состояние ДО первого изменения: предыдущие релизы каждого компонента.
PREV_HUB_SHA="$(deployed_sha hub)"
PREV_WEB_SHA="$(deployed_sha web)"
PREV_WORKER_SHA="$(deployed_sha worker)"
# Базовое состояние одобрено в начале прогона (и в токене репетиции): ссылки не должны уйти за
# время предпроверки (ручной частичный выкат), иначе дальше пошли бы по устаревшим данным.
if [ "${PREV_HUB_SHA}" != "${BASE_HUB}" ] || [ "${PREV_WEB_SHA}" != "${BASE_WEB}" ] || [ "${PREV_WORKER_SHA}" != "${BASE_WORKER}" ]; then
    fail_mark
    fail_code baseline_drift
    die_after "the deployed releases changed after they were approved (hub ${BASE_HUB} -> ${PREV_HUB_SHA}, web ${BASE_WEB} -> ${PREV_WEB_SHA}, worker ${BASE_WORKER} -> ${PREV_WORKER_SHA}): run again"
fi
if is_rehearse; then
    HUB_EXPECT="${PREV_HUB_SHA}"
    WEB_EXPECT="${PREV_WEB_SHA}"
    WORKER_EXPECT="${PREV_WORKER_SHA}"
else
    HUB_EXPECT="${SHA}"
    WEB_EXPECT="${SHA}"
    WORKER_EXPECT="${SHA}"
fi
# Резерв целевого и предыдущего релизов на время операции: retain их не удалит
# между проверкой и flip (и после flip, пока оператор может вернуться назад).
RESERVED=0
release_reservations() {
    [ "${RESERVED}" = "1" ] || return 0
    RESERVED=0
    run_write "release hub reservations" unreserve_releases hub "${SHA}" "${PREV_HUB_SHA}" || log "could not release hub reservations: .reserved.* remain in ${HUB_BASE}"
    run_write "release web reservations" unreserve_releases web "${SHA}" "${PREV_WEB_SHA}" || log "could not release web reservations: .reserved.* remain in ${WEB_SITES_BASE}"
    run_write "release worker reservations" unreserve_releases worker "${SHA}" "${PREV_WORKER_SHA}" || log "could not release worker reservations: .reserved.* remain in ${WORKER_BASE}"
}
RESERVED=1
if ! { run_write "reserve hub releases" reserve_releases hub "${SHA}" "${PREV_HUB_SHA}" \
        && run_write "reserve web releases" reserve_releases web "${SHA}" "${PREV_WEB_SHA}" \
        && run_write "reserve worker releases" reserve_releases worker "${SHA}" "${PREV_WORKER_SHA}"; }; then
    die "cannot reserve releases for the run"
fi

# Stagedirs обязаны существовать до первого изменения (урок: flip в несуществующий релиз).
[ -f "${DIST}/RELEASE" ] || die "no RELEASE in dist: ${DIST}"
ssh_hub "test -d '${HUB_RELEASES}/${SHA}/bin'" || die "hub not staged: ${HUB_RELEASES}/${SHA}"
ssh_web "test -d '${WEB_RELEASES}/${SHA}/_app'" || die "web not staged: ${WEB_RELEASES}/${SHA}"
[ -x "${WORKER_RELEASES}/${SHA}/bin/canterlot-worker" ] || die "worker not staged"
# Предпосылки flip проверяются ДО остановки воркера: иначе leftover current.new
# или неполный релиз оставляли бы хаб нетронутым, а воркер — остановленным.
ssh_hub "test -x '${HUB_RELEASES}/${SHA}/bin/canterlot-hub' \
    && test -f '${HUB_RELEASES}/${SHA}/RELEASE' \
    && test -f '${HUB_RELEASES}/${SHA}/SHA256SUMS'" \
    || die "hub target release ${SHA} is incomplete"
if ssh_hub "test -e '${HUB_BASE}/current.new'"; then
    die "leftover ${HUB_BASE}/current.new: clean it up before cutover"
fi
EXPECTED_MIGR="$(grep '^migrations_last=' "${DIST}/RELEASE" | cut -d= -f2 | grep -oE '^[0-9]+' | sed 's/^0*//' || true)"
[ -n "${EXPECTED_MIGR}" ] || die "bad migrations_last in ${DIST}/RELEASE"
fail_mark
read_gates || die_after "read gates failed before any write"

# Миграции ДО первого изменения.
PREV_MIGR_MAX="$(hub_psql "select coalesce(max(version),0) from _sqlx_migrations where success")"
PREV_MIGR_FAILED="$(hub_psql "select count(*) from _sqlx_migrations where not success")"
log "previous releases: hub=${PREV_HUB_SHA} web=${PREV_WEB_SHA} worker=${PREV_WORKER_SHA}; migrations max=${PREV_MIGR_MAX} failed=${PREV_MIGR_FAILED}"
if is_rehearse; then MIGR_EXPECT="${PREV_MIGR_MAX}"; else MIGR_EXPECT="${EXPECTED_MIGR}"; fi

# Единственная ловушка на весь прогон: ставится один раз, снимается только после
# прошедшей проверки. Внутри обработчика сигналы глушатся, повторный вход невозможен.
# Решение принимается по записанным фактам, а не по имени фазы:
# - flip хаба не начинался: восстановление до flip (старт хаба на прежнем релизе,
#   если его уже остановили под дамп, и рестарт воркера на прежнем релизе, если
#   останавливали его; иначе восстанавливать нечего);
# - flip начат, ссылка не прочитана назад: чтение под host lock решает;
# - хаб переключён, новый воркер не доказан живым: остановить воркер и доложить;
# - новый воркер доказан живым: доложить, ничего не гасить.
PHASE="early"
WORKER_WAS_ACTIVE=0
WORKER_STOP_ISSUED=0
# Хаб останавливают под дамп (шаг 3б) и стартуют уже на новом релизе: до flip любой сбой
# поднимает его обратно на прежнем (recover_before_hub_flip).
HUB_STOP_ISSUED=0
HUB_STOP_EPOCH=""
HUB_START_ISSUED=0
HUB_FLIP_STARTED=0
WORKER_DOWNTIME=""
HUB_INTERRUPTION=""
VZ_ARCHIVE=""
DONE=0
FINAL_RC=0
ROLLING_BACK=0
RUN_TS="$(date -u +%Y%m%dT%H%M%SZ)"
RUN_DUMP="canterlot-pre-${SHA}-${RUN_TS}.dump"
if systemctl --user is-active --quiet "${WORKER_UNIT}"; then WORKER_WAS_ACTIVE=1; fi

facts_line() {
    printf 'vzdump done=%s%s, worker stopped (verified)=%s, dump verified=%s, hub flip started=%s, hub link read back=%s, new worker live=%s' \
        "$(yn "${VZDUMP_DONE}")" "$([ "${SKIP_VZDUMP}" = "1" ] && printf ' (skipped: %s)' "${VZDUMP_SKIP_REASON}")" "$(yn "${WORKER_STOPPED}")" "$(yn "${DUMP_VERIFIED}")" \
        "$(yn "${HUB_FLIP_STARTED}")" "$(yn "${HUB_FLIPPED}")" "$(yn "${WORKER_PROVEN}")"
}

# Одобренная база перед стопом: те же релизы по ссылкам, а при пропуске vzdump (--fast,
# --skip-ct-backup) ещё и согласие процессов и раздаваемого PWA с ссылками. Расхождение — отказ
# до остановки воркера (flip вперёд дополнительно сверяют ожидаемый прежний релиз под lock).
baseline_recheck() {
    local comp now base why
    for comp in hub web worker; do
        now="$(deployed_sha "${comp}")"
        case "${comp}" in hub) base="${PREV_HUB_SHA}" ;; web) base="${PREV_WEB_SHA}" ;; *) base="${PREV_WORKER_SHA}" ;; esac
        if [ "${now}" != "${base}" ]; then
            fail_mark
            fail_code baseline_drift
            cutover_hard_after "the ${comp} link changed after it was approved (was ${base}, now ${now}): refusing before the worker stop"
        fi
    done
    if [ "${SKIP_VZDUMP}" = "1" ] && ! is_rehearse; then
        if ! why="$(baseline_verify "${PREV_HUB_SHA}" "${PREV_WEB_SHA}" "${PREV_WORKER_SHA}" 2>&1)"; then
            fail_mark
            fail_code baseline_drift
            cutover_hard_after "the live baseline changed after it was approved: ${why}"
        fi
    fi
}

# Управляющий воркер до стопа: ровно процесс MainPID юнита и ничего больше
# (find_control_worker сам по себе не ослабляется). Юнит не активен — никого.
control_worker_exact() {
    local label="$1" main_pid found=""
    main_pid="$(unit_main_pid)" || main_pid=""
    if found="$(find_control_worker)"; then
        case "${found}" in
            *"; worker process "*)
                log "control-worker scan ${label} matched more than the unit MainPID ${main_pid:-none}: ${found}"
                return 1 ;;
        esac
        if [ -n "${main_pid}" ] && [ "${main_pid}" != "0" ] && [[ "${found}" == "worker process ${main_pid} "* ]]; then
            log "control-worker scan ${label}: exactly the unit process ${main_pid}"
            return 0
        fi
        log "control-worker scan ${label} matched something other than the unit MainPID ${main_pid:-none}: ${found}"
        return 1
    fi
    if [ -n "${main_pid}" ] && [ "${main_pid}" != "0" ]; then
        log "control-worker scan ${label} did not see the unit process ${main_pid}"
        return 1
    fi
    log "control-worker scan ${label}: no control worker runs (unit not active)"
    return 0
}

# Инвентарь сессий после vzdump: каждый записанный процесс жив с тем же тиком, затем
# сверка в обе стороны, как в воротах 1 preflight (строки running <-> супервизоры <->
# неосвобождённые записи ownership), заново: строка без супервизора, супервизор без
# строки, сиротская запись или переходная сессия — отказ до стопа. Сессия, начатая
# после preflight и прошедшая сверку, входит в снимок тиков (её сторожат дальше), её
# spec проверяется, spec_compat — против нового бинаря супервизора.
inventory_recheck() {
    local label="$1" before="${STATE_FILE}.before-regate" id
    if ! snapshot_drift "${STATE_FILE}" "${label}"; then
        log "a recorded session process disappeared or changed its start tick ${label}"
        fail_code session_inventory
        return 1
    fi
    log "recorded session PIDs and ticks intact ${label} (new children allowed)"
    cp "${STATE_FILE}" "${before}" || { log "cannot keep the preflight snapshot as ${before}"; return 1; }  # lint: local-temp
    if ! run_child "${SCRIPT_DIR}/preflight.sh" "${SHA}" --inventory "${label}" --source "${SOURCE_DIR}" \
            --dist "${DIST_BASE:-${REPO_ROOT}/dist}" --state "${STATE_FILE}"; then
        log "sessions, supervisors and ownership do not agree ${label}"
        return 1
    fi
    while read -r id _; do
        case "${id}" in "" | worker) continue ;; esac
        grep -q "^${id} " "${before}" || log "session ${id} started after the preflight: reconciled and added to the tick snapshot"
    done <"${STATE_FILE}"
    return 0
}

# Блок доклада печатается и кладётся в файл рядом с результатом (путь — в результате).
report_and_stop() {
    result_path
    RESULT_STOP_BLOCK="${RESULT_FILE%.result}.stop.txt"
    # Сначала файл, потом вывод: закрытый канал лога не должен лишить блок его файла.
    report_block >"${RESULT_STOP_BLOCK}" || RESULT_STOP_BLOCK=""
    if [ -n "${RESULT_STOP_BLOCK}" ]; then
        cat "${RESULT_STOP_BLOCK}" 2>/dev/null || true
        if [ -n "${CONTROL_LOG:-}" ]; then cat "${RESULT_STOP_BLOCK}" >>"${CONTROL_LOG}" 2>/dev/null || true; fi
    fi
}
report_block() {
    # Точное состояние на момент остановки + ручные команды (таблица Task 12).
    # Все запросы с запасным значением: обработчик не должен умирать сам.
    local hub_link hub_readyz migr_max migr_failed worker_state worker_link web_link live_n
    hub_link="$(ssh_hub "readlink '${HUB_CURRENT}'" 2>/dev/null || echo UNKNOWN)"
    hub_readyz="$(ssh_hub "curl -fsS -m 5 'http://${HUB_IP}:8080/readyz'" 2>/dev/null || echo FAIL)"
    migr_max="$(hub_psql_soft "select coalesce(max(version),0) from _sqlx_migrations where success")"
    migr_failed="$(hub_psql_soft "select count(*) from _sqlx_migrations where not success")"
    if systemctl --user is-active --quiet "${WORKER_UNIT}" 2>/dev/null; then worker_state="active"; else worker_state="STOPPED"; fi
    worker_link="$(readlink "${WORKER_CURRENT}" 2>/dev/null || echo UNKNOWN)"
    web_link="$(ssh_web "readlink '${WEB_BUILD_LINK}'" 2>/dev/null || echo UNKNOWN)"
    live_n="$(hub_psql_soft "select count(*) from executions where state = 'running'")"
    local speech_now speech_back_cmd
    speech_now="$(speech_state "${HUB_CURRENT}/bin/canterlot-speech" 2>/dev/null)" || speech_now="UNKNOWN"
    speech_back_cmd="$(ssh_cmd_text "${HUB_SSH}" "$(script_cmd_text \
        'systemctl cat "$3" >/dev/null 2>&1 || exit 0; if test -x "$1/releases/$2/bin/canterlot-speech"; then timeout "$4" systemctl restart "$3"; else systemctl stop "$3"; systemctl disable "$3"; fi' \
        "${HUB_BASE}" "${PREV_HUB_SHA}" "${SPEECH_UNIT}" "${SPEECH_RESTART_TIMEOUT}")")"
    local hub_back_cmd web_back_cmd worker_back_cmd hub_unres_cmd web_unres_cmd worker_unres_cmd hub_start_cmd
    hub_start_cmd="$(ssh_cmd_text "${HUB_SSH}" "$(locked_cmd_text "${HUB_BASE}/.deploy.lock" \
        'test "$(readlink "$1")" = "releases/$2" && systemctl start "$3"' \
        "${HUB_CURRENT}" "${PREV_HUB_SHA}" "${HUB_UNIT}")")"
    hub_back_cmd="$(ssh_cmd_text "${HUB_SSH}" "$(locked_cmd_text "${HUB_BASE}/.deploy.lock" \
        'rm -f "$1/current.new" && '"${HUB_FLIP_SCRIPT}"' && systemctl restart "$4"' \
        "${HUB_BASE}" "${PREV_HUB_SHA}" "${HUB_CURRENT}" "${HUB_UNIT}")")"
    web_back_cmd="$(ssh_cmd_text "${WEB_SSH}" "$(locked_cmd_text "${WEB_SITES_BASE}/.deploy.lock" \
        'cd "$1" && test -d "releases/$2/_app" && rm -f build.new && ln -s "releases/$2" build.new && mv -T build.new build && cp "$3" "$4" && cd "$5" && docker compose up -d "$6"' \
        "${WEB_SITES_BASE}" "${PREV_WEB_SHA}" "${WEB_ENV}.${PREV_WEB_SHA}" "${WEB_ENV}" "${WEB_COMPOSE_DIR}" "${WEB_CONTAINER}")")"
    worker_back_cmd="$(locked_cmd_text "${WORKER_BASE}/.deploy.lock" \
        'cd "$1" && test -x "releases/$2/bin/canterlot-worker" && rm -f current.new && ln -s "releases/$2" current.new && mv -T current.new current' \
        "${WORKER_BASE}" "${PREV_WORKER_SHA}")"
    hub_unres_cmd="$(ssh_cmd_text "${HUB_SSH}" "$(locked_cmd_text "${HUB_BASE}/.deploy.lock" "${UNRESERVE_SCRIPT}" "${HUB_BASE}" "${SHA}" "${PREV_HUB_SHA}")")"
    web_unres_cmd="$(ssh_cmd_text "${WEB_SSH}" "$(locked_cmd_text "${WEB_SITES_BASE}/.deploy.lock" "${UNRESERVE_SCRIPT}" "${WEB_SITES_BASE}" "${SHA}" "${PREV_WEB_SHA}")")"
    worker_unres_cmd="$(locked_cmd_text "${WORKER_BASE}/.deploy.lock" "${UNRESERVE_SCRIPT}" "${WORKER_BASE}" "${SHA}" "${PREV_WORKER_SHA}")"
    # Таблица восстановления — по записанным фактам: до flip хаба только воркер; хаб
    # переключён, новый воркер не доказан — полная таблица; новый воркер жив — только вперёд.
    local stage="post-flip"
    if [ "${WORKER_PROVEN}" = "1" ]; then
        stage="worker-live"
    elif [ "${HUB_FLIP_STARTED}" = "0" ] && [ "${HUB_FLIPPED}" = "0" ]; then
        stage="pre-flip"
    fi
    case "${stage}" in
        pre-flip)
            if [ "${HUB_STOP_ISSUED}" = "1" ]; then
                printf 'STOP BEFORE THE HUB FLIP (phase %s): the hub was stopped for the dump and never flipped, database untouched; recovery by the script: %s.\n' "${PHASE}" "${RESULT_RECOVERY:-none}"
            else
                printf 'STOP BEFORE THE HUB FLIP (phase %s): hub and database untouched; recovery by the script: %s.\n' "${PHASE}" "${RESULT_RECOVERY:-none}"
            fi ;;
        worker-live) printf 'STOP-AND-REPORT (phase %s): automation halted; the new worker is live on %s, so recovery is forward-only.\n' "${PHASE}" "${SHA}" ;;
        *) printf 'STOP-AND-REPORT (phase %s): automation halted, nothing else will be touched.\n' "${PHASE}" ;;
    esac
    local vzdump_state_line vzdump_fallback dump_state_line
    if [ "${DUMP_VERIFIED}" = "1" ]; then
        dump_state_line="${HUB_BACKUP_DIR}/${RUN_DUMP} (quiesced: taken with the worker and the hub stopped, verified readable before the hub flip)"
    else
        dump_state_line="none usable: this run did not finish a verified dump before this stop (a file named ${HUB_BACKUP_DIR}/${RUN_DUMP} may exist: do not trust it without review)"
    fi
    if [ "${SKIP_VZDUMP}" = "1" ]; then
        if [ "${DUMP_VERIFIED}" = "1" ]; then
            vzdump_state_line="none (skipped: ${VZDUMP_SKIP_REASON}); the verified dump above is this run's only restore point"
            vzdump_fallback="       There is no vzdump from this run (skipped: no migration changed), so the quiesced dump is the only restore point of this run."
        else
            vzdump_state_line="none (skipped: ${VZDUMP_SKIP_REASON}); and this run has no verified dump either"
            vzdump_fallback="       This run has no restore point at all (no vzdump, no verified dump): decide with the owner before any step below."
        fi
    elif [ "${VZDUMP_DONE}" != "1" ]; then
        vzdump_state_line="none: the vzdump had not completed before this stop"
        if [ "${DUMP_VERIFIED}" = "1" ]; then
            vzdump_fallback="       This run has no completed vzdump, so the verified dump is its only restore point."
        else
            vzdump_fallback="       This run has neither a completed vzdump nor a verified dump: decide with the owner before any step below."
        fi
    else
        vzdump_state_line="notes pre-${SHA}-${RUN_TS}${VZ_ARCHIVE:+, archive ${VZ_ARCHIVE}} (whole CT, taken earlier, while the worker still ran)"
        vzdump_fallback="       The vzdump above is a separate, earlier whole-CT restore point: restoring it loses what the worker
       wrote between the vzdump and its stop, so it is the fallback when the dump itself is unusable:"
    fi
    cat <<EOF
  facts: $(facts_line)
  live state:
    hub current        = ${hub_link} (was ${PREV_HUB_SHA} before this run)
    hub readyz         = ${hub_readyz}
    hub migrations     = max ${migr_max} failed ${migr_failed} (was max ${PREV_MIGR_MAX} failed ${PREV_MIGR_FAILED})
    worker             = ${worker_state}, current ${worker_link} (was ${PREV_WORKER_SHA})
    web build          = ${web_link} (was releases/${PREV_WEB_SHA})
    live executions    = ${live_n} (sessions keep running in their supervisors and buffer journals)
    speech unit        = ${SPEECH_UNIT}: ${speech_now} (dictation only, never blocks recovery)
    this run's dump   = ${dump_state_line}
    this run's vzdump = ${vzdump_state_line}
EOF
    case "${stage}" in
        pre-flip)
            if [ "${HUB_STOP_ISSUED}" = "1" ]; then
                cat <<EOF
  manual steps: no hub flip and no database step (the hub was stopped for the dump and never flipped; the
  database is the one the old hub runs on).
    0. only when hub readyz above is not ok: start the hub on its previous release ${PREV_HUB_SHA} (current
       still points to it), under the host lock:
         ${hub_start_cmd}
EOF
            else
                cat <<EOF
  manual steps: no hub or database step (the hub was never flipped; the database is the one the old hub runs on).
EOF
            fi
            cat <<EOF
    1. only when the recovery above is needs_owner: put the worker back on its previous release ${PREV_WORKER_SHA}
       (under the host lock), then start it:
         ${worker_back_cmd}
         systemctl --user start ${WORKER_UNIT}
    2. if .reserved.* markers remain on a host, release this run's reservations:
         ${hub_unres_cmd}
         ${web_unres_cmd}
         ${worker_unres_cmd}
EOF
            return 0 ;;
        worker-live)
            cat <<EOF
  the new worker has connected to the new hub: only forward fixes remain. Its journals may already be past
  this run's dump, and an older hub is not guaranteed to accept them (it stops on VersionMissing).
  ordinary steps (run by hand, each takes the host lock):
    1. PWA broken: restore the previous web build (PWA only; hub and worker keep running): build back, env back, one recreate:
         ${web_back_cmd}
    2. when everything is resolved, release this run's reservations:
         ${hub_unres_cmd}
         ${web_unres_cmd}
         ${worker_unres_cmd}
  hub flip back, DB restore from this run's dump or a worker downgrade: reviewed recovery, causes state_divergence.
  Never an ordinary step: decide it with the owner first (docs/deploy/pilot.md §11, recovery by facts); the
  prerequisites of an old hub (Caddy auth block, hub.toml keys, sign-in pushes, [dictation]) are listed there.
EOF
            return 0 ;;
    esac
    cat <<EOF
  manual recovery (Task 12 rollback table — run by hand, in this order).
  Every flip below takes the same host lock as cutover and retention, and re-checks
  the target release inside it:
    0. before flipping the hub back to a release without own sign-in (1.29 and older), in this order:
       a. restore an auth block (basic_auth or forward_auth) in Caddy first: the old hub trusts Remote-User
          from the proxy and Caddy no longer asks for a login. Keep stripping Remote-*; run check-proxy.sh afterwards.
       b. remove [auth] (with [auth.geoip]) and session_check_interval under [http.ws] from ${HUB_CONFIG}:
          the old hub refuses unknown keys (deny_unknown_fields) and would not start.
       c. if the old hub will run on this database (no restore from the dump), cancel the pending sign-in
          pushes first: the old hub cannot read a push row without a conversation and its whole delivery
          pass fails until they go stale:
            runuser -u canterlot -- psql -h '${HUB_PG_SOCKET}' -d '${HUB_PG_DB}' -c "update owner_pushes set state='cancelled',updated_at=clock_timestamp() where state='pending' and kind in ('sign_in','sign_in_failures','sign_in_lock','session_country')"
       d. remove [dictation] from ${HUB_CONFIG} before starting a hub older than the dictation release
          (deny_unknown_fields, like [provider_status]).
    1. hub broken, no new migration (flip back + one restart):
         ${hub_back_cmd}
       after any hub flip back (rows 1 and 2): restart ${SPEECH_UNIT} if the release has bin/canterlot-speech,
       otherwise stop and disable it so it is not left failing (no-op when the unit is not installed):
         ${speech_back_cmd}
    2. hub broken after a new migration (e.g. 0088_provider_status, 0091_dictation_terms): full DB restore
       from this run's verified quiesced dump (manual only; rollback-db.sh also brings ${SPEECH_UNIT} in line with the release).
${vzdump_fallback}
         scripts/deploy/rollback-db.sh '${HUB_BACKUP_DIR}/${RUN_DUMP}' --to ${PREV_HUB_SHA}${DB_SYSID:+ --expect-system-id ${DB_SYSID} --expect-db-oid ${DB_OID}}
         # it refuses while the worker is active, stops the hub, runs dropdb + createdb -O canterlot
         # + pg_restore --exit-on-error, starts the old hub and checks readyz loudly; on a failed
         # restore it starts nothing. Never start the worker on a restored DB by hand without review.
    3. PWA broken (the PWA step runs after the new worker is live; the worker is never stopped for it):
       flip build back, restore env, one recreate:
         ${web_back_cmd}
    4. worker broken or stopped: flip ${WORKER_CURRENT} back, then start (never below a live supervisor release);
       a worker release before the delegate MCP allowlist refuses [execution].delegate_mcp_servers in
       ${WORKER_CONFIG} (deny_unknown_fields): remove that key before starting it:
         ${worker_back_cmd}
         systemctl --user start ${WORKER_UNIT}
    5. when everything is resolved, release this run's reservations (retention keeps these releases until then):
         ${hub_unres_cmd}
         ${web_unres_cmd}
         ${worker_unres_cmd}
EOF
}

recover_before_hub_flip() {
    # Хаб и база не тронуты. Воркер не останавливали — восстанавливать нечего;
    # останавливали — поднимаем его на прежнем релизе.
    if [ "${WORKER_STOP_ISSUED}" = "0" ]; then
        log "STOP before hub flip (phase ${PHASE}): nothing was stopped or flipped (vzdump done: $(yn "${VZDUMP_DONE}")); worker ${WORKER_UNIT}, hub and DB untouched"
        release_reservations
        RESULT_RECOVERY="nothing_to_recover"
        if [ "${VZDUMP_STARTED}" = "0" ]; then write_result refused 1; exit 1; fi
        report_and_stop
        write_result failed_before_flip 1
        exit 1
    fi
    # Хаб останавливали под дамп, flip не состоялся: current — прежний релиз, база не тронута.
    # Он поднимается раньше воркера. Не поднялся — воркер всё равно возвращается на прежний релиз
    # (он переподключится сам), а доклад требует владельца и печатает команду старта.
    HUB_BACK="untouched"
    if [ "${HUB_STOP_ISSUED}" = "1" ]; then
        log "STOP before hub flip (phase ${PHASE}): the hub was stopped for the dump and never flipped, DB untouched; starting the hub on ${PREV_HUB_SHA}, then the worker"
        # Сверка ссылки и старт — одно действие под замком хоста: юнит запускает то, на что ссылка
        # указывает сейчас, и ссылка, переставленная руками после стопа, подняла бы другой бинарь с
        # его миграциями, а readyz записался бы как возвращение прежнего хаба. Не та ссылка — код 3,
        # хаб не стартует, нужен владелец.
        HUB_BACK="down"
        HUB_START_RC=0
        HUB_START_OUT="$(run_write "start hub on its previous release" hub_locked \
            'l="$(readlink "$1")"; if [ "${l}" != "releases/$2" ]; then printf "%s\n" "${l:-unreadable}"; exit 3; fi; systemctl start "$3"' \
            "${HUB_CURRENT}" "${PREV_HUB_SHA}" "${HUB_UNIT}")" || HUB_START_RC=$?
        if [ "${HUB_START_RC}" = "3" ]; then
            HUB_BACK="moved"
            log "hub link is ${HUB_START_OUT}, not releases/${PREV_HUB_SHA}: NOT starting the hub on it (someone changed the link after the stop); needs the owner loudly"
        elif [ "${HUB_START_RC}" != "0" ]; then
            log "hub start command failed (exit ${HUB_START_RC}): needs the owner loudly"
        fi
        for _ in $(seq 1 "${READYZ_POLLS:-30}"); do
            [ "${HUB_BACK}" != "moved" ] || break
            HUB_BACK_READYZ="$(ssh_hub "curl -fsS -m 2 'http://${HUB_IP}:8080/readyz'" 2>/dev/null)" || HUB_BACK_READYZ=""
            if [ "${HUB_BACK_READYZ}" = '{"status":"ok"}' ]; then
                HUB_BACK="up"
                break
            fi
            sleep 1
        done
        if [ "${HUB_BACK}" = "up" ]; then
            log "hub is back on its previous release ${PREV_HUB_SHA} (readyz ok); the database is the one it ran on"
        elif [ "${HUB_BACK}" = "moved" ]; then
            log "hub left stopped: its link is ${HUB_START_OUT}, the start command in the report below checks the link first"
        else
            log "hub did NOT come back on ${PREV_HUB_SHA} (no readyz ok): needs the owner loudly"
        fi
    else
        log "STOP before hub flip (phase ${PHASE}): hub and DB untouched, restarting worker"
    fi
    PREV_LINK="$(readlink "${WORKER_CURRENT}" 2>/dev/null | sed 's|.*/||')"
    if [ "${PREV_LINK}" != "${PREV_WORKER_SHA}" ]; then
        log "worker current is ${PREV_LINK}, expected previous release ${PREV_WORKER_SHA}: NOT starting it"
        release_reservations
        RESULT_RECOVERY="needs_owner"
        report_and_stop
        write_result failed_before_flip 1
        exit 1
    fi
    if [ "${WORKER_WAS_ACTIVE}" = "1" ]; then
        if ! systemctl --user is-active --quiet "${WORKER_UNIT}" 2>/dev/null; then
            run_write "restart worker on its previous release" worker_locked 'systemctl --user start "$1"' "${WORKER_UNIT}" || log "worker start command failed: needs the owner loudly"
        fi
        if systemctl --user is-active --quiet "${WORKER_UNIT}" 2>/dev/null; then
            if wait_worker_exe "${START_WAIT_POLLS:-60}"; then PREV_EXE="${WAIT_EXE}"; else PREV_EXE="unknown"; fi
            case "${PREV_EXE}" in
                "${WORKER_RELEASES}/${PREV_WORKER_SHA}/"*)
                    RESULT_RECOVERY="worker_restarted"
                    log "worker restarted on its previous release ${PREV_WORKER_SHA} (hub ${PREV_HUB_SHA} untouched)" ;;
                *)
                    RESULT_RECOVERY="needs_owner"
                    log "worker is active but its exe is ${PREV_EXE}, not previous release ${PREV_WORKER_SHA}: needs the owner loudly" ;;
            esac
        else
            RESULT_RECOVERY="needs_owner"
            log "worker could NOT be restarted on ${PREV_WORKER_SHA}: needs the owner loudly"
        fi
    else
        RESULT_RECOVERY="worker_restarted"
        log "worker was not active before the run; left stopped"
    fi
    # Восстановление полное, только если и остановленный под дамп хаб снова отвечает.
    if [ "${HUB_BACK}" = "down" ] || [ "${HUB_BACK}" = "moved" ]; then RESULT_RECOVERY="needs_owner"; fi
    release_reservations
    report_and_stop
    write_result failed_before_flip 1
    exit 1
}

post_flip_stop() {
    # После flip хаба любая неудача/сигнал: остановить воркер (сессии живут
    # в сопровождениях) и только доложить. Ни базы, ни хаба не трогаем —
    # ручной откат базы описан в отчёте и выполняется только человеком.
    # stop идемпотентен и обязателен даже для activating/auto-restart:
    # is-active в этих состояниях ненулевой, но юнит сам поднимется позже.
    log "failure after the hub flip: stopping worker ${WORKER_UNIT} (sessions survive in supervisors)"
    if [ "${HUB_STOP_ISSUED}" = "1" ] && [ "${HUB_START_ISSUED}" = "0" ]; then
        log "the hub was stopped for the dump and has not been started on any release since: it is DOWN; rows 1 and 2 of the table below start it"
    fi
    run_write "stop worker after a post-flip failure" systemctl --user stop "${WORKER_UNIT}" || log "worker stop command failed: needs the owner loudly"
    STOPPED_STATE="$(systemctl --user show "${WORKER_UNIT}" -p ActiveState --value 2>/dev/null || echo unknown)"
    STOPPED_PID="$(systemctl --user show "${WORKER_UNIT}" -p MainPID --value 2>/dev/null || echo unknown)"
    if [ "${STOPPED_STATE}" = "inactive" ] && [ "${STOPPED_PID}" = "0" ]; then
        log "worker verified stopped (inactive, no MainPID)"
    else
        log "worker did NOT stop cleanly (ActiveState=${STOPPED_STATE}, MainPID=${STOPPED_PID}): needs the owner loudly"
    fi
    report_and_stop
    write_result stop_and_report 1
    exit 1
}

on_end() {
    # Первым делом глушим сигналы: окно между взведением флага и trap ''
    # позволяло второму сигналу войти в обработчик и оборвать восстановление.
    # HUP здесь обязателен: terminal/ssh hangup не должен убивать восстановление.
    trap '' INT TERM HUP EXIT
    if [ "${ROLLING_BACK}" = "1" ]; then
        # Повторный вход возвращается в уже работающий обработчик, а не выходит. Сигналом сюда
        # не попасть (они заглушены строкой выше, а флаг ставится после); все остальные пути
        # обработчика кончаются exit, чего требуют ловушки сигналов ниже.
        return 0
    fi
    restore_run_streams
    ROLLING_BACK=1
    set +e
    if [ "${DONE}" = "1" ]; then exit "${FINAL_RC:-0}"; fi
    if is_rehearse; then
        # Репетиция ничего не меняла: никакого восстановления, только доклад.
        log "REHEARSAL FAIL at phase ${PHASE}: nothing was written (every write above was printed only); fix the cause before a real run"
        if [ "${FAIL_EXPLAINED}" = "0" ]; then fail_code unknown; fi
        release_reservations
        rm -f "${REHEARSE_COUNT_FILE}"  # lint: local-temp
        write_result fail 1
        exit 1
    fi
    log "facts at the stop: $(facts_line)"
    if [ "${HUB_FLIP_STARTED}" = "0" ]; then
        recover_before_hub_flip
    elif [ "${HUB_FLIPPED}" = "0" ]; then
        # Проверяем фактическое состояние current, а не флаг: mv мог успеть или
        # не успеть. Точно прежний -> безопасное допеределочное восстановление;
        # изменился или неизвестен -> STOP-and-report.
        # Под тем же host lock, что и flip: если ssh оборвался, а удалённый flip ещё держит
        # lock, чтение дождётся его конца и увидит настоящий current. Не удалось
        # прочитать (транспорт, таймаут lock) — состояние неизвестно, то есть post-flip.
        HUB_NOW_ABS="$(hub_locked 'readlink -m "$1"' "${HUB_CURRENT}" 2>/dev/null)" || HUB_NOW_ABS="UNKNOWN" # lint: read-only (lock-wait readback)
        if [ -n "${PREV_HUB_SHA}" ] && [ "${HUB_NOW_ABS}" = "${HUB_RELEASES}/${PREV_HUB_SHA}" ]; then
            log "hub flip failed but current is provably unchanged (${HUB_NOW_ABS}): pre-flip recovery"
            run_write "remove leftover hub current.new" hub_locked 'rm -f "$1"' "${HUB_BASE}/current.new" || log "could not remove leftover current.new: needs the owner loudly"
            HUB_FLIP_STARTED=0
            recover_before_hub_flip
        else
            log "hub flip failed with current ${HUB_NOW_ABS} (was releases/${PREV_HUB_SHA}): treating as post-flip"
            HUB_FLIPPED=1
            post_flip_stop
        fi
    elif [ "${WORKER_PROVEN}" = "1" ]; then
        # Воркер уже доказанно жив на новом релизе (state="live", exe из
        # релиза, NRestarts=0, инвариант сессий): гасить его нельзя — на этой
        # же машине живут оркестратор и отчёты, остановка глушит их все
        # (инцидент после 1.19.1: отчёт некому было доставить 25 минут).
        # Хаб, воркер и PWA остаются как есть, retention пропускается; сбой или
        # сигнал в шаге PWA тоже сюда: PWA идёт после доказанного воркера.
        if [ "${PHASE}" = "pwa" ]; then
            log "stopped during the PWA step after the worker was verified live on ${SHA}: hub and worker keep running; the PWA state is below (step 1 restores the previous build, PWA only); retention skipped"
        else
            log "failure after the worker was verified live on ${SHA}: leaving hub, PWA and worker running (retention skipped)"
        fi
        report_and_stop
        write_result stop_and_report 1
        exit 1
    else
        post_flip_stop
    fi
}
trap on_end EXIT
# Хвост — тот же обход, что у ловушек выше.
trap 'RESULT_SIGNAL=INT; on_end'"${SIGNAL_TRAP_TAIL}" INT
trap 'RESULT_SIGNAL=TERM; on_end'"${SIGNAL_TRAP_TAIL}" TERM
trap 'RESULT_SIGNAL=HUP; on_end'"${SIGNAL_TRAP_TAIL}" HUP
# shellcheck disable=SC2317 # вызывается из функций выше и ниже
cutover_hard() { FAIL_EXPLAINED=1; HARD_FAILURES=$((HARD_FAILURES + 1)); hard_record; fail_code unknown; log "HARD-FAIL: $*"; exit 1; }
# Отказ проверки, чья причина уже записана с кодом после fail_mark (иначе unknown).
cutover_hard_after() {
    FAIL_EXPLAINED=1
    HARD_FAILURES=$((HARD_FAILURES + 1))
    hard_record
    [ "$(fail_count)" -gt "${FAIL_MARK}" ] || fail_code unknown
    log "HARD-FAIL: $*"
    exit 1
}

# Репетиция ожидания старта воркера против НАСТОЯЩЕГО юнита: тот же
# wait_worker_exe, но первые опросы подменены состояниями, которые роняли
# выкаты 1.18.0/1.18.1 (пустой MainPID, MainPID=0, ENOENT у /proc/<pid>/exe на
# переходе exec). Потом — реальные переходы exec собственных коротких детей.
_wait_and_print() {
    if wait_worker_exe "$1"; then
        printf '%s %s' "${WAIT_PID}" "${WAIT_EXE}"
        return 0
    fi
    return 1
}
rehearse_start_wait_scenarios() {
    local spec part dir out rc want_pid="${WAIT_PID}" want_exe="${WAIT_EXE}" calls misses child seen i
    log "rehearse: start-wait scenario A (live unit, no faults): pid ${want_pid} exe ${want_exe}"
    for spec in "pid-empty:3" "pid-zero:2" "exe-enoent:3" "pid-empty:2,exe-enoent:2"; do
        dir="$(mktemp -d)"
        IFS=, read -r -a parts <<<"${spec}"
        for part in "${parts[@]}"; do printf '%s\n' "${part#*:}" >"${dir}/${part%%:*}"; done
        rc=0
        out="$(START_WAIT_FAULT_DIR="${dir}" _wait_and_print "${START_WAIT_POLLS:-60}")" || rc=$?
        calls="$(cat "${dir}"/calls-* 2>/dev/null | wc -l)"
        rm -rf "${dir}"  # lint: local-temp
        if [ "${rc}" != "0" ] || [ "${out}" != "${want_pid} ${want_exe}" ]; then
            cutover_hard "rehearse: start-wait scenario ${spec} did not recover to the live process (rc ${rc}, got '${out}')"
        fi
        log "rehearse: start-wait scenario ${spec}: ${calls} faulty polls absorbed, then pid ${want_pid} from the live unit"
    done
    # PID так и не появляется: цикл обязан кончиться чистым кодом 1, не обрывом set -e.
    dir="$(mktemp -d)"
    printf '1000\n' >"${dir}/pid-zero"
    rc=0
    out="$(START_WAIT_FAULT_DIR="${dir}" _wait_and_print 4)" || rc=$?
    rm -rf "${dir}"  # lint: local-temp
    [ "${rc}" = "1" ] || cutover_hard "rehearse: start-wait with a PID that never appears returned rc ${rc} ('${out}'), expected a clean 1"
    log "rehearse: start-wait scenario never-appears: loop ended with a clean rc 1 after 4 polls (the caller's guard fires, no set -e abort)"
    # Настоящие переходы exec: readlink /proc/<pid>/exe у только что
    # запущенного ребёнка бывает пустым. proc_exe обязан это переживать.
    misses=0
    seen=0
    for i in $(seq 1 "${REHEARSE_EXEC_CHILDREN:-50}"); do
        bash -c 'exec sleep 0.01' &
        child=$!
        out="$(proc_exe "${child}")"
        if [ -z "${out}" ]; then misses=$((misses + 1)); else seen=$((seen + 1)); fi
        wait "${child}" 2>/dev/null || true
    done
    log "rehearse: real exec transitions: ${i} own short-lived children, exe unreadable ${misses} times, readable ${seen} times, no abort"
}

log "deployed hub release before cutover: ${PREV_HUB_SHA}"
if [ "${SKIP_VZDUMP}" = "1" ]; then
    log "order: (no vzdump) -> read gates + session inventory again -> worker stop -> hub stop -> quiesced pg_dump + verify -> hub flip + start -> worker flip + start + live -> PWA flip + Caddy recreate -> speech, chunk merge, maintenance, verify x2, geoip, retention"
else
    log "order: vzdump (everything runs) -> read gates + session inventory again -> worker stop -> hub stop -> quiesced pg_dump + verify -> hub flip + start -> worker flip + start + live -> PWA flip + Caddy recreate -> speech, chunk merge, maintenance, verify x2, geoip, retention"
fi

# 1. vzdump снимается, пока всё работает: снимок CT атомарен и не требует тишины
# писателей. Несущая точка восстановления — проверенный pg_dump после стопа воркера.
# Без миграций (--fast, --skip-ct-backup) vzdump не снимается: ворота и инвентарь ниже всё
# равно идут заново, перед самым стопом.
control_worker_exact "before vzdump" || cutover_hard "control-worker scan before vzdump: refusing to start the cutover"
if [ "${SKIP_VZDUMP}" = "1" ]; then
    REGATE_LABEL="before the worker stop"
    log "vzdump skipped: ${VZDUMP_SKIP_REASON}; the restore point is the quiesced pg_dump taken after the worker stop"
else
    REGATE_LABEL="after vzdump"
    log "fresh vzdump of CT ${HUB_CTID} while hub and worker run (notes pre-${SHA}-${RUN_TS})"
    PHASE="backing-up"
    VZDUMP_STARTED=1
    VZ_OUT="$(run_write "vzdump" ssh_pmx "vzdump ${HUB_CTID} --mode snapshot --storage ${PBS_STORAGE} --notes-template 'pre-${SHA}-${RUN_TS}' 2>&1")" \
        || { printf '%s\n' "${VZ_OUT}" | tail -5 >&2; cutover_hard "vzdump failed"; }
    if is_rehearse; then
        log "rehearse: vzdump not run"
    else
        case "${VZ_OUT}" in
            *"Backup job finished successfully"*) ;;
            *) printf '%s\n' "${VZ_OUT}" | tail -5 >&2; cutover_hard "vzdump did not report 'Backup job finished successfully'" ;;
        esac
        # Имя архива: формулировка PBS менялась (урок 1.16.1-1.18.1), поэтому запасной
        # разбор по форме id ct/<ctid>/<время>Z.
        VZ_ARCHIVE="$(printf '%s\n' "${VZ_OUT}" | grep -oE "creating (vzdump archive|Proxmox Backup Server archive) '[^']+'" | sed "s/.*'\(.*\)'/\1/" | tail -1 || true)"
        [ -n "${VZ_ARCHIVE}" ] || VZ_ARCHIVE="$(printf '%s\n' "${VZ_OUT}" | grep -oE "ct/${HUB_CTID}/[0-9T:.-]+Z" | tail -1 || true)"
        log "vzdump done: archive ${VZ_ARCHIVE:-unparsed (see the vzdump output)}, notes pre-${SHA}-${RUN_TS}"
    fi
    VZDUMP_DONE=1
fi

# 2. vzdump идёт до минуты: ворота чтения и инвентарь сессий заново, прямо перед стопом.
PHASE="regating"
log "re-checking read gates and the session inventory ${REGATE_LABEL}"
fail_mark
read_gates || cutover_hard_after "read gates failed ${REGATE_LABEL}"
baseline_recheck
fail_mark
inventory_recheck "${REGATE_LABEL}" || cutover_hard_after "the session inventory changed ${REGATE_LABEL}: refusing before the worker stop"
control_worker_exact "before the worker stop" || cutover_hard "control-worker scan before the worker stop"

# С первой остановки управляющая оболочка не умирает от SIGPIPE: ручная команда §11.7 пишет лог
# через tee, и пропавший читатель канала иначе убивал прогон на ближайшей строке, до восстановления
# и без файла результата, с остановленными хабом и воркером. Строки лога с этой точки пишутся и
# напрямую в свой файл рядом с результатом (CONTROL_LOG), так что итог восстановления виден и без
# канала. Дочерние процессы наследуют игнор: ранний выход читателя для них — EPIPE, а не сигнал,
# под pipefail это тот же отказ.
trap '' PIPE
result_path
CONTROL_LOG="${RESULT_FILE%.result}.recovery.log"
: >"${CONTROL_LOG}" 2>/dev/null || CONTROL_LOG=""
log "control log: every line from the first stop on also goes to ${CONTROL_LOG:-nowhere (the file cannot be created)}; a closed log reader no longer stops the run or its recovery"

# 3. Стоп воркера: писатели базы затихают для pg_dump.
log "stopping worker ${WORKER_UNIT} (sessions survive in supervisors)"
LIVE_MAIN_PID="$(unit_main_pid)"
WORKER_STOP_EPOCH="$(date -u +%s)"
WORKER_STOP_ISO="$(date -u '+%Y-%m-%d %H:%M:%S')"
PHASE="worker-stopping"
WORKER_STOP_ISSUED=1
run_write "stop worker" systemctl --user stop "${WORKER_UNIT}"
PHASE="worker-stopped"
# Остановка подтверждается чтением (а не паузой): юнит inactive и MainPID 0.
# Каждое чтение защищено: пустой ответ в окне перехода не роняет прогон.
STOP_STATE=""
for _ in $(seq 1 "${STOP_WAIT_POLLS:-20}"); do
    STOP_STATE="$(systemctl --user show "${WORKER_UNIT}" -p ActiveState --value 2>/dev/null)" || STOP_STATE=""
    if [ "${STOP_STATE}" = "inactive" ] || [ "${STOP_STATE}" = "failed" ]; then break; fi
    if is_rehearse; then break; fi
    sleep "${START_POLL}"
done
if is_rehearse; then
    log "rehearse: worker left running (ActiveState=${STOP_STATE:-unreadable}, MainPID=${LIVE_MAIN_PID:-none}); the stop wait loop ran once against the live unit"
elif [ "${STOP_STATE}" != "inactive" ] && [ "${STOP_STATE}" != "failed" ]; then
    cutover_hard "worker unit did not stop (ActiveState=${STOP_STATE:-unreadable})"
fi
# Остановка юнита не доказывает отсутствие воркера: управляющий `canterlot-worker run`,
# запущенный вне systemd, пережил бы бэкапы и миграцию хаба. Тот же охранник, что в
# rollback-db: супервизоры, релеи и клиенты аренды пропускаются, тестовые воркеры вне
# корня установки и не на прод-конфиге только печатаются, любой прод-воркер — отказ.
# В репетиции воркер жив: охранник обязан найти ровно его (и ничего чужого).
if FOREIGN_WORKER="$(find_control_worker)"; then
    if is_rehearse; then
        case "${FOREIGN_WORKER}" in
            *"; worker process "*) cutover_hard "rehearse: the control-worker scan matched more than the unit MainPID ${LIVE_MAIN_PID:-none}: ${FOREIGN_WORKER}" ;;
            "worker process ${LIVE_MAIN_PID} "*) log "rehearse: the control-worker scan finds exactly the live unit process (${FOREIGN_WORKER}); supervise/mcp-relay skipped" ;;
            *) cutover_hard "rehearse: the control-worker scan matched something other than the unit MainPID ${LIVE_MAIN_PID:-none}: ${FOREIGN_WORKER}" ;;
        esac
    else
        cutover_hard "${FOREIGN_WORKER} after the unit stop: refusing to back up and migrate under a live worker"
    fi
else
    if is_rehearse && [ -n "${LIVE_MAIN_PID}" ] && [ "${LIVE_MAIN_PID}" != "0" ]; then
        cutover_hard "rehearse: the control-worker scan did not see the live unit process ${LIVE_MAIN_PID}"
    fi
    log "no control worker process left after the unit stop"
fi
# Инвариант сессий без воркера: каждый записанный процесс жив с тем же тиком.
# Новые транзиентные дети допустимы (урок 1.17.0) и только печатаются.
snapshot_drift "${STATE_FILE}" "after worker stop" \
    || cutover_hard "a recorded session process disappeared or changed its start tick after the worker stop"
log "recorded session PIDs and ticks unchanged after worker stop (new transient children allowed)"
WORKER_STOPPED=1

# 3б. Стоп хаба до дампа. Единственный клиент базы — хаб: пока он работает, он принимает ввод
# владельца из PWA, ответы на разрешения, срабатывания планировщика. pg_dump фиксирует снимок на
# своём старте, поэтому всё, что хаб записал бы между снимком и своим рестартом на шаге 5, при
# откате базы на этот дамп пропало бы без следа. Хаб стоит отсюда до старта на новом релизе; до
# flip любой сбой или сигнал поднимает его обратно на прежнем (recover_before_hub_flip).
PHASE="hub-stopping"
HUB_STOP_ISSUED=1
HUB_STOP_EPOCH="$(date -u +%s)"
log "stopping hub ${HUB_UNIT} before the dump (the only database client; it stays down until it starts on ${SHA} after the flip)"
run_write "stop hub for the dump" hub_locked 'systemctl stop "$1"' "${HUB_UNIT}" || cutover_hard "cannot stop the hub before the dump"
if is_rehearse; then
    log "rehearse: hub left running; the real run stops it here and starts it on ${SHA} after the flip"
else
    HUB_STOP_STATE="$(ssh_hub "systemctl show '${HUB_UNIT}' -p ActiveState --value" 2>/dev/null)" || HUB_STOP_STATE=""
    case "${HUB_STOP_STATE}" in
        inactive | failed) log "hub ${HUB_UNIT} is stopped (ActiveState=${HUB_STOP_STATE}): the database has no writer left for the dump" ;;
        *) cutover_hard "hub unit did not stop before the dump (ActiveState=${HUB_STOP_STATE:-unreadable})" ;;
    esac
fi
PHASE="hub-stopped"


# 4. Дамп при остановленных воркере и хабе и его полная проверка до flip хаба.
PHASE="dumping"
# Идентичность кластера и базы записывается рядом с дампом и печатается в команде отката.
DB_SYSID=""
DB_OID=""
if DB_IDENTITY="$(pg_identity)"; then
    DB_SYSID="${DB_IDENTITY% *}"
    DB_OID="${DB_IDENTITY#* }"
else
    cutover_hard "cannot read the cluster identity before the dump"
fi
# Кластер под дампом — тот, что сверен до остановок (закрепление, запись прежнего дампа или, у
# первого выпуска, прочитанный тогда же): иначе точкой восстановления стал бы снимок другой базы.
if [ -n "${DB_SYSID_CHECKED}" ] && [ "${DB_SYSID}" != "${DB_SYSID_CHECKED}" ]; then
    cutover_hard "the cluster at ${HUB_PG_SOCKET} now has system identifier ${DB_SYSID}, but ${DB_SYSID_CHECKED} was checked before the stops: no dump of another cluster"
fi
run_write "pg_dump" ssh_hub "install -d -m 0700 -o postgres '${HUB_BACKUP_DIR}' && runuser -u postgres -- pg_dump -Fc -Z zstd:3 -f '${HUB_BACKUP_DIR}/${RUN_DUMP}' -h '${HUB_PG_SOCKET}' '${HUB_PG_DB}'" \
    || cutover_hard "pg_dump failed"
run_write "dump identity" ssh_hub "printf 'system_identifier=%s\ndatabase_oid=%s\ndatabase=%s\nsocket=%s\n' '${DB_SYSID}' '${DB_OID}' '${HUB_PG_DB}' '${HUB_PG_SOCKET}' >'${HUB_BACKUP_DIR}/${RUN_DUMP}.identity'" \
    || cutover_hard "cannot record the cluster identity next to the dump"
# Проверка дампа ДО flip хаба: TOC читается и каждый блок данных распаковывается.
# Без проверенного дампа дальше только рестарт воркера (см. on_end, фазы до flip).
# Сам восстановитель живёт в lib.sh: в этом файле не должно быть исполняемых
# команд работы с базой — только напечатанная ручная процедура.
PHASE="dump-verifying"
DUMP_TO_CHECK="${RUN_DUMP}"
if is_rehearse; then
    # Репетиция проверяет чтением самый свежий существующий дамп: тот же разбор,
    # та же полная распаковка в /dev/null.
    DUMP_LIST="$(ssh_hub "ls -1t '${HUB_BACKUP_DIR}'" 2>/dev/null || true)"
    DUMP_TO_CHECK="$(printf '%s\n' "${DUMP_LIST}" | grep -E '^canterlot-pre-.*\.dump$' | sed -n 1p || true)"
fi
if [ -z "${DUMP_TO_CHECK}" ]; then
    log "rehearse: no existing dump to exercise the verification on"
elif verify_dump "${HUB_BACKUP_DIR}/${DUMP_TO_CHECK}"; then
    DUMP_BYTES="$(ssh_hub "stat -c %s '${HUB_BACKUP_DIR}/${DUMP_TO_CHECK}'" 2>/dev/null || echo 0)"
    case "${DUMP_BYTES}" in '' | *[!0-9]*) DUMP_BYTES=0 ;; esac
    # zstd:3 даёт дамп примерно на 13% меньше gzip (133 МБ против 153 МБ на проде),
    # поэтому порог снижен со 100 до 64 МБ; запас на рост базы остаётся.
    if [ "${DUMP_BYTES}" -lt "${DUMP_MIN_BYTES:-64000000}" ]; then
        cutover_hard "dump ${DUMP_TO_CHECK} is suspiciously small: ${DUMP_BYTES} bytes (DUMP_MIN_BYTES=${DUMP_MIN_BYTES:-64000000})"
    fi
    log "dump fully readable: ${DUMP_TO_CHECK} (${DUMP_BYTES} bytes, TOC lists _sqlx_migrations)"
else
    cutover_hard "dump verification failed for ${DUMP_TO_CHECK}"
fi
PHASE="backed-up"
DUMP_VERIFIED=1
if [ "${SKIP_VZDUMP}" = "1" ]; then
    log "restore points: pg_dump ${RUN_DUMP} (quiesced, verified); no vzdump (skipped: ${VZDUMP_SKIP_REASON})"
else
    log "restore points: vzdump notes pre-${SHA}-${RUN_TS} (taken before the worker stop), pg_dump ${RUN_DUMP} (quiesced, verified)"
fi

# 5. Хаб.
# Хаб: flip с абсолютным cd (урок: flip в /root), проверка ссылки, один рестарт.
RESTART_TS="$(ssh_hub "date -u '+%Y-%m-%d %H:%M:%S'")"
# Значение пришло с хоста и попадёт в команду journalctl: только формат даты.
[[ "${RESTART_TS}" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}\ [0-9]{2}:[0-9]{2}:[0-9]{2}$ ]] || cutover_hard "unexpected hub timestamp: '${RESTART_TS}'"
PHASE="hub-flipping"
HUB_FLIP_STARTED=1
HUB_LINK_AFTER="$(run_write "hub flip" hub_locked "${HUB_FLIP_FWD_SCRIPT}" "${HUB_BASE}" "${SHA}" "${HUB_CURRENT}" "${PREV_HUB_SHA}")"
# Отдельное чтение ссылки после flip: ровно releases/<sha> и абсолютная сверка.
HUB_LINK_NOW="$(ssh_hub "readlink '${HUB_CURRENT}'")" || cutover_hard "cannot read hub current after the flip"
[ "${HUB_LINK_NOW}" = "releases/${HUB_EXPECT}" ] || cutover_hard "hub current did not move to ${HUB_EXPECT} (now ${HUB_LINK_NOW}, flip printed ${HUB_LINK_AFTER:-nothing})"
[ "$(ssh_hub "readlink -m '${HUB_CURRENT}'")" = "${HUB_RELEASES}/${HUB_EXPECT}" ] \
    || cutover_hard "hub current resolves elsewhere"
HUB_FLIPPED=1
PHASE="hub-flipped"
PHASE="hub-restarting"
# Хаб стоит с шага 3б; restart, а не start: если юнит кто-то успел поднять, он всё равно выйдет
# на новый бинарь. Перерыв хаба считается от его остановки перед дампом.
HUB_START_ISSUED=1
run_write "hub restart" hub_locked 'systemctl restart "$1"' "${HUB_UNIT}" || cutover_hard "hub restart failed"
log "hub restarted once; waiting for readyz"
READYZ_OK=0
for _ in $(seq 1 "${READYZ_POLLS:-30}"); do
    READYZ_NOW="$(ssh_hub "curl -fsS -m 2 'http://${HUB_IP}:8080/readyz'" 2>/dev/null)" || READYZ_NOW=""
    if [ "${READYZ_NOW}" = '{"status":"ok"}' ]; then
        READYZ_OK=1
        break
    fi
    sleep 1
done
[ "${READYZ_OK}" = "1" ] || cutover_hard "hub readyz failed after restart"
HUB_INTERRUPTION=$(( $(date -u +%s) - HUB_STOP_EPOCH ))
if is_rehearse; then
    log "rehearse: readyz ok without a stop or a restart; no hub interruption (the real run keeps the hub down from the stop before the dump to readyz ok)"
    HUB_INTERRUPTION=0
else
    log "hub interruption: ${HUB_INTERRUPTION} s (stop before the dump -> readyz ok)"
fi
MIGR_MAX="$(hub_psql "select coalesce(max(version),0) from _sqlx_migrations where success")"
[ "${MIGR_MAX}" = "${MIGR_EXPECT}" ] || cutover_hard "migrations max ${MIGR_MAX}, expected ${MIGR_EXPECT}"
[ "$(hub_psql "select count(*) from _sqlx_migrations where not success")" = "0" ] || cutover_hard "failed migrations present"
if ! HUB_ERRLOG="$(ssh_hub "journalctl -u '${HUB_UNIT}' --since '${RESTART_TS}' --no-pager")"; then
    cutover_hard "cannot read hub journal after restart"
fi
MIGR_ERR="$(printf '%s\n' "${HUB_ERRLOG}" | grep -c migration_error || true)"
[ "${MIGR_ERR}" = "0" ] || cutover_hard "migration_error in hub journal"
case "${HUB_ERRLOG}" in
    *migrations_applied*) log "hub journal since the restart: migrations_applied present, 0 migration_error" ;;
    *) if is_rehearse; then
           log "rehearse: no hub restart, so no migrations_applied line since ${RESTART_TS} (expected)"
       else
           cutover_hard "hub journal since the restart has no migrations_applied line"
       fi ;;
esac
# PID и exe хаба: пустой или нулевой PID не превращается в /proc//exe (урок 1.19.0).
HUB_PID="$(ssh_hub "systemctl show '${HUB_UNIT}' -p MainPID --value" 2>/dev/null)" || HUB_PID=""
case "${HUB_PID}" in '' | 0 | *[!0-9]*) cutover_hard "hub has no MainPID after the restart (got '${HUB_PID}')" ;; esac
HUB_EXE="$(ssh_hub "readlink '/proc/${HUB_PID}/exe'" 2>/dev/null)" || HUB_EXE=""
[ -n "${HUB_EXE}" ] || cutover_hard "hub process ${HUB_PID} exe did not resolve"
[ "${HUB_EXE}" = "${HUB_RELEASES}/${HUB_EXPECT}/bin/canterlot-hub" ] \
    || cutover_hard "hub process not from release ${HUB_EXPECT}: ${HUB_EXE}"
HUB_NRESTARTS="$(ssh_hub "systemctl show '${HUB_UNIT}' -p NRestarts --value" 2>/dev/null)" || HUB_NRESTARTS=""
[ "${HUB_NRESTARTS}" = "0" ] || cutover_hard "hub NRestarts is '${HUB_NRESTARTS}', expected 0 after one manual restart"
PHASE="hub-verified"
log "hub on ${HUB_EXPECT}: readyz ok, migrations ${MIGR_MAX}, process ${HUB_PID} from the release, NRestarts=0"

# 6. Воркер.
# Воркер: ворота перед стартом жёсткие — новый воркер стартует только
# против живого, полностью смигрированного хаба (пара совместима по построению).
worker_start_gates() {
    [ "$(ssh_hub "curl -fsS -m 5 'http://${HUB_IP}:8080/readyz'" 2>/dev/null)" = '{"status":"ok"}' ] \
        || cutover_hard "hub readyz not ok before worker start"
    [ "$(hub_psql "select coalesce(max(version),0) from _sqlx_migrations where success")" = "${MIGR_EXPECT}" ] \
        || cutover_hard "hub migrations not at ${MIGR_EXPECT} before worker start"
    [ "$(hub_psql "select count(*) from _sqlx_migrations where not success")" = "0" ] \
        || cutover_hard "failed hub migrations before worker start"
}
worker_start_gates
PHASE="worker-flipping"
run_write "worker flip" worker_locked "${WORKER_FLIP_FWD_SCRIPT}" \
    "${WORKER_BASE}" "${SHA}" "${PREV_WORKER_SHA}" || cutover_hard "worker current did not move"
link_points_to "${WORKER_CURRENT}" "${WORKER_BASE}" "releases/${WORKER_EXPECT}" \
    || cutover_hard "worker current did not move"
PHASE="worker-starting"
run_write "worker start" worker_locked 'systemctl --user start "$1"' "${WORKER_UNIT}" || cutover_hard "worker start failed"
# Процесс воркера: защищённое ожидание MainPID и читаемого exe (урок 1.18.1:
# пустой MainPID, MainPID=0 и ENOENT на переходе exec роняли set -e молча).
if ! wait_worker_exe "${START_WAIT_POLLS:-60}"; then
    cutover_hard "worker did not get a MainPID with a readable exe after start (last MainPID '${WAIT_PID:-none}')"
fi
case "${WAIT_EXE}" in
    "${WORKER_RELEASES}/${WORKER_EXPECT}/"*) log "worker process ${WAIT_PID} from release ${WORKER_EXPECT}" ;;
    *) cutover_hard "worker process not from ${WORKER_EXPECT}: ${WAIT_EXE}" ;;
esac
if is_rehearse; then
    # То же ожидание против настоящего юнита, с подмешанными состояниями старта.
    rehearse_start_wait_scenarios
fi
# Ждём именно state="live" из журнала юнита, как это делает дежурный лог.
# Голое state="live" (метка времени — префикс journald), без time="…" после него.
# В репетиции окно — с момента, когда живой юнит последний раз стал активным.
if is_rehearse; then
    LIVE_SINCE_TS="$(systemctl --user show "${WORKER_UNIT}" -p ActiveEnterTimestamp --value 2>/dev/null)" || LIVE_SINCE_TS=""
    LIVE_SINCE_EPOCH="$(date -u -d "${LIVE_SINCE_TS}" +%s 2>/dev/null)" || LIVE_SINCE_EPOCH="${WORKER_STOP_EPOCH}"
else
    LIVE_SINCE_EPOCH="${WORKER_STOP_EPOCH}"
fi
if ! LAST_STATE="$(live_from_journal "@$((LIVE_SINCE_EPOCH - 1))" "${WORKER_LIVE_WAIT:-90}")"; then
    cutover_hard "worker did not reach state=\"live\" after start (last state: ${LAST_STATE:-none})"
fi
WORKER_LIVE_EPOCH="$(date -u +%s)"
WORKER_DOWNTIME=$((WORKER_LIVE_EPOCH - WORKER_STOP_EPOCH))
if is_rehearse; then
    log "rehearse: worker journal parse found state=\"live\" of the running unit (since $(date -u -d "@${LIVE_SINCE_EPOCH}" '+%H:%M:%S') UTC)"
    log "rehearse: no down time (nothing stopped or restarted)"
else
    log "worker state=\"live\" after start; measured down time: ${WORKER_DOWNTIME} s (stop ${WORKER_STOP_ISO} UTC)"
    if [ "${WORKER_DOWNTIME}" -gt 180 ]; then
        soft "worker down time ${WORKER_DOWNTIME} s exceeds the 3-minute outage grace; machine_outages will gain a row"
    fi
    log "downtime: worker ${WORKER_DOWNTIME} s (stop -> state=live), hub ${HUB_INTERRUPTION} s (stop before the dump -> readyz ok)"
fi
systemctl --user is-active --quiet "${WORKER_UNIT}" || cutover_hard "worker not active after start"
WORKER_NRESTARTS="$(systemctl --user show "${WORKER_UNIT}" -p NRestarts --value 2>/dev/null)" || WORKER_NRESTARTS=""
[ "${WORKER_NRESTARTS}" = "0" ] || cutover_hard "worker NRestarts is '${WORKER_NRESTARTS}', expected 0"
PHASE="worker-started"
# Записанные процессы сессий живы с теми же тиками; новые дети допустимы.
snapshot_drift "${STATE_FILE}" "after worker start" \
    || cutover_hard "a recorded session process disappeared or changed its start tick after the worker start"
WORKER_PROVEN=1
log "recorded session PIDs and ticks unchanged after worker start (new transient children allowed)"

# 7. PWA — после доказанно живого воркера: он не ждёт flip билда и recreate Caddy.
# Всё мягкое (урок: PWA никогда не откатывает хаб и не трогает воркер). Ловушка
# остаётся взведённой: мягкие ошибки вызывают только soft(), а не выход.
PHASE="pwa"
log "PWA step (all failures soft)"
PWA_FAIL=""
WEB_SHA_EFF="${WEB_EXPECT}"
DIST_CSP=""
CSP_EXPECT=""
pwa_read_gates || PWA_FAIL="pwa pre-gates imperfect"
if [ -z "${PWA_FAIL}" ]; then
    # Читаем csp.txt с явным статусом: printf с упавшим cat иначе записал бы
    # CANTERLOT_CSP="" и объявил это успехом.
    if ! DIST_CSP="$(cat "${DIST}/csp.txt" 2>/dev/null)" || [ -z "${DIST_CSP}" ]; then
        PWA_FAIL="dist csp.txt is missing or empty: ${DIST}/csp.txt"
    fi
fi
if [ -z "${PWA_FAIL}" ]; then
    printf 'CANTERLOT_CSP="%s"\n' "${DIST_CSP}" | run_write_pipe "write canterlot.env.${SHA}" \
        recv_to "${WEB_SSH}" "cat > '${WEB_ENV}.${SHA}' && chmod 0600 '${WEB_ENV}.${SHA}'" \
        || PWA_FAIL="canterlot.env.${SHA} write failed"
fi
if [ -z "${PWA_FAIL}" ]; then
    # Чтение назад. В репетиции файла цели нет: читается живой env, его значение —
    # ожидаемый CSP контейнера.
    if is_rehearse; then ENV_READ_PATH="${WEB_ENV}"; else ENV_READ_PATH="${WEB_ENV}.${SHA}"; fi
    if ! ENV_WRITTEN="$(ssh_web "cat '${ENV_READ_PATH}'")"; then
        PWA_FAIL="cannot read back ${ENV_READ_PATH##*/}"
    else
        ENV_VALUE="$(printf '%s' "${ENV_WRITTEN}" | sed 's/^CANTERLOT_CSP="//; s/"$//')"
        if is_rehearse; then
            CSP_EXPECT="${ENV_VALUE}"
            log "rehearse: env read-back parsed the live ${WEB_ENV##*/} (${#ENV_VALUE} bytes)"
        elif [ "${ENV_VALUE}" != "${DIST_CSP}" ]; then
            PWA_FAIL="canterlot.env.${SHA} content differs"
        else
            CSP_EXPECT="${DIST_CSP}"
        fi
    fi
fi
WEB_FOREIGN=0
ENV_SWAPPED=0
WEB_FLIPPED_BY_US=0
if [ -z "${PWA_FAIL}" ]; then
    # Ожидаемый прежний релиз веба проверяется ДО замены живого env: чужое состояние не трогаем.
    WEB_NOW="$(ssh_web "readlink '${WEB_BUILD_LINK}'" 2>/dev/null)" || WEB_NOW=""
    if [ "${WEB_NOW}" != "releases/${PREV_WEB_SHA}" ]; then
        WEB_FOREIGN=1
        PWA_FAIL="web link changed after approval (expected releases/${PREV_WEB_SHA}, found ${WEB_NOW:-unreadable}): nothing of the web was changed"
    fi
fi
if [ -z "${PWA_FAIL}" ]; then
    run_write "swap canterlot.env" ssh_web "cp '${WEB_ENV}.${SHA}' '${WEB_ENV}'" && ENV_SWAPPED=1 || PWA_FAIL="canterlot.env swap failed"
fi
if [ -z "${PWA_FAIL}" ]; then
    ssh_web "test -d '${WEB_RELEASES}/${SHA}'" || PWA_FAIL="web staged dir missing before build flip"
fi
CADDY_ID_BEFORE="$(ssh_web "docker inspect -f '{{.Id}}' $(shq "${WEB_CONTAINER}")" 2>/dev/null)" || CADDY_ID_BEFORE=""
if [ -z "${PWA_FAIL}" ]; then
    run_write "web build flip" web_locked "${WEB_FLIP_FWD_SCRIPT}" \
        "${WEB_SITES_BASE}" "${SHA}" "${WEB_BUILD_LINK}" "${PREV_WEB_SHA}" >/dev/null || true
    # Вывод flip отброшен, успех решает отдельное чтение ссылки. Оборванное чтение — не «flip не
    # было»: flip мог пройти. Тогда ссылка перечитывается под замком хоста (дождётся ещё идущего
    # flip), как для хаба в on_end; не прочиталась и так — состояние неизвестно, и откат ниже
    # возвращает прежний билд, если ссылка указывает на наш релиз.
    if ! WEB_LINK_AFTER="$(ssh_web "readlink '${WEB_BUILD_LINK}'" 2>/dev/null)"; then
        if WEB_LINK_AFTER="$(web_locked 'readlink "$1"' "${WEB_BUILD_LINK}" 2>/dev/null)"; then # lint: read-only (lock-wait readback)
            log "the web build link could not be read after the flip; re-read under the host lock: ${WEB_LINK_AFTER}"
        else
            WEB_LINK_AFTER="UNKNOWN"
        fi
    fi
    case "${WEB_LINK_AFTER}" in
        "releases/${WEB_EXPECT}") WEB_FLIPPED_BY_US=1 ;;
        UNKNOWN)
            WEB_FLIPPED_BY_US="unknown"
            PWA_FAIL="web build link unreadable after the flip (the flip may have happened)" ;;
        *) PWA_FAIL="web build flip failed" ;;
    esac
fi
if [ -z "${PWA_FAIL}" ]; then
    run_write "caddy recreate" web_locked 'cd "$1" && docker compose up -d "$2"' "${WEB_COMPOSE_DIR}" "${WEB_CONTAINER}" \
        || PWA_FAIL="caddy recreate failed"
fi
if [ -z "${PWA_FAIL}" ]; then
    CADDY_ID_AFTER="$(ssh_web "docker inspect -f '{{.Id}}' $(shq "${WEB_CONTAINER}")" 2>/dev/null)" || CADDY_ID_AFTER=""
    if [ -n "${CADDY_ID_BEFORE}" ] && [ "${CADDY_ID_BEFORE}" != "${CADDY_ID_AFTER}" ]; then
        log "caddy recreated once: ${CADDY_ID_BEFORE:0:12} -> ${CADDY_ID_AFTER:0:12}"
    else
        log "caddy container id unchanged (${CADDY_ID_AFTER:0:12})$(is_rehearse && printf ' (rehearse: no recreate)')"
    fi
    GOT_VERSION="$(container_pwa_sha)" || GOT_VERSION=""
    if ! sha_match "${GOT_VERSION:-}" "${WEB_EXPECT}"; then
        PWA_FAIL="pwa-version: container version.json (${GOT_VERSION:-unreadable}) is not ${WEB_EXPECT}"
    fi
fi
if [ -z "${PWA_FAIL}" ]; then
    if ! GOT_CSP="$(ssh_web "docker exec caddy printenv CANTERLOT_CSP")"; then
        PWA_FAIL="cannot read container CSP"
    elif [ "${GOT_CSP}" != "${CSP_EXPECT}" ]; then
        PWA_FAIL="container CSP differs from $(is_rehearse && printf 'the live env' || printf 'dist')"
    fi
fi
if [ -n "${PWA_FAIL}" ]; then
    soft "PWA failure (soft, hub is not rolled back): ${PWA_FAIL}; restoring previous build ${PREV_WEB_SHA} (only what this run changed)"
    if [ "${WEB_FOREIGN}" = "1" ]; then
        WEB_SHA_EFF="$(deployed_sha web 2>/dev/null)" || WEB_SHA_EFF="${PREV_WEB_SHA}"
        log "the web state belongs to someone else: no flip back, no env restore, no recreate"
    else
        WEB_SHA_EFF="${PREV_WEB_SHA}"
        # Возврат не подтверждён (flip назад упал, после нечитаемого flip ссылка ведёт на третий
        # релиз или не читается): прежний env поверх неизвестного билда и пересоздание Caddy сломали
        # бы чужое состояние. Тогда ни env, ни recreate, а в результат идёт фактическая ссылка.
        WEB_RETURN_UNPROVEN=0
        if [ "${WEB_FLIPPED_BY_US}" = "1" ]; then
            if run_write "web build flip back" web_locked 'cd "$1" && ln -s "releases/$2" build.new && mv -T build.new build' "${WEB_SITES_BASE}" "${PREV_WEB_SHA}"; then
                log "PWA build flipped back to ${PREV_WEB_SHA}"
            else
                WEB_RETURN_UNPROVEN=1
                WEB_SHA_EFF="$(deployed_sha web 2>/dev/null)" || WEB_SHA_EFF="unknown"
                soft "PWA flip-back failed (build link now ${WEB_SHA_EFF}): env and Caddy left as they are, needs the owner"
            fi
        elif [ "${WEB_FLIPPED_BY_US}" = "unknown" ]; then
            # Ссылку после flip прочитать не удалось. Под замком хоста: указывает на наш релиз —
            # возвращаем прежний; уже прежний — flip не состоялся; иное — чужое, не трогаем.
            WEB_BACK="$(run_write "web build flip back (link was unreadable)" web_locked \
                'cd "$1" && if [ "$(readlink build)" = "releases/$3" ]; then ln -s "releases/$2" build.new && mv -T build.new build; fi && readlink build' \
                "${WEB_SITES_BASE}" "${PREV_WEB_SHA}" "${SHA}")" || WEB_BACK=""
            if [ "${WEB_BACK}" = "releases/${PREV_WEB_SHA}" ] || is_rehearse; then
                log "PWA build is on ${PREV_WEB_SHA} (flipped back if the unreadable flip had happened)"
            else
                WEB_RETURN_UNPROVEN=1
                WEB_SHA_EFF="${WEB_BACK##*/}"
                [ -n "${WEB_SHA_EFF}" ] || WEB_SHA_EFF="unknown"
                soft "PWA build link is ${WEB_BACK:-unreadable} after an unreadable flip (not ours, not ${PREV_WEB_SHA}): env and Caddy left as they are, needs the owner"
            fi
        else
            log "the web build was not flipped by this run: no flip back"
        fi
        if [ "${WEB_RETURN_UNPROVEN}" = "1" ]; then
            log "the PWA return is not confirmed: no env restore and no Caddy recreate (web build ${WEB_SHA_EFF})"
        elif [ "${ENV_SWAPPED}" = "1" ] && ssh_web "test -f '${WEB_ENV}.${PREV_WEB_SHA}'"; then
            run_write "restore env + caddy recreate" web_locked 'cp "$1" "$2" && cd "$3" && docker compose up -d "$4"' \
                "${WEB_ENV}.${PREV_WEB_SHA}" "${WEB_ENV}" "${WEB_COMPOSE_DIR}" "${WEB_CONTAINER}" \
                || soft "PWA env restore failed"
        elif [ "${WEB_FLIPPED_BY_US}" != "0" ]; then
            run_write "caddy recreate after flip-back" web_locked 'cd "$1" && docker compose up -d "$2"' "${WEB_COMPOSE_DIR}" "${WEB_CONTAINER}" \
                || soft "PWA recreate after flip-back failed"
        fi
    fi
else
    log "PWA on ${WEB_EXPECT}: build flipped, one Caddy recreate, version.json and CSP ok"
fi
PHASE="pwa-done"

# Диктовка: служба живёт из current хаба, поэтому после flip её перезапускают.
# Шаг стоит после доказанного старта воркера, чтобы ожидание рестарта и health не
# удлиняло простой. Всё мягкое: speech_sync не выходит и не трогает soft().
PHASE="speech"
speech_sync "${SHA}"

# Старые чанки PWA: после старта воркера и ДО любой чистки (открытые вкладки
# продолжают догружать свои чанки). Ошибки мягкие, как всё в PWA.
PHASE="merging-chunks"
merge_old_chunks() {
    local sources counts line bad=0
    if [ "${WEB_SHA_EFF}" != "${SHA}" ] && ! is_rehearse; then
        log "chunk merge skipped: PWA stayed on ${WEB_SHA_EFF}"
        return 0
    fi
    if ! sources="$(web_merge_sources "${SHA}")"; then
        soft "chunk merge: cannot list web releases"
        return 0
    fi
    if [ -z "${sources}" ]; then
        log "chunk merge: no older web release to merge"
        return 0
    fi
    log "chunk merge: copying _app/immutable of ${sources} into ${SHA} (no clobber)"
    # shellcheck disable=SC2086 # sources — список имён релизов через пробел
    run_write "merge old immutable chunks" web_locked "${WEB_MERGE_SCRIPT}" "${WEB_RELEASES}" "${SHA}" ${sources} \
        || { soft "chunk merge command failed"; return 0; }
    # shellcheck disable=SC2086
    if ! counts="$(web_merge_counts "${SHA}" ${sources})"; then
        soft "chunk merge: cannot count merged files"
        return 0
    fi
    while IFS= read -r line; do
        [ -n "${line}" ] || continue
        # shellcheck disable=SC2086
        set -- ${line}
        if is_rehearse; then
            log "rehearse: chunk merge from $1 would copy $3 of $2 files"
        elif [ "$3" = "0" ]; then
            log "chunk merge: every one of $2 immutable files of $1 is present in ${SHA}"
        else
            soft "chunk merge: $3 of $2 immutable files of $1 are missing in ${SHA}"
            bad=1
        fi
    done <<<"${counts}"
    if web_dist_files_intact "${SHA}"; then
        log "chunk merge: every dist web file of ${SHA} is byte-identical in the served release (sha256sum -c)"
    elif is_rehearse; then
        log "rehearse: dist web files of ${SHA} differ in the staged release (would be a soft failure after a real merge)"
        soft "dist web files of ${SHA} differ from the staged release"
    else
        soft "chunk merge: dist web files of ${SHA} changed in the served release"
        bad=1
    fi
    [ "${bad}" = "0" ] || log "chunk merge finished with problems (soft, see above)"
}
merge_old_chunks
PHASE="maintenance"
MAINT_LIVE_IDS="$(hub_psql "select id::text from executions where state='running' order by 1")"
maintenance_check "${MAINT_LIVE_IDS}" "${WEB_SHA_EFF}"

# Проверка под защитой ловушки: её провал — тоже STOP-and-report, не откат.
PHASE="verifying"
export DEPLOY_SOFT_KIND=verify
log "running verification (two reads)"
fail_mark
if is_rehearse; then
    # Репетиция проверяет живое состояние (развёрнутые релизы) тем же verify.sh;
    # его единственная запись (loopback-проба) печатается через run_write.
    run_child "${SCRIPT_DIR}/verify.sh" --dist "${DIST_BASE:-${REPO_ROOT}/dist}" --state "${STATE_FILE}" \
        || die_after "verification failed against the live state: see the HARD-FAIL lines above"
else
    run_child "${SCRIPT_DIR}/verify.sh" "${SHA}" --dist "${DIST_BASE:-${REPO_ROOT}/dist}" --state "${STATE_FILE}" --web-sha "${WEB_SHA_EFF}" \
        || die_after "verification failed for ${SHA}: see the HARD-FAIL lines above"
fi
# База GeoIP для мест входа: после проверки, ошибки мягкие (место входа просто пусто).
PHASE="geoip"
geoip_refresh "${HUB_RELEASES}/${SHA}/bin/canterlot-hub"
# Чистка — после проверки и под своими /proc-guard'ами; цель и предыдущие релизы
# передаются как --keep и не могут быть удалены даже если выпали из трёх свежих.
# В репетиции retain.sh печатает план без --apply (ничего не удаляет).
PHASE="retention"
export DEPLOY_SOFT_KIND=retention
RETAIN_ARGS=(--dist "${DIST_BASE:-${REPO_ROOT}/dist}" --keep "${SHA}" --keep "${PREV_HUB_SHA}" --keep "${PREV_WEB_SHA}" --keep "${PREV_WORKER_SHA}")
if is_rehearse; then
    "${SCRIPT_DIR}/retain.sh" "${RETAIN_ARGS[@]}" || soft "retention plan failed"
elif ! "${SCRIPT_DIR}/retain.sh" --apply "${RETAIN_ARGS[@]}"; then
    soft "retention failed; artifacts stay, rerun retain.sh --apply after review"
fi
release_reservations
# Ловушка прогона остаётся взведённой и в итоговом отчёте: сигнал в нём — тот же
# STOP по фактам (репетиция — fail), а не чистый done. Сигналы глушатся только на
# последнем шаге: токен (у репетиции), запись результата и выход — одно целое.
finish_run() {
    trap '' INT TERM HUP
    DONE=1
    FINAL_RC="$2"
    write_result "$1" "$2"
    exit "$2"
}
if is_rehearse; then
    WRITES_PRINTED="$(wc -l <"${REHEARSE_COUNT_FILE}" 2>/dev/null || echo '?')"
    rm -f "${REHEARSE_COUNT_FILE}"  # lint: local-temp
    plan_text "${SHA}" "${DIST}" "${BASE_HUB}" "${BASE_WEB}" "${BASE_WORKER}" "${PLAN_VZ}" | sed 's/^/   | /'
    log "rehearse: speech: ${SPEECH_SUMMARY}; speech soft issues ${SPEECH_ISSUES} (never block the token)"
    SOFT_NOW="$(soft_total)"
    if [ "${HARD_FAILURES}" != "0" ] || [ "${SOFT_NOW}" != "0" ]; then
        log "rehearsal FAIL: ${HARD_FAILURES} hard, ${SOFT_NOW} soft failures (with child scripts); ${WRITES_PRINTED} writes printed, none executed; no confirm token"
        finish_run fail 1
    fi
    owner_checklist
    trap '' INT TERM HUP
    print_token
    log "rehearsal PASS: the whole write path ran against the live system; ${WRITES_PRINTED} writes printed as WOULD-WRITE, none executed"
    finish_run pass 0
fi
SOFT_NOW="$(soft_total)"
log "cutover done: hub=${SHA}, worker=${SHA}, web=${WEB_SHA_EFF}, down ${WORKER_DOWNTIME}s (worker stop -> live), hub interruption ${HUB_INTERRUPTION}s, soft failures ${SOFT_NOW}, speech: ${SPEECH_SUMMARY} (speech soft issues ${SPEECH_ISSUES})"
owner_checklist
if [ "${SKIP_VZDUMP}" = "1" ]; then
    FINAL_VZ_NOTE=". No vzdump was taken (skipped: ${VZDUMP_SKIP_REASON})."
    FINAL_VZ_STEP="no vzdump (skipped) ->"
else
    FINAL_VZ_NOTE=", vzdump ${VZ_ARCHIVE:-archive} notes pre-${SHA}-${RUN_TS} (earlier, taken while the worker ran)."
    FINAL_VZ_STEP="vzdump ${VZ_ARCHIVE:-<archive>} ->"
fi
# Закрытый канал лога (EPIPE) не превращает выкаченный релиз в провал: шаблон — только справка.
cat <<EOF || true
update note: the worker has connected to the new hub: forward-only. Its journals may already be past this run's
dump, and an older hub stops on VersionMissing.
PWA alone: restore the previous web build: build to releases/${PREV_WEB_SHA}, ${WEB_ENV}.${PREV_WEB_SHA}, one recreate.
hub flip back, DB restore or worker downgrade: reviewed recovery, causes state_divergence; never an ordinary step.
  If the owner decides on it after review: a hub without own sign-in (1.29 and older) needs the Caddy auth block
  first, [auth] and [http.ws].session_check_interval out of hub.toml and pending sign-in pushes cancelled; a hub
  below the dictation release needs [dictation] out of hub.toml, then ${SPEECH_UNIT} restarted, or stopped and
  disabled when that release has no bin/canterlot-speech (rollback-db.sh does it); a worker below this release
  needs [execution].delegate_mcp_servers out of worker.toml and never goes below a live supervisor release.
restore points (reviewed recovery only): ${RUN_DUMP} in ${HUB_BACKUP_DIR} (quiesced, verified)${FINAL_VZ_NOTE}

=== section template (paste into .superpowers/deploy/pilot-deploy-log.md; the script does not commit) ===
## Update to X.Y.Z (\`${SHA}\`), <N> live executions, DD.MM, HH:MM-HH:MM UTC

Release: \`${SHA}\` (\`<full sha>\`, tag \`vX.Y.Z\`), built by \`scripts/build-release.sh\`; dist \`${DIST}\`. Procedure: \`scripts/deploy/cutover.sh\` (rehearsal/dry-run token, then --execute).

**Result: hub, PWA and worker on \`${SHA}\` (web ${WEB_SHA_EFF}), migrations ${MIGR_MAX} (0 failed), worker \`live\` after ${WORKER_DOWNTIME} s down (stop ${WORKER_STOP_ISO} UTC), hub interruption ${HUB_INTERRUPTION} s; recorded session PIDs/ticks intact; no automatic DB restore; capabilities and harnesses as declared by the release EXPECT; CSP equal, precompressed encodings observed, old chunks merged, maintenance clean, soft failures ${SOFT_NOW}; speech: ${SPEECH_SUMMARY}.**
### Steps
1. Dist: \`sha256sum -c\` OK; \`RELEASE source=\`; EXPECT; versions; glibc; openapi.
2. Rehearsal and/or dry-run: plan ${PLAN_HASH}, token issued <time>, logs <paths>.
3. Cutover: ${FINAL_VZ_STEP} gates + inventory again -> worker stop -> hub stop -> pg_dump ${RUN_DUMP} + full read -> hub flip/start (hub down ${HUB_INTERRUPTION} s) -> worker flip/start/live (down ${WORKER_DOWNTIME} s) -> PWA flip + one recreate.
4. Chunk merge, maintenance, verification (two reads), retention: <paste the log lines>.
### Deviations
- <none or describe>
### Left for the owner
- Authenticated checks (checklist above); <other>
EOF
# Как finish_run, но без вызова-выхода в конце файла: выход — по EXIT-ловушке (DONE=1).
trap '' INT TERM HUP
DONE=1
FINAL_RC=0
write_result "done" 0
