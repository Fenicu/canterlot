#!/usr/bin/env bash
# Выпуск релиза одной командой после гейта (docs/deploy/pilot.md §11.7).
#
#   scripts/release.sh prepare X.Y.Z
#       бамп версии во всех местах (Cargo.toml, web/package.json, docs/api/openapi.json,
#       бейдж и «Текущая версия» в README.md, cargo update -w --offline), проверка
#       scripts/check-version.sh, коммит «Выпустить версию X.Y.Z». Запись X.Y.Z в
#       CHANGES.rst пишется заранее руками; из грязного дерева допускается только
#       изменённый CHANGES.rst, он входит в коммит. Ничего не пушит.
#   scripts/release.sh ship X.Y.Z [--continue] [--full]
#       тег, push main + тег одной атомарной операцией, сборка, проверка dist, образы
#       compose-установки (сборка, проверка слоёв, сквозная проверка стенда, push в реестр
#       проекта и копия в ghcr.io, compose-файлы по digest в файлы выпуска), stage, репетиция, боевой прогон по её
#       токену, check-proxy без входа, публикация, перевод latest у образов, раздел
#       журнала выката. Путь выбирается автоматически (scripts/deploy/fastpath.sh,
#       по git diff между развёрнутым и целевым релизом): без новых миграций и без правок
#       обвязки выката репетиции нет (боевой прогон cutover.sh --fast сам пересчитывает
#       условия), без новых миграций нет и vzdump (pg_dump с проверкой чтения остаётся);
#       любая неясность — полный путь. --full — всегда полный путь. Путь и причины — одной
#       строкой в логе, в файле итога (path, path_reasons, rehearsal_skipped, vzdump_skipped)
#       и в разделе журнала. Можно запускать отсоединённо: ход — в
#       .superpowers/deploy/release-X.Y.Z.log, фазы — в release-X.Y.Z.state, итог
#       каждой попытки — в release-X.Y.Z.attempt-N.result, release-X.Y.Z.result —
#       ссылка на последнюю (формат — pilot.md §11.7). Повторный запуск без
#       --continue только печатает сохранённое состояние; --continue продолжает с
#       первой незавершённой фазы. Боевой прогон не повторяется, кроме доказанного
#       отказа на воротах чтения до любой записи: его --continue повторяет свежей
#       репетицией и тем же путём, не больше двух раз за выпуск.
#       Образы canterlot-{hub,web,worker,speech,updater}:X.Y.Z отправляются по id, прошедшим
#       проверки, сначала в git.fenicu.com/fenicu, затем те же манифесты копируются в
#       ghcr.io/fenicu: digest в обоих один. --continue сверяет digest в обоих реестрах с
#       записанным и при расхождении отказывает. Вход — токеном Forgejo из
#       FORGEJO_TOKEN_FILE (нужны write:repository и write:package; в git.fenicu.com пишет
#       только docker: загрузки regctl реестр не принимает) и токеном gh владельца
#       (write:packages) во временный конфиг, который удаляется после фазы.
#
#   scripts/release.sh prebuild X.Y.Z [--continue]
#   scripts/release.sh validate X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
#   scripts/release.sh stage X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
#   scripts/release.sh activate X.Y.Z [--continue [--prepared-here]]
#       раздельная подготовка только для принятого хоста установщика (docs/deploy/pilot.md,
#       «Раздельная подготовка»). prebuild собирает кандидата без тега и публикации и
#       закрепляет доказательства; validate проверяет отчёт Compose; stage ставит
#       подписанный тег, пушит main/тег, versioned-образы и 12 файлов staging, но не
#       переключает установку; activate по слову владельца открывает окно и выполняет
#       существующие hub/worker/proxy/publish/promote. Состояние format=2 mode=split
#       несовместимо с ship и наоборот.
#
# Коды выхода: 0 — выпуск опубликован (у раздельных команд — стадия завершена:
# awaiting_compose/prepared/done, поле published отдельно); 1 — остановка (причина в файле итога);
# 2 — отказ предусловий или аргументов; 3 — уже идёт другой выпуск или есть
# сохранённое состояние (нужен --continue); 4 — не записался итог, журнал или
# состояние (исход выпуска — в том, что записалось, и в логе; --continue допишет).
#
# Окружение: CANTERLOT_RELEASE_DIR (каталог логов, состояния и журнала, по умолчанию
# .superpowers/deploy), CANTERLOT_GATE_DIR (аттестации гейта, .superpowers/gate),
# CANTERLOT_DIST_ROOT (dist, .superpowers/deploy/dist), RELEASE_RETRY_DELAY (пауза
# перед повтором репетиции, 120 с), RELEASE_MIN_FREE_MB (свободное место, 10240 МБ),
# CANTERLOT_RELEASE_SECRET_DIR (где лежит временный вход в реестр, XDG_RUNTIME_DIR),
# CANTERLOT_GITHUB_REPO (откуда берётся прежний выпуск для проверки обновления),
# FORGEJO_TOKEN_FILE (файл токена Forgejo, ~/.config/forgejo/canterlot-release.token),
# CANTERLOT_FORGEJO_USER (имя для входа в реестр Forgejo, Fenicu).
# Секреты не печатаются и не передаются аргументами; конфиги и site.env не меняются.
# shellcheck disable=SC2016 # обратные кавычки в printf — разметка Markdown журнала
set -euo pipefail
export LC_ALL=C

driver=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
repo=$driver
# Исправленный драйвер можно вызвать извне для уже подписанного выпуска:
# сам чекаут, его HEAD, конфигурация, гейт и все файлы выпуска остаются прежними.
if [[ $# == 4 && $1 == activate && $3 == --continue && $4 == --prepared-here ]]; then
    repo=$PWD
    set -- "$1" "$2" "$3"
fi
cd "$repo"
# Хвост ловушек сигналов — общий с cutover.sh.
# shellcheck disable=SC1091 # путь к traps.sh задаётся рабочей копией
source "$repo/scripts/deploy/traps.sh"

usage() {
    cat >&2 <<'EOF'
Использование:
  scripts/release.sh prepare X.Y.Z
  scripts/release.sh ship X.Y.Z [--continue] [--full]
  scripts/release.sh prebuild X.Y.Z [--continue]
  scripts/release.sh validate X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
  scripts/release.sh stage X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
  scripts/release.sh activate X.Y.Z [--continue [--prepared-here]]
EOF
    exit 2
}

ts() { date -u +%Y-%m-%dT%H:%M:%SZ; }
log() { printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*"; }
one_line() { printf '%s' "$1" | tr '\n\r' '  '; }
# Значение ключа из файла ключ=значение (файл результата cutover, состояние).
kv() { [[ -f $1 ]] || return 0; sed -n "s/^$2=//p" "$1" | sed -n 1p; }

# Значения примера из deploy.conf, site.env.example и build-release.sh.
EXAMPLE_DENYLIST=(example.com 192.0.2. 198.51.100. 203.0.113.)
TRANSIENT_CODES=" session_starting vzdump_busy "
TOKEN_CODES=" token_expired token_plan_changed "
# Сколько раз --continue может повторить доказанный отказ боевого прогона на воротах
# чтения (до любой записи) за один выпуск.
READGATE_RETRY_LIMIT=2
# Образы compose-установки: <реестр>/canterlot-<имя>:X.Y.Z. Основной реестр — Forgejo проекта,
# зеркало — GHCR; манифесты и digest в них одни и те же. latest двигает только promote.
# В основной реестр пишет только docker push: на загрузки regctl он отвечает 416, поэтому
# regctl там лишь читает, а копирует только в зеркало.
REGISTRY=git.fenicu.com/fenicu
MIRROR_REGISTRY=ghcr.io/fenicu
# Тем же файлом пользуется publish-release.sh. Здесь он не читается в переменные и не печатается.
FORGEJO_TOKEN_PATH=${FORGEJO_TOKEN_FILE:-${HOME:-}/.config/forgejo/canterlot-release.token}
# У токена нет read:user, поэтому имя не спрашивается у API.
FORGEJO_USER=${CANTERLOT_FORGEJO_USER:-Fenicu}
FORGEJO_SCOPE_HINT="the token in FORGEJO_TOKEN_FILE needs the write:package scope besides write:repository"
IMAGE_NAMES=(hub web worker speech updater)
GITHUB_REPO=${CANTERLOT_GITHUB_REPO-Fenicu/canterlot}

head_version() {
    python3 -I -c 'import sys, tomllib
print(tomllib.load(open(sys.argv[1], "rb"))["workspace"]["package"]["version"])' "$repo/Cargo.toml"
}

# --- prepare -------------------------------------------------------------------

prepare() {
    local ver=$1 line path bad=() files
    [[ $ver =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || usage
    # Грязное дерево: допустим только изменённый (не новый, не удалённый) CHANGES.rst.
    while IFS= read -r line; do
        [[ -n $line ]] || continue
        path=${line:3}
        case "${line:0:2}" in
            ' M' | 'M ' | 'MM') [[ $path == CHANGES.rst ]] && continue ;;
        esac
        bad+=("$line")
    done < <(git status --porcelain --untracked-files=all)
    if ((${#bad[@]})); then
        printf 'prepare: the tree has changes besides CHANGES.rst:\n' >&2
        printf '  %s\n' "${bad[@]}" >&2
        exit 2
    fi
    if ! grep -qE "^${ver//./\\.} — " CHANGES.rst || ! grep -qx ".. _v${ver}:" CHANGES.rst; then
        printf 'prepare: CHANGES.rst has no entry for %s (".. _v%s:" and "%s — DD.MM.YYYY"): write it first\n' \
            "$ver" "$ver" "$ver" >&2
        exit 2
    fi
    local cur
    cur=$(head_version)
    [[ $cur != "$ver" ]] || { printf 'prepare: Cargo.toml is already at %s\n' "$ver" >&2; exit 2; }
    log "prepare $ver (was $cur)"
    python3 -I - "$repo" "$ver" <<'PY'
import json, re, sys
from pathlib import Path

root, ver = Path(sys.argv[1]), sys.argv[2]

def sub_once(path, pattern, repl, flags=0):
    text = path.read_text(encoding="utf-8")
    new, n = re.subn(pattern, repl, text, count=1, flags=flags)
    if n != 1:
        sys.exit(f"prepare: version spot not found in {path.relative_to(root)}: {pattern}")
    path.write_text(new, encoding="utf-8")

sub_once(root / "Cargo.toml",
         r'(^\[workspace\.package\][^\[]*?^version = ")[^"]*(")', rf"\g<1>{ver}\g<2>", re.M | re.S)
sub_once(root / "web/package.json", r'^(  "version": ")[^"]*(")', rf"\g<1>{ver}\g<2>", re.M)
sub_once(root / "docs/api/openapi.json", r'("info": \{.*?"version": ")[^"]*(")', rf"\g<1>{ver}\g<2>", re.S)
sub_once(root / "README.md",
         r"(img\.shields\.io/badge/(?:%D0%B2%D0%B5%D1%80%D1%81%D0%B8%D1%8F|версия)-)\d+\.\d+\.\d+(-)",
         rf"\g<1>{ver}\g<2>")
sub_once(root / "README.md", r"(Текущая версия — )\d+\.\d+\.\d+(\.)", rf"\g<1>{ver}\g<2>")
if json.loads((root / "docs/api/openapi.json").read_text(encoding="utf-8"))["info"]["version"] != ver:
    sys.exit("prepare: docs/api/openapi.json info.version did not change")
if json.loads((root / "web/package.json").read_text(encoding="utf-8"))["version"] != ver:
    sys.exit("prepare: web/package.json version did not change")
PY
    files=(Cargo.toml web/package.json docs/api/openapi.json README.md)
    [[ -f Cargo.lock ]] && files+=(Cargo.lock)
    if ! cargo update -w --offline || ! scripts/check-version.sh; then
        # Файлы были чистыми до бампа: возврат к HEAD теряет только сам бамп.
        git checkout -- "${files[@]}"
        printf 'prepare: cargo update or check-version failed; the bump was reverted, CHANGES.rst kept\n' >&2
        exit 1
    fi
    git add -- "${files[@]}" CHANGES.rst
    git commit -q -m "Выпустить версию $ver"
    log "committed $(git rev-parse --short=12 HEAD) «Выпустить версию $ver»; nothing pushed"
    log "next: scripts/gate.sh, then scripts/release.sh ship $ver"
}

# --- ship: файлы и состояние -----------------------------------------------------

# Фазы нативного выката; для принятого хоста установщика набор другой (см. set_phases).
NATIVE_PHASES=(tag push build dist images scan compose-check push-images stage-assets stage rehearsal execute proxy publish promote journal)
INSTALLER_PHASES=(tag push build dist images scan compose-check push-images stage-assets payload stage-installer hub-update worker-update proxy publish promote journal)
PHASES=("${NATIVE_PHASES[@]}")
BACKEND=""
VER=""
TAG=""
SHA=""
SHA12=""
CONTINUE=0
STATE=""
RESULT=""
ATTEMPT=""
ATTEMPT_RESULT=""
LOG=""
JOURNAL=""
STATE_DIR=""
DIST_ROOT=""
SITE_ORIGIN_EFF=""
CURRENT_PHASE="preconditions"
FINISHED=0
RUN_STARTED=0
TEE_PID=""
SIGNALED=""
STARTED_AT=""
# Итоги фаз этого запуска (и сохранённые в состоянии).
REHEARSAL_RESULT=""
REHEARSAL_LOG=""
REHEARSAL_RETRIED=no
REHEARSAL_CODES=""
TOKEN=""
FORCE_FULL=0
ROUTE_PATH=""
ROUTE_REHEARSAL=""
ROUTE_VZDUMP=""
ROUTE_REASONS=""
ROUTE_DECIDED=0
CUTOVER_RESULT=""
CUTOVER_LOG=""
CUTOVER_RC=""
PROXY_CHECK=not_run
PUBLISHED=no
# Временный вход в реестр этого запуска (registry_open) и адрес демона docker.
REGISTRY_DIR=""
DOCKER_ENDPOINT=""
# Конфиг docker без учётных данных фазы compose-check.
PULL_CONFIG=""
# Принятый хост установщика: каталог сеанса в состоянии выпуска и записи операций.
INSTALLER_SESSION=""
HUB_RECORD=""
WORKER_RECORD=""

set_phases() {
    if [[ ${BACKEND} == installer ]]; then
        PHASES=("${INSTALLER_PHASES[@]}")
    else
        PHASES=("${NATIVE_PHASES[@]}")
    fi
}
# Факты драйвера установщика: только объявленные ключи, без чужих строк.
installer_facts() {
    local file=$1 key value
    [[ -f $file ]] || return 0
    while IFS='=' read -r key value; do
        case "${key}" in
            backend | install_toml | ctl_path | ctl_target | ctl_sha256 | hub_previous | hub_previous_sha256 | \
                web_previous | worker_previous_link | worker_previous_sha256 | worker_previous | \
                payload_files | payload_manifest_sha256 | payload_outer_sha256 | payload_inventory_sha256 | \
                hub_bin_sha256 | worker_bin_sha256 | ctl_bin_sha256 | web_version | ops_count | ops_digest | \
                ops_installation_id | ops_last_id | ops_last_kind | ops_last_phase | ops_last_result | \
                ops_database_oid | ops_system_identifier | worker_ops_count | worker_ops_digest | \
                worker_connected | worker_version | worker_hub_version | worker_executions | snapshot | \
                stage_dir | staged | hub_record | hub_exit | hub_update_exit | worker_record | worker_exit | worker_update_exit | worker_current | \
                worker_exe_sha256 | hub_link | hub_exe_sha256 | hub_probe | merged_chunks | speech_socket)
                state_set "${key}" "${value}" ;;
        esac
    done <"$file"
}

state_get() { kv "$STATE" "$1"; }
# Запись ключа на месте (или в конец), атомарно через временный файл рядом.
state_set() {
    local key=$1 value tmp
    value=$(one_line "$2")
    tmp="$STATE.tmp.$$"
    if [[ -f $STATE ]] && grep -q "^$key=" "$STATE"; then
        awk -v k="$key" -v v="$value" 'index($0, k "=") == 1 { print k "=" v; next } { print }' "$STATE" >"$tmp" || return 1
    else
        { [[ -f $STATE ]] && cat "$STATE"; printf '%s=%s\n' "$key" "$value"; } >"$tmp" || return 1
    fi
    mv -f "$tmp" "$STATE" || return 1
}
# Несколько ключей одной атомарной записью (один временный файл, один mv): состояние либо
# прежнее, либо целиком новое. Аргументы — пары ключ значение.
state_set_many() {
    local tmp="$STATE.tmp.$$" args=("$@") i
    local -a pairs=()
    for ((i = 0; i + 1 < ${#args[@]}; i += 2)); do pairs+=("${args[i]}=$(one_line "${args[i + 1]}")"); done
    {
        if [[ -f $STATE ]]; then
            awk -v list="$(printf '%s\n' "${pairs[@]}")" 'BEGIN { n = split(list, p, "\n"); for (i = 1; i <= n; i++) { k = p[i]; sub(/=.*/, "", k); new[k] = p[i] } }
                { key = $0; sub(/=.*/, "", key); if (key in new) { if (!(key in done)) { print new[key]; done[key] = 1 } next } print }
                END { for (i = 1; i <= n; i++) { k = p[i]; sub(/=.*/, "", k); if (!(k in done)) { print p[i]; done[k] = 1 } } }' "$STATE"
        else
            printf '%s\n' "${pairs[@]}"
        fi
    } >"$tmp" || return 1
    mv -f "$tmp" "$STATE" || return 1
}
phase_status() { state_get "phase_$1" | awk '{print $1}'; }
phase_set() {
    state_set "phase_$1" "$2 $(ts)" || return 1
    log "phase $1: $2"
}

# Свободный счётчик для имён логов повторяемых фаз (rehearsal-X.Y.Z-N.log).
# Номер продолжается за самым большим уже лежащим файлом: после переноса state-файла
# в сторону новый ship не затирает cutover/rehearsal прошлой попытки.
next_seq() {
    local key=$1 prefix=$2 n have num
    n=$(state_get "$key")
    n=${n:-0}
    for have in "$STATE_DIR/$prefix-$VER-"*; do
        [[ -e $have ]] || continue
        have=${have##*/}
        have=${have#"$prefix-$VER-"}
        num=${have%%[!0-9]*}
        [[ -n $num ]] || continue
        ((10#$num > n)) && n=$((10#$num))
    done
    n=$((n + 1))
    state_set "$key" "$n"
    printf '%s' "$n"
}

# Файл результата cutover полный: format=1 в начале, известный статус и
# последний ключ log= на месте (обрезанный файл — как отсутствующий).
cutover_result_complete() {
    [[ -f $1 ]] || return 1
    [[ $(head -1 "$1") == format=1 ]] || return 1
    grep -q '^log=' "$1" || return 1
    case "$(kv "$1" status)" in
        pass | fail | done | stop_and_report | failed_before_flip | refused) return 0 ;;
    esac
    return 1
}

# Итог пишется в файл своей попытки (прошлые не перезаписываются), затем
# release-X.Y.Z.result атомарно переводится на него.
write_result() {
    local status=$1 code=$2 reason=$3 cr=${CUTOVER_RESULT} pending tmp link
    if [[ ${BACKEND:-native} == installer ]]; then
        pending="EXPECTED_LOGIN=<owner login> scripts/check-proxy.sh ${SITE_ORIGIN_EFF:-<origin>} --positive --installer (sign-in, orchestrator); owner checklist (authenticated checks)"
    else
        pending="check-proxy --positive (sign-in, orchestrator); owner checklist (authenticated checks)"
    fi
    if [[ ${BACKEND:-native} == installer && ${status} == installer_unknown ]]; then
        pending="INSTALLER UNKNOWN: the dispatched update has no reliable exit; reconcile against the operation records and the live stack by hand, then continue; $pending"
    fi
    if [[ -n $cr && -f $cr && $(kv "$cr" speech_soft_failures) =~ ^[1-9] ]]; then
        pending+="; speech soft failures $(kv "$cr" speech_soft_failures) (dictation, see SPEECH-SOFT in the cutover log)"
    fi
    if [[ -n $cr && -f $cr && $(kv "$cr" status) == stop_and_report ]]; then
        pending="STOP-AND-REPORT: paste the STOP block into the deploy log and call the owner; $pending"
    fi
    [[ -n $ATTEMPT_RESULT ]] || return 1
    tmp="$ATTEMPT_RESULT.tmp.$$"
    {
        printf '%s=%s\n' \
            format 1 \
            attempt "$ATTEMPT" \
            version "$VER" \
            tag "$TAG" \
            sha "$SHA" \
            backend "${BACKEND:-unknown}" \
            installer_hub_record "${HUB_RECORD:-$(state_get hub_record)}" \
            installer_worker_record "${WORKER_RECORD:-$(state_get worker_record)}" \
            installer_hub_exit "$(state_get hub_exit)" \
            installer_hub_update_exit "$(state_get hub_update_exit)" \
            installer_worker_exit "$(state_get worker_exit)" \
            installer_worker_update_exit "$(state_get worker_update_exit)" \
            installer_stage_dir "$(state_get stage_dir)" \
            installer_ops_digest "$(state_get ops_digest)" \
            installer_payload_manifest "$(state_get payload_manifest_sha256)" \
            status "$status" \
            exit_code "$code" \
            reason "$(one_line "$reason")" \
            phase "$CURRENT_PHASE" \
            continued "$([[ $CONTINUE == 1 ]] && echo yes || echo no)" \
            started_at "$STARTED_AT" \
            finished_at "$(ts)" \
            path "$ROUTE_PATH" \
            path_reasons "$(one_line "$ROUTE_REASONS")" \
            rehearsal_skipped "$([[ $ROUTE_REHEARSAL == skip ]] && echo yes || echo no)" \
            vzdump_skipped "$([[ $ROUTE_VZDUMP == skip ]] && echo yes || echo no)" \
            rehearsal_retried "$REHEARSAL_RETRIED" \
            rehearsal_fail_codes "$REHEARSAL_CODES" \
            cutover_status "$([[ -n $cr ]] && kv "$cr" status)" \
            soft_failures "$([[ -n $cr ]] && kv "$cr" soft_failures)" \
            soft_by_kind "$([[ -n $cr ]] && kv "$cr" soft_by_kind)" \
            speech_soft_failures "$([[ -n $cr ]] && kv "$cr" speech_soft_failures)" \
            worker_downtime_s "$([[ -n $cr ]] && kv "$cr" worker_downtime_s)" \
            hub_interruption_s "$([[ -n $cr ]] && kv "$cr" hub_interruption_s)" \
            dump "$([[ -n $cr ]] && kv "$cr" dump)" \
            vzdump_archive "$([[ -n $cr ]] && kv "$cr" vzdump_archive)" \
            stop_block "$([[ -n $cr ]] && kv "$cr" stop_block)" \
            proxy_check "$PROXY_CHECK" \
            published "$PUBLISHED" \
            pending "$pending" \
            log "$LOG" \
            state "$([[ -f $STATE ]] && echo "$STATE")" \
            journal "$([[ -f $STATE ]] && echo "$JOURNAL")" \
            rehearsal_result "$REHEARSAL_RESULT" \
            rehearsal_log "$REHEARSAL_LOG" \
            cutover_result "$cr" \
            cutover_log "$CUTOVER_LOG"
    } >"$tmp" || return 1
    mv -f "$tmp" "$ATTEMPT_RESULT" || return 1
    link="$RESULT.tmp.$$"
    ln -sfn "${ATTEMPT_RESULT##*/}" "$link" || return 1
    mv -fT "$link" "$RESULT" || return 1
}

# Номер попытки: первый свободный release-X.Y.Z.attempt-N.result, созданный
# эксклюзивно (две одновременные попытки не получат один номер).
new_attempt() {
    local n=1
    while ! (set -C; : >"$STATE_DIR/release-$VER.attempt-$n.result") 2>/dev/null; do
        n=$((n + 1))
        ((n < 10000)) || return 1
    done
    ATTEMPT=$n
    ATTEMPT_RESULT="$STATE_DIR/release-$VER.attempt-$n.result"
}

# Короткая запись попытки, не дошедшей до старта (отказ, блокировка, сигнал).
journal_brief() {
    printf '\n### release.sh ship %s%s attempt %s: %s (exit %s), %s UTC\n\n%s. Result `%s`, log `%s`.\n' \
        "$VER" "$([[ $CONTINUE == 1 ]] && echo ' --continue')" "$ATTEMPT" "$1" "$2" "$(date -u '+%d.%m, %H:%M')" \
        "$(one_line "$3")" "$ATTEMPT_RESULT" "$LOG" >>"$JOURNAL"
}
# Итог такой попытки: свой файл итога и запись в журнале; сбой записи — код 4.
record_attempt() {
    local status=$1 code=$2 reason=$3 failed=""
    # Запись итога не прерывается: обработчик с exit оставил бы попытку без файла итога.
    trap '' INT TERM
    FINISHED=1
    set +e
    journal_brief "$status" "$code" "$reason" || failed+=" journal ($JOURNAL)"
    write_result "$status" "$code" "$reason${failed:+; REPORTING FAILED:$failed}" || failed+=" result (${ATTEMPT_RESULT:-$RESULT})"
    FINISH_CODE=$code
    if [[ -n $failed ]]; then
        log "REPORTING FAILED:$failed for attempt ${ATTEMPT:-?} ($status)"
        FINISH_CODE=4
    fi
}

# Раздел журнала выката: на каждом пути после старта (итог, фазы, логи, хвосты).
append_journal() {
    local status=$1 reason=$2 cr=${CUTOVER_RESULT} p st n
    {
        printf '\n## Update to %s (`%s`) by scripts/release.sh: %s, %s UTC\n\n' \
            "$VER" "$SHA12" "$status" "$(date -u '+%d.%m, %H:%M')"
        printf 'Release: `%s` (`%s`, tag `%s`); dist `%s`. Driver: `scripts/release.sh ship %s%s`, started %s.\n\n' \
            "$SHA12" "$SHA" "$TAG" "$DIST_ROOT/$SHA12" "$VER" "$([[ $CONTINUE == 1 ]] && echo ' --continue')" "$STARTED_AT"
        if [[ -n $ROUTE_PATH ]]; then
            printf 'Path: `%s` (rehearsal %s, vzdump %s): %s.\n\n' "$ROUTE_PATH" \
                "$([[ $ROUTE_REHEARSAL == skip ]] && echo skipped || echo run)" "$([[ $ROUTE_VZDUMP == skip ]] && echo skipped || echo run)" \
                "$(one_line "$ROUTE_REASONS")"
        fi
        printf '**Result: %s: %s.**\n\n### Phases\n' "$status" "$reason"
        for p in "${PHASES[@]}"; do
            st=$(state_get "phase_$p")
            printf -- '- %s: %s\n' "$p" "${st:-not started}"
        done
        if [[ ${BACKEND:-native} == installer ]]; then
            printf '\n### Installer\n'
            printf -- '- backend: installer; hub `%s` -> `%s`, record `%s` (exit %s); worker `%s` -> `%s`, record `%s` (exit %s)\n' \
                "$(state_get hub_previous)" "$VER" "$(state_get hub_record)" "$(state_get hub_exit)" \
                "$(state_get worker_previous)" "$VER" "$(state_get worker_record)" "$(state_get worker_exit)"
            printf -- '- payload: %s files, manifest `%s`, outer `%s`, inventory `%s`\n' \
                "$(state_get installed_payload_files)" "$(state_get payload_manifest_sha256)" \
                "$(state_get payload_outer_sha256)" "$(state_get payload_inventory_sha256)"
            printf -- '- staging `%s`; hub executable `%s`; worker executable `%s`; install CLI `%s`\n' \
                "$(state_get stage_dir)" "$(state_get hub_bin_sha256)" "$(state_get worker_bin_sha256)" "$(state_get ctl_bin_sha256)"
            printf -- '- PBS snapshot `%s`; hub probe `%s`; old chunks merged %s\n' \
                "$(state_get snapshot)" "$(state_get hub_probe)" "$(state_get merged_chunks)"
        fi
        if [[ -n $cr && -f $cr ]]; then
            printf '\n### Cutover\n'
            printf -- '- result `%s`: status %s, soft failures %s (%s), speech soft failures %s, worker down %s s, hub interruption %s s\n' \
                "$cr" "$(kv "$cr" status)" "$(kv "$cr" soft_failures)" "$(kv "$cr" soft_by_kind)" \
                "$(kv "$cr" speech_soft_failures)" "$(kv "$cr" worker_downtime_s)" "$(kv "$cr" hub_interruption_s)"
            # Точки восстановления — из записанных фактов, без пустых полей несуществующего vzdump.
            if [[ -n $(kv "$cr" dump) || $(kv "$cr" vzdump_done) == yes || $(kv "$cr" vzdump_skipped) == yes ]]; then
                printf -- '- restore points: %s; %s\n' \
                    "$([[ -n $(kv "$cr" dump) ]] && printf 'dump `%s` (verified)' "$(kv "$cr" dump)" || printf 'no verified dump')" \
                    "$(if [[ $(kv "$cr" vzdump_skipped) == yes ]]; then printf 'vzdump skipped (%s)' "$(kv "$cr" vzdump_skip_reason)"
                       elif [[ $(kv "$cr" vzdump_done) == yes ]]; then printf 'vzdump `%s` notes `%s`' "$(kv "$cr" vzdump_archive)" "$(kv "$cr" vzdump_notes)"
                       else printf 'no vzdump taken'; fi)"
            fi
            if [[ -n $(kv "$cr" stop_block) && $(kv "$cr" status) == stop_and_report ]]; then
                printf -- '- STOP block: `%s` (paste it here, call the owner)\n' "$(kv "$cr" stop_block)"
            elif [[ -n $(kv "$cr" stop_block) ]]; then
                printf -- '- recovery report before the hub flip: `%s` (paste it here)\n' "$(kv "$cr" stop_block)"
            fi
            [[ -z $(kv "$cr" recovery) ]] || printf -- '- recovery before the hub flip: %s\n' "$(kv "$cr" recovery)"
        fi
        if [[ -n $(state_get image_hub_digest) ]]; then
            printf '\n### Images\n'
            for p in "${IMAGE_NAMES[@]}"; do
                st=$(state_get "image_${p}_digest")
                [[ -z $st ]] || printf -- '- `%s@%s`\n' "$(image_repo "$p")" "$st"
                st=$(state_get "image_${p}_mirror_digest")
                [[ -z $st ]] || printf -- '- `%s@%s`\n' "$(image_repo "$p" "$MIRROR_REGISTRY")" "$st"
            done
        fi
        printf '\n### Logs\n'
        printf -- '- release: `%s`; state `%s`; result `%s`\n' "$LOG" "$STATE" "$RESULT"
        for p in build images scan compose-check push-images stage-assets payload stage-installer hub-update worker-update maintenance stage proxy publish promote; do
            st=$(state_get "log_$p")
            [[ -z $st ]] || printf -- '- %s: `%s`\n' "$p" "$st"
        done
        # Каждая репетиция и каждый боевой прогон этого выпуска: лог и файл результата.
        for ((n = 1; n <= $(state_get rehearsals || true) + 0; n++)); do
            printf -- '- rehearsal #%s: `%s`, result `%s`\n' "$n" "$STATE_DIR/rehearsal-$VER-$n.log" "$STATE_DIR/rehearsal-$VER-$n.result"
        done
        for ((n = 1; n <= $(state_get executes || true) + 0; n++)); do
            printf -- '- cutover #%s: `%s`, result `%s`\n' "$n" "$STATE_DIR/cutover-$VER-$n.log" "$STATE_DIR/cutover-$VER-$n.result"
        done
        printf '\n### Deviations\n'
        if [[ ${BACKEND:-native} == installer ]]; then
            printf -- '- the native stage, rehearsal, cutover, SQL checks and web activation are not used on an adopted host\n'
        fi
        if [[ $ROUTE_REHEARSAL == skip ]]; then
            printf -- '- the rehearsal was skipped (fast path): %s\n' "$(one_line "$ROUTE_REASONS")"
        elif [[ $ROUTE_VZDUMP == skip ]]; then
            printf -- '- the vzdump was skipped (no new migration); the quiesced pg_dump is the restore point\n'
        fi
        if [[ $REHEARSAL_RETRIED == yes ]]; then
            printf -- '- the rehearsal was repeated once after transient failure codes `%s`\n' "$(state_get retried_codes)"
        fi
        if [[ -n $cr && -f $cr && $(kv "$cr" soft_failures) =~ ^[1-9] ]]; then
            printf -- '- soft failures %s (%s): publication withheld, see SOFT-FAIL lines in the cutover log\n' \
                "$(kv "$cr" soft_failures)" "$(kv "$cr" soft_by_kind)"
        fi
        [[ $status == "done" || $status == stopped_before_publish ]] || printf -- '- stopped: %s\n' "$reason"
        printf '\n### Left for the owner\n'
        if [[ -n $cr && -f $cr && $(kv "$cr" status) == stop_and_report ]]; then
            printf -- '- STOP-AND-REPORT: do nothing beyond the printed block; call the owner (block `%s`)\n' "$(kv "$cr" stop_block)"
        fi
        if [[ ${BACKEND:-native} == installer ]]; then
            printf -- '- pending: `EXPECTED_LOGIN=<owner login> scripts/check-proxy.sh %s --positive --installer` (orchestrator; sends one sign-in push)\n' \
                "${SITE_ORIGIN_EFF:-<origin>}"
            printf -- '- uncertain installer outcome: %s\n' "$(state_get installer_hub_outcome)"
        else
            printf -- '- pending: `EXPECTED_LOGIN=<owner login> scripts/check-proxy.sh %s --positive` (orchestrator; sends one sign-in push)\n' \
                "${SITE_ORIGIN_EFF:-<origin>}"
        fi
        if [[ -n $cr && -f $cr && $(kv "$cr" status) == "done" ]]; then
            printf -- '- authenticated checks: the owner checklist at the end of `%s`\n' "$CUTOVER_LOG"
        fi
        if [[ -n $cr && -f $cr && $(kv "$cr" speech_soft_failures) =~ ^[1-9] ]]; then
            printf -- '- pending: speech soft failures %s (dictation never blocks the release; see SPEECH-SOFT in the cutover log)\n' \
                "$(kv "$cr" speech_soft_failures)"
        fi
    } >>"$JOURNAL"
}

print_owner_checklist() {
    if [[ -n $CUTOVER_LOG && -f $CUTOVER_LOG ]] && grep -q '=== owner checklist' "$CUTOVER_LOG"; then
        sed -n '/=== owner checklist/,/paste the result of each line/p' "$CUTOVER_LOG"
    elif [[ ${BACKEND:-native} == installer ]]; then
        printf '=== owner checklist ===\n  [ ] EXPECTED_LOGIN=<owner login> scripts/check-proxy.sh %s --positive --installer (orchestrator)\n' \
            "${SITE_ORIGIN_EFF:-<origin>}"
    else
        printf '=== owner checklist ===\n  [ ] EXPECTED_LOGIN=<owner login> scripts/check-proxy.sh %s --positive (orchestrator)\n' \
            "${SITE_ORIGIN_EFF:-<origin>}"
    fi
}

# Итог любого пути после старта: раздел журнала, состояние, файл итога, сводка.
# Каждая запись проверяется: сбой любой из них — итог reporting_failed и код 4
# (исход выпуска — в причине и в ключе published), фаза journal отмечается
# только после записанного раздела, так что --continue допишет только отчёт.
FINISH_CODE=""
finish() {
    finish_record "$@"
    exit "$FINISH_CODE"
}
finish_record() {
    local status=$1 code=$2 reason=$3 failed="" outcome=$1
    if [[ ${SPLIT:-0} == 1 ]]; then
        split_finish_record "$(split_map_status "$status")" "$code" "$reason"
        return 0
    fi
    # Как в record_attempt: раздел журнала, состояние и итог пишутся целиком.
    trap '' INT TERM
    FINISHED=1
    set +e
    if [[ -f $STATE ]]; then
        if append_journal "$status" "$reason"; then
            if [[ $status == "done" ]] && ! phase_set journal "done"; then failed+=" state ($STATE)"; fi
        else
            failed+=" journal ($JOURNAL)"
        fi
        state_set last_status "$status" || [[ $failed == *"state ("* ]] || failed+=" state ($STATE)"
    fi
    if [[ -n $failed ]]; then
        reason="release $outcome: $reason; REPORTING FAILED:$failed"
        status=reporting_failed
        code=4
    fi
    if ! write_result "$status" "$code" "$reason"; then
        failed+=" result ($RESULT)"
        code=4
    fi
    FINISH_CODE=$code
    if [[ $outcome == "done" || $outcome == stopped_before_publish || $outcome == publish_failed || $outcome == promote_failed ]]; then
        print_owner_checklist
    fi
    if [[ -n $CUTOVER_RESULT && $(kv "$CUTOVER_RESULT" stop_block) != "" ]]; then
        log "STOP block: $(kv "$CUTOVER_RESULT" stop_block)"
    fi
    if [[ -n $failed ]]; then
        log "release REPORTING FAILED:$failed; the release itself: $outcome (published: $PUBLISHED): $3; fix the destination, then scripts/release.sh ship $VER --continue redoes the reporting only"
    elif [[ $status == "done" ]]; then
        log "release PASS: $VER ($SHA12) deployed and published; result $RESULT"
    else
        log "release STOP ($status): $reason; result $RESULT"
    fi
}

# Обработчик EXIT получает перенаправления команды, на которой прервался: вернуть вывод в
# канал tee. Копии дескрипторов (remember_run_streams, как у cutover.sh) здесь не годятся: их
# наследует всё запущенное выпуском, и служба, оставленная боевым прогоном, держала бы канал —
# wait по tee не кончался бы. Поэтому канал открывается заново через /proc самого tee.
restore_log_streams() {
    [[ -n $TEE_PID && -w /proc/$TEE_PID/fd/0 ]] || return 0
    exec >"/proc/$TEE_PID/fd/0" 2>&1
}
# Закрыть все дескрипторы этой оболочки на канал tee, чтобы он дописал лог и кончился.
# Одних 1 и 2 мало: выход из ловушки внутри { …; } >файл оставляет у bash копию прежнего
# вывода, и wait по tee тогда не кончался.
close_log_pipe() {
    local pipe fd
    pipe=$(readlink "/proc/$TEE_PID/fd/0")
    exec 1>&- 2>&-
    for fd in "/proc/$$/fd/"*; do
        fd=${fd##*/}
        [[ $(readlink "/proc/$$/fd/$fd") != "$pipe" ]] || exec {fd}>&-
    done
}

# Любой выход ship: неожиданный после старта — итог error; затем дождаться,
# пока tee допишет лог.
on_exit() {
    local rc=$?
    trap '' INT TERM
    # tee может умереть не только от сигнала группы (например, от SIGKILL): без этого
    # первая же запись итога умерла бы от SIGPIPE. Детей с конвейерами здесь нет.
    trap '' PIPE
    restore_log_streams
    set +e
    if [[ ${SPLIT:-0} == 1 ]]; then split_on_exit "$rc"; fi
    registry_close
    [[ -z $PULL_CONFIG ]] || rm -rf -- "$PULL_CONFIG"
    [[ -z $WARM_PID || -z $SIGNALED ]] || log "warm-up of the spec_compat build cancelled by SIG$SIGNALED"
    warm_cancel
    # Остановка по сигналу — только выход самого обработчика (130 или 143): после отложенного
    # сигнала SIGNALED не пуст и у обычного сбоя.
    if [[ $FINISHED == 0 && $RUN_STARTED == 1 && -n $SIGNALED && ($rc == 130 || $rc == 143) ]]; then
        finish_record interrupted 1 "$(interrupted_reason)"
        rc=$FINISH_CODE
    elif [[ $FINISHED == 0 && $RUN_STARTED == 1 ]]; then
        finish_record error 1 "release.sh stopped unexpectedly (exit $rc) in phase $CURRENT_PHASE; see $LOG"
        rc=$FINISH_CODE
    elif [[ $FINISHED == 0 && -n $SIGNALED ]]; then
        record_attempt interrupted 1 "release.sh got SIG$SIGNALED before the run started; nothing ran"
        rc=$FINISH_CODE
    elif [[ $FINISHED == 0 && -n $ATTEMPT ]]; then
        record_attempt error 1 "release.sh stopped unexpectedly (exit $rc) before the run started; see $LOG"
        rc=$FINISH_CODE
    fi
    close_log_pipe
    [[ -z $TEE_PID ]] || wait "$TEE_PID" 2>/dev/null
    exit "$rc"
}

interrupted_reason() {
    printf 'release.sh got SIG%s in phase %s; see the state, resume with --continue' "$SIGNALED" "$CURRENT_PHASE"
}
# Остановка по отложенному сигналу (см. defer_signals) в первой безопасной точке.
stop_if_signaled() {
    [[ -z $SIGNALED ]] || finish interrupted 1 "$(interrupted_reason)"
}

# Обычные ловушки: записать имя сигнала и выйти (итог пишет on_exit). Пока идёт дочерняя
# команда, bash откладывает ловушку до её конца, так что она не бросается на полпути.
exit_on_signals() {
    trap 'SIGNALED=INT; exit 130'"${SIGNAL_TRAP_TAIL}" INT
    trap 'SIGNALED=TERM; exit 143'"${SIGNAL_TRAP_TAIL}" TERM
}
# Отложенный сигнал для участков, где после дочерней команды надо ещё записать её исход:
# ловушка только запоминает имя, а выпуск останавливает stop_if_signaled. До exit_on_signals
# здесь можно лишь внешние команды, подоболочки и присваивания без подстановок: вернувшийся
# внутри разбора $(...) обработчик роняет bash 5.2 на самой прерванной команде (traps.sh).
# Функции с подстановками вызываются в подоболочке — разбирает тогда она.
defer_signals() {
    trap 'SIGNALED=INT' INT
    trap 'SIGNALED=TERM' TERM
}

# Статус остановки по тому, что уже сделано: после боевого прогона прод на релизе
# (остановка — до публикации), после публикации не переведён только latest.
stop_status() {
    if [[ $(phase_status publish) == "done" ]]; then
        echo promote_failed
    elif [[ ${BACKEND:-native} == installer ]]; then
        if [[ $(phase_status hub-update) == "done" && $(phase_status worker-update) == "done" ]]; then
            echo stopped_before_publish
        else
            echo failed_before_cutover
        fi
    elif [[ $(phase_status execute) == "done" ]]; then
        echo stopped_before_publish
    else
        echo failed_before_cutover
    fi
}

# Тот же коммит, ветка main, чистое дерево — перед каждой фазой.
check_pin() {
    local head branch st
    st=$(stop_status)
    head=$(git rev-parse HEAD)
    [[ $head == "$SHA" ]] || finish "$st" 1 "HEAD moved from the pinned $SHA to $head"
    branch=$(git symbolic-ref -q --short HEAD || true)
    [[ $branch == main ]] || finish "$st" 1 "the checkout left branch main (now ${branch:-detached})"
    [[ -z $(git status --porcelain --untracked-files=normal) ]] || finish "$st" 1 "the tree became dirty"
}

# --- ship: предусловия ---------------------------------------------------------

refuse() {
    printf '[%s] REFUSED: %s\n' "$(date -u +%H:%M:%S)" "$*" >&2
    if [[ ${SPLIT:-0} == 1 ]]; then split_refuse "$*"; fi
    # Отказ — своя попытка: итог прошлой остановки и состояние фаз не трогаются.
    record_attempt refused 2 "$*"
    exit "$FINISH_CODE"
}

site_values() {
    # Действующие значения так, как их видят scripts/deploy и build-release.sh.
    bash -c 'source "$1/scripts/deploy/deploy.conf"
        printf "%s=%s\n" SITE_ORIGIN "${SITE_ORIGIN}" WSS_ORIGIN "${WSS_ORIGIN}" SITE_CODES "${SITE_CODES}" HUB_IP "${HUB_IP}" \
            CANTERLOT_SITE_ORIGIN "${CANTERLOT_SITE_ORIGIN:-https://hub.example.com}" \
            CANTERLOT_WSS_ORIGIN "${CANTERLOT_WSS_ORIGIN:-wss://hub.example.com}"' _ "$repo"
}

# Владелец выката решается по факту на хосте: есть install.toml — установщик.
# Отказ транспорта не считается отсутствием установщика: тогда нативный путь
# включился бы там, где его быть не должно.
detect_backend() {
    local out rc=0
    [[ -x $repo/scripts/deploy/installer.sh ]] || refuse "scripts/deploy/installer.sh is missing"
    out=$(cd "$repo" && bash scripts/deploy/installer.sh detect) || rc=$?
    if ((rc != 0)); then
        refuse "cannot determine the deployment backend on the hub (installer.sh detect exited $rc); an ssh failure is not evidence that the installer is absent"
    fi
    case "$out" in
        backend=installer*) BACKEND=installer ;;
        backend=native*) BACKEND=native ;;
        *) refuse "the deployment backend answer was not understood: $(one_line "$out")" ;;
    esac
    log "deployment backend: $BACKEND"
}

installer_ctl_sha256() {
    bash -c 'source "$1/scripts/deploy/deploy.conf"; printf "%s" "${INSTALLER_CTL_SHA256:-}"' _ "$repo"
}

# Обе схемы выпуска принимают только полный набор текущего коммита.
scroll_attested() {
    local expected
    expected=$(paste -sd, "$repo/scripts/gate/scroll-cases.txt") || return 1
    [[ -n "$expected" && "$(grep '^web_exit=' "$1")" == web_exit=0 &&
        "$(grep '^scroll_passed=' "$1")" == "scroll_passed=$expected" ]]
}

preconditions() {
    local branch head ver att key value bad=() deny dir free tool missing=() user gh_note="" pinned
    [[ $(git rev-parse --absolute-git-dir) == "$(cd "$(git rev-parse --git-common-dir)" && pwd)" ]] \
        || refuse "run from the main checkout, not from a linked worktree"
    branch=$(git symbolic-ref -q --short HEAD || true)
    [[ $branch == main ]] || refuse "the checkout is on ${branch:-a detached HEAD}, not on main"
    [[ -z $(git status --porcelain --untracked-files=normal) ]] || refuse "the tree is dirty (git status --porcelain is not empty)"
    head=$(git rev-parse HEAD)
    if [[ -n $SHA && $head != "$SHA" ]]; then
        refuse "HEAD $head is not the pinned release commit $SHA"
    fi
    ver=$(head_version) || refuse "cannot read [workspace.package] version from Cargo.toml"
    [[ $ver == "$VER" ]] || refuse "HEAD is version $ver, not $VER: run scripts/release.sh prepare $VER first"
    scripts/check-version.sh >/dev/null || refuse "scripts/check-version.sh failed"
    att="$GATE_DIR/$head.ok"
    [[ -s $att ]] || refuse "no gate attestation for HEAD $head ($att): run scripts/gate.sh"
    [[ $(kv "$att" sha) == "$head" ]] || refuse "the gate attestation $att was written for another commit"
    while IFS='=' read -r key value; do
        # Подменённые шаги гейта (CANTERLOT_GATE_STEP_*) помечают аттестацию test_seams=1:
        # такой прогон не проверял код, и принимать его нельзя ни при каких кодах шагов.
        if [[ $key == test_seams || $key == *_seam* ]]; then
            refuse "the gate attestation $att was produced with test seams ($key=$value): run a real gate without CANTERLOT_GATE_STEP_* overrides"
        fi
        if [[ $key == *_exit && $value != 0 \
            && ! ($key == deploy_exit && $value == skipped) \
            && ! ($key == stress_exit && $value == skipped) \
            && ! ($key == release_build_exit && $value == skipped) ]]; then
            refuse "the gate attestation $att records $key=$value"
        fi
    done <"$att"
    scroll_attested "$att" || refuse "the gate attestation lacks consistent web_exit and scroll_passed evidence"
    while IFS='=' read -r key value; do
        if [[ $key == SITE_ORIGIN ]]; then SITE_ORIGIN_EFF=$value; fi
        for deny in "${EXAMPLE_DENYLIST[@]}"; do
            if [[ $value == *"$deny"* ]]; then bad+=("$key"); fi
        done
    done < <(site_values)
    # Только имена: значения стенда в лог не печатаются.
    ((${#bad[@]} == 0)) || refuse "effective site values are the neutral example (${bad[*]}): fill .superpowers/site.env"
    [[ $SITE_ORIGIN_EFF =~ ^https://[^/[:space:]]+$ ]] || refuse "effective SITE_ORIGIN is not an https origin"
    detect_backend
    [[ -n $GITHUB_REPO ]] \
        || refuse "CANTERLOT_GITHUB_REPO is empty: publication would silently skip the GitHub mirror"
    # Сохранённое состояние принадлежит тому backend, который выбрал прошлый запуск.
    # Старая запись без backend на принятом хосте — не нативный выкат, а чужая схема.
    if [[ -f $STATE ]]; then
        local saved_backend
        saved_backend=$(state_get backend)
        if [[ -n $saved_backend && $saved_backend != "$BACKEND" ]]; then
            refuse "the saved state ($STATE) records backend=$saved_backend, but the hub is $BACKEND; refusing to mix deployment paths"
        fi
        if [[ -z $saved_backend && $BACKEND == installer ]]; then
            refuse "a legacy release state without backend exists for an adopted installer host ($STATE); it is never resumed as a native release: finish or move it aside and start a fresh ship"
        fi
    fi
    if [[ $BACKEND == installer ]]; then
        local ctl_sha
        ctl_sha=$(installer_ctl_sha256)
        [[ $ctl_sha =~ ^[0-9a-f]{64}$ ]] \
            || refuse "no trusted SHA256 of the installed CLI (INSTALLER_CTL_SHA256 in site.env); the first installed CLI must be pinned by an operator-supplied digest"
        INSTALLER_SESSION="$STATE_DIR/installer-$VER"
        local target_sha target_sha12 identity_log skip_identity=0
        target_sha=${SHA:-$head}
        target_sha12=${target_sha:0:12}
        identity_log="$STATE_DIR/installer-identity.log"
        # Пропавшие пины проверяются ДО любого чтения/пересчёта тождества: identity
        # не должен успеть создать отсутствующий baseline заново.
        if [[ $(phase_status payload) == "done" ]]; then
            for pinned in payload.manifest hub-baseline.json worker-baseline.json worker-executions.json \
                identity.facts preflight.facts; do
                [[ -f "$INSTALLER_SESSION/$pinned" ]] \
                    || refuse "the pinned $pinned is missing from $INSTALLER_SESSION; refusing to reconstruct it"
            done
        fi
        # Продолжение после начатого обновления не требует, чтобы цель была новее
        # живого хаба: живые ссылки и записи проверяет отдельная read-only проверка
        # перед публикацией. До первого обновления тождество читается заново.
        case "$(phase_status hub-update)" in
            "" | refused)
                if [[ $(phase_status payload) == "done" ]]; then skip_identity=1; fi ;;
            *) skip_identity=1 ;;
        esac
        if ((skip_identity == 0)); then
            if ! (cd "$repo" && bash scripts/deploy/installer.sh identity --version "$VER" --sha12 "$target_sha12" \
                --session "$INSTALLER_SESSION" --origin "$SITE_ORIGIN_EFF") >"$identity_log" 2>&1; then
                refuse "the installer identity preflight failed; see $identity_log"
            fi
        fi
    fi
    for dir in "$repo" "$HOME"; do
        free=$(df -Pk "$dir" | awk 'NR == 2 {print int($4 / 1024)}')
        ((free >= MIN_FREE_MB)) || refuse "only $free MB free on the file system of $dir (need $MIN_FREE_MB MB)"
    done
    # Образы compose-установки собираются, проверяются стендом и отправляются с этой машины:
    # без программ стенда выпуск остановился бы уже после тега и push.
    if [[ $(phase_status compose-check) != "done" ]]; then
        for tool in docker jq python3 node espeak-ng regctl gh; do
            command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
        done
        ((${#missing[@]} == 0)) || refuse "tools missing on this machine: ${missing[*]} (needed to build, check and push the compose images)"
    fi
    # Токеном Forgejo отправляются образы и публикуется выпуск: проверяется только наличие файла.
    if [[ $(phase_status promote) != "done" ]]; then
        [[ -s $FORGEJO_TOKEN_PATH ]] \
            || refuse "no Forgejo token file $FORGEJO_TOKEN_PATH (FORGEJO_TOKEN_FILE): the images and the release are published with it"
    fi
    # Право gh на пакеты и имя пользователя нужны отправке образов. Пока push-images не
    # пройдена, проверяем их здесь: иначе забытый gh auth refresh стоит тега и всей сборки.
    # registry_open проверяет их снова — токен может смениться между попытками.
    if [[ $(phase_status push-images) != "done" ]]; then
        gh_has_write_packages || refuse "the gh token has no write:packages scope, which ${MIRROR_REGISTRY%%/*} needs: the owner runs 'gh auth refresh -s write:packages', then scripts/release.sh ship $VER again (on a resumed run, --continue)"
        user=$(gh api user --jq .login) || user=""
        [[ $user =~ ^[A-Za-z0-9-]+$ ]] || refuse "cannot read the gh user name (gh api user) for the login to ${MIRROR_REGISTRY%%/*}"
        gh_note=", gh token can push to the mirror"
    fi
    log "preconditions OK: main checkout on main, clean, version $VER, gate attestation for $head, site values set, disk space$gh_note"
}

report_state() {
    log "a release state exists: $STATE"
    sed 's/^/  /' "$STATE"
    [[ ! -f $RESULT ]] || log "last result: status $(kv "$RESULT" status): $(kv "$RESULT" reason)"
    if [[ $(state_get backend) == installer ]]; then
        log "the installer path already started; --continue only proceeds after the recorded operations (a dispatched update with no reliable exit is never repeated)"
    elif [[ -n $(phase_status execute) ]]; then
        log "the real cutover already started; --continue only resumes check-proxy/publish/promote/journal after a done cutover"
    else
        log "resume with: scripts/release.sh ship $VER --continue"
    fi
}

# --- ship: фазы ----------------------------------------------------------------

phase_tag() {
    if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
        [[ $(git rev-parse "$TAG^{commit}") == "$SHA" ]] \
            || finish failed_before_cutover 1 "tag $TAG already exists at another commit"
        log "tag $TAG already at $SHA12"
    else
        git tag -s "$TAG" -m "Версия $VER" || finish failed_before_cutover 1 "git tag -s $TAG failed"
    fi
    phase_set tag "done"
}

remote_at_sha() {
    local refs
    refs=$(git ls-remote origin "refs/heads/main" "refs/tags/$TAG" "refs/tags/$TAG^{}") || return 1
    grep -qx "$SHA	refs/heads/main" <<<"$refs" && grep -qx "$SHA	refs/tags/$TAG^{}" <<<"$refs"
}

phase_push() {
    if remote_at_sha; then
        log "origin already has main and $TAG at $SHA12"
    else
        git push --atomic origin "refs/heads/main:refs/heads/main" "refs/tags/$TAG:refs/tags/$TAG" \
            || finish failed_before_cutover 1 "git push --atomic of main and $TAG failed"
        remote_at_sha || finish failed_before_cutover 1 "origin does not show main and $TAG at $SHA12 after the push"
    fi
    phase_set push "done"
}

dist_ok() {
    local d="$DIST_ROOT/$SHA12"
    [[ -f $d/SHA256SUMS && -f $d/RELEASE && -f $d/EXPECT ]] || return 1
    (cd "$d" && sha256sum --quiet -c SHA256SUMS) || return 1
    grep -qx "source=$SHA" "$d/RELEASE" || return 1
    grep -qx 'format=1' "$d/EXPECT"
}

# Сборка тестового бинаря spec_compat (его потом запускает preflight.sh при каждом cutover) идёт
# параллельно сборке релиза: та же команда и тот же каталог target, что в preflight.sh, но
# только компиляция (--no-run). Сама проверка не пропускается и не подменяется: preflight
# по-прежнему запускает её, просто артефакты уже собраны. Сбой прогрева выпуск не останавливает.
WARM_PID=""
# Прогрев запускается отдельным сеансом (setsid): так отмена убирает и cargo, и его дочерние rustc.
warm_spec_compat() {
    # shellcheck disable=SC2016 # скрипт раскрывает свои позиционные аргументы
    setsid bash -c 'cd "$1" || exit 1
        command -v cargo >/dev/null 2>&1 || source ~/.cargo/env
        TMPDIR=/tmp exec cargo test --locked -p canterlot-worker --all-features --test it --no-run' _ "$repo" >"$1" 2>&1 &
    WARM_PID=$!
}
# Остановить прогрев (если жив) и убрать его: группа процессов сеанса получает TERM, затем KILL.
warm_cancel() {
    local pid=$WARM_PID n
    [[ -n $pid ]] || return 0
    WARM_PID=""
    if kill -0 "$pid" 2>/dev/null; then
        kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
        for ((n = 0; n < 50; n++)); do
            kill -0 "$pid" 2>/dev/null || break
            sleep 0.1
        done
        kill -KILL -- "-$pid" 2>/dev/null || true
    fi
    wait "$pid" 2>/dev/null || true
}
# Ждать прогрев; сигнал прерывает wait, обработчик выходит, и прогрев отменяет on_exit.
warm_wait() {
    local wlog=$1 rc=0
    [[ -n $WARM_PID ]] || return 0
    wait "$WARM_PID" || rc=$?
    WARM_PID=""
    if ((rc == 0)); then
        log "warm-up of the spec_compat build done (the preflight still runs the check itself)"
    else
        log "warm-up of the spec_compat build failed (see $wlog): the preflight compiles it itself"
    fi
}

phase_build() {
    local blog="$STATE_DIR/build-$VER.log" wlog="$STATE_DIR/warm-$VER.log"
    if [[ -e $DIST_ROOT/$SHA12 ]]; then
        dist_ok || finish failed_before_cutover 1 "$DIST_ROOT/$SHA12 exists but is not a complete build of $SHA12: remove that directory by hand, then --continue"
        log "dist $DIST_ROOT/$SHA12 already built from $SHA12"
    else
        state_set log_build "$blog"
        log "build: scripts/build-release.sh $TAG --local (log $blog); warm-up of the spec_compat build in parallel (log $wlog)"
        warm_spec_compat "$wlog"
        if ! CANTERLOT_DIST_ROOT="$DIST_ROOT" scripts/build-release.sh "$TAG" --local >"$blog" 2>&1; then
            warm_cancel
            log "warm-up of the spec_compat build cancelled: the build failed"
            finish failed_before_cutover 1 "scripts/build-release.sh failed, see $blog"
        fi
        warm_wait "$wlog"
    fi
    phase_set build "done"
}

phase_dist() {
    local d="$DIST_ROOT/$SHA12"
    dist_ok || finish failed_before_cutover 1 "dist check failed for $d (SHA256SUMS, RELEASE source=, EXPECT format=1)"
    log "dist: SHA256SUMS OK, $(find "$d" -type f | wc -l) files, source=$SHA, $(grep -m1 '^capabilities=' "$d/EXPECT" || echo 'no capabilities line')"
    phase_set dist "done"
}

# --- образы compose-установки --------------------------------------------------------

# <реестр>/canterlot-<имя>; без второго аргумента — основной реестр.
image_repo() { printf '%s/canterlot-%s' "${2:-$REGISTRY}" "$1"; }

# images.json из состояния: id собранных образов и, после push, digest реестра.
write_images_json() {
    local out="$STATE_DIR/images-$VER.json" name id digest json='{}'
    for name in "${IMAGE_NAMES[@]}"; do
        id=$(state_get "image_${name}_id")
        [[ -n $id ]] || return 1
        digest=$(state_get "image_${name}_digest")
        json=$(jq --arg n "$name" --arg id "$id" --arg d "$digest" \
            '.[$n] = ({ id: $id } + (if $d == "" then {} else { digest: $d } end))' <<<"$json") || return 1
    done
    printf '%s\n' "$json" >"$out.tmp" && mv -f "$out.tmp" "$out"
}

phase_images() {
    local ilog="$STATE_DIR/images-$VER.log" built="$STATE_DIR/images-$VER.built.json" name id
    local -a pairs=()
    state_set log_images "$ilog"
    log "images: docker/compose/build-images.sh (log $ilog)"
    bash docker/compose/build-images.sh --out "$built" "$DIST_ROOT/$SHA12" "$VER" >"$ilog" 2>&1 \
        || finish failed_before_cutover 1 "docker/compose/build-images.sh failed, see $ilog"
    for name in "${IMAGE_NAMES[@]}"; do
        id=$(jq -r --arg n "$name" '.[$n].id // empty' "$built") || id=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || finish failed_before_cutover 1 "build-images.sh recorded no id for the $name image, see $built"
        pairs+=("image_${name}_id" "$id")
    done
    state_set_many "${pairs[@]}"
    write_images_json || finish failed_before_cutover 1 "cannot write $STATE_DIR/images-$VER.json"
    phase_set images "done"
}

phase_scan() {
    local slog="$STATE_DIR/scan-$VER.log" name rc=0
    local -a ids=()
    state_set log_scan "$slog"
    # Docker CLI есть только в образе updater: сокет Docker — его устройство. Остальные
    # образы сканируются без этого исключения.
    for name in "${IMAGE_NAMES[@]}"; do
        [[ $name == updater ]] || ids+=("$(state_get "image_${name}_id")")
    done
    python3 -I scripts/compose/scan-layers.py "${ids[@]}" >"$slog" 2>&1 || rc=$?
    if ((rc == 0)); then
        python3 -I scripts/compose/scan-layers.py --allow-docker "$(state_get image_updater_id)" >>"$slog" 2>&1 || rc=$?
    fi
    case $rc in
        0) ;;
        1) finish failed_before_cutover 1 "an image layer holds an agent CLI, a package cache or a Docker CLI outside the updater image, see $slog; nothing was pushed" ;;
        *) finish failed_before_cutover 1 "scripts/compose/scan-layers.py could not read an image (exit $rc), see $slog" ;;
    esac
    phase_set scan "done"
}

# Адрес демона из конфига пользователя: во временных конфигах нет контекстов docker.
docker_endpoint() {
    printf '%s' "${DOCKER_HOST:-$(docker context inspect --format '{{.Endpoints.docker.Host}}' 2>/dev/null || true)}"
}
speech_model_default() { jq -r '.default // empty' docker/compose/speech/speech-models.json; }

# docker без чьих-либо учётных данных: образы тянутся так же, как у пользователя.
anonymous_docker() {
    env -u DOCKER_CONTEXT -u DOCKER_AUTH_CONFIG DOCKER_CONFIG="$PULL_CONFIG" ${DOCKER_ENDPOINT:+DOCKER_HOST="$DOCKER_ENDPOINT"} docker "$@"
}

# Последний опубликованный выпуск ниже этого, в котором есть compose.yaml; пусто —
# compose-выпусков ещё не было. Сбой запроса — не «первый выпуск».
previous_compose_tag() {
    local releases tags
    releases=$(gh api "repos/$GITHUB_REPO/releases?per_page=100") || return 1
    tags=$(jq -r '.[] | select((.draft or .prerelease) | not) | select(any(.assets[]; .name == "compose.yaml")) | .tag_name' <<<"$releases") \
        || return 1
    { grep -xE 'v[0-9]+\.[0-9]+\.[0-9]+' <<<"$tags" || true; echo "$TAG"; } | sort -Vu \
        | awk -v t="$TAG" '$0 == t { found = 1 } !found { prev = $0 } END { print prev }'
}

# Образы прежнего выпуска по digest из его compose.yaml и их локальные id — стенду для
# случаев обновления. PREVIOUS_UPDATER — был ли у прежнего выпуска образ обновлялки:
# без него случаи updater_* проверять не на чем.
prepare_previous_images() {
    local tag=$1 clog=$2 out="$STATE_DIR/images-$VER.previous.json" dir name pattern digest ref id json='{}'
    local source have_updater=0
    PREVIOUS_UPDATER=0
    dir="$PULL_CONFIG/previous"
    mkdir -p "$dir"
    gh release download "$tag" --repo "$GITHUB_REPO" --pattern compose.yaml --dir "$dir" >>"$clog" 2>&1 \
        || finish failed_before_cutover 1 "cannot download compose.yaml of the previous release $tag, see $clog; nothing was pushed"
    # Образ updater живёт в compose.updater.yaml. Если файл уже был в прежнем выпуске,
    # берём именно его закреплённый digest, а не образ кандидата.
    gh release view "$tag" --repo "$GITHUB_REPO" --json assets --jq '.assets[].name' >"$dir/assets.txt" 2>>"$clog" \
        || finish failed_before_cutover 1 "cannot list assets of the previous release $tag, see $clog; nothing was pushed"
    if grep -qx 'compose.updater.yaml' "$dir/assets.txt"; then
        have_updater=1
        gh release download "$tag" --repo "$GITHUB_REPO" --pattern compose.updater.yaml --dir "$dir" >>"$clog" 2>&1 \
            || finish failed_before_cutover 1 "cannot download compose.updater.yaml of the previous release $tag, see $clog; nothing was pushed"
        gh release download "$tag" --repo "$GITHUB_REPO" --pattern SHA256SUMS --dir "$dir" >>"$clog" 2>&1 \
            || finish failed_before_cutover 1 "cannot download SHA256SUMS of the previous release $tag, see $clog; nothing was pushed"
        ( cd "$dir" && grep -E ' [ *]compose\.updater\.yaml$' SHA256SUMS | sha256sum -c - >>"$clog" 2>&1 ) \
            || finish failed_before_cutover 1 "compose.updater.yaml of $tag does not verify against SHA256SUMS; nothing was pushed"
    fi
    for name in "${IMAGE_NAMES[@]}"; do
        # compose.yaml выпуска пишет реестр переменной: image: ${CANTERLOT_REGISTRY:-…}/canterlot-<имя>@sha256:…
        pattern='^[[:space:]]*image:[[:space:]]*\${CANTERLOT_REGISTRY:-[^}]*}/canterlot-'"$name"'@\(sha256:[0-9a-f]\{64\}\)[[:space:]]*$'
        source="$dir/compose.yaml"
        [[ $name != updater || $have_updater -eq 0 ]] || source="$dir/compose.updater.yaml"
        digest=$(sed -n "s|$pattern|\1|p" "$source" | sort -u)
        # Выпуск до появления updater его образа не закрепляет. Общий рендер требует все
        # пять ключей, а старые compose-файлы этот образ не используют: берём образ
        # кандидата, чтобы стенд собрал прежний стек из прежних файлов.
        if [[ $name == updater && -z $digest && $have_updater -eq 0 ]]; then
            id=$(state_get image_updater_id)
            [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] \
                || finish failed_before_cutover 1 "the state has no updater image id for the previous release render"
            json=$(jq --arg n "$name" --arg id "$id" '.[$n] = { id: $id }' <<<"$json")
            continue
        fi
        [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] \
            || finish failed_before_cutover 1 "$source of $tag does not pin the $name image by one digest; nothing was pushed"
        ref="$(image_repo "$name" "$MIRROR_REGISTRY")@$digest"
        anonymous_docker pull "$ref" >>"$clog" 2>&1 \
            || finish failed_before_cutover 1 "cannot pull $ref of the previous release $tag without a login, see $clog; nothing was pushed"
        id=$(anonymous_docker image inspect --format '{{.Id}}' "$ref") || id=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || finish failed_before_cutover 1 "no local image id for $ref; nothing was pushed"
        json=$(jq --arg n "$name" --arg id "$id" --arg d "${ref##*@}" '.[$n] = { id: $id, digest: $d }' <<<"$json")
    done
    PREVIOUS_UPDATER=$have_updater
    # `_updater` читает стенд: без образа обновлялки случаи updater_* пропускаются.
    json=$(jq --argjson present "$have_updater" '. + {_updater: ($present == 1)}' <<<"$json") \
        || return 1
    printf '%s\n' "$json" >"$out.tmp" && mv -f "$out.tmp" "$out"
}

phase_compose_check() {
    local harness=scripts/compose-e2e/run.sh clog="$STATE_DIR/compose-check-$VER.log" report="$STATE_DIR/compose-e2e-$VER.json"
    local model ref previous
    local -a extra=() run=()
    [[ -f $harness ]] || finish failed_before_cutover 1 "$harness is missing: this commit has no compose end-to-end check; nothing was pushed"
    write_images_json || finish failed_before_cutover 1 "cannot write $STATE_DIR/images-$VER.json"
    state_set log_compose-check "$clog"
    : >"$clog"
    DOCKER_ENDPOINT=$(docker_endpoint)
    PULL_CONFIG=$(mktemp -d "${TMPDIR:-/tmp}/canterlot-pull.XXXXXX") \
        || finish failed_before_cutover 1 "cannot create a temporary directory for pulls without a login"
    # Непустой auths: docker не берёт учётные данные из связки ключей пользователя.
    printf '{"auths":{"%s":{}}}\n' "${MIRROR_REGISTRY%%/*}" >"$PULL_CONFIG/config.json"
    # Образ модели стенд берёт с этой машины. Он тянется здесь без входа, чтобы выпуск не
    # держался за чей-то docker login: закрытый пакет виден сразу.
    model=$(speech_model_default) || model=""
    [[ -n $model ]] || finish failed_before_cutover 1 "docker/compose/speech/speech-models.json has no default model"
    # Стенд тянет модель из реестра по умолчанию, как и пользователь.
    ref="$MIRROR_REGISTRY/canterlot-speech-model:$model"
    log "compose-check: pull $ref without a login (log $clog)"
    anonymous_docker pull "$ref" >>"$clog" 2>&1 || finish failed_before_cutover 1 \
        "cannot pull $ref without a login (denied, or the registry did not answer: see $clog): make the package public at https://github.com/users/${MIRROR_REGISTRY#*/}/packages/container/canterlot-speech-model/settings, then scripts/release.sh ship $VER --continue; nothing was pushed"
    previous=$(previous_compose_tag) || finish failed_before_cutover 1 \
        "cannot list the GitHub releases of $GITHUB_REPO, so the previous compose release is unknown; nothing was pushed"
    if [[ -n $previous ]]; then
        log "compose-check: the update cases start from $previous"
        prepare_previous_images "$previous" "$clog"
        extra=(--previous-images "$STATE_DIR/images-$VER.previous.json")
        if [[ ${PREVIOUS_UPDATER:-0} -eq 1 ]]; then
            log "compose-check: $previous has the updater, the button cases run too"
        else
            log "compose-check: $previous has no updater (this is the first release with one): the button cases are skipped by name"
            extra+=(--allow-skip updater_between_releases --allow-skip updater_restores_on_init_failure
                --allow-skip updater_no_restore_after_migrations --allow-skip updater_cross_version)
        fi
    else
        log "compose-check: no published compose release yet, the update and button cases are skipped by name"
        extra=(--allow-skip update_between_releases --allow-skip update_retry_after_failure
            --allow-skip updater_between_releases --allow-skip updater_restores_on_init_failure
            --allow-skip updater_no_restore_after_migrations --allow-skip updater_cross_version)
    fi
    rm -rf -- "$PULL_CONFIG"
    PULL_CONFIG=""
    run=(env -u CANTERLOT_E2E_SPEECH_MODEL_REPO bash "$harness" --images "$STATE_DIR/images-$VER.json" --report "$report" "${extra[@]}")
    log "compose-check: $harness under a gate lease (log $clog, report $report)"
    # Стенд тяжёлый и аренду сам не берёт.
    (
        # shellcheck disable=SC1091 # путь к scripts/lease.sh задаётся рабочей копией
        source "$repo/scripts/lease.sh"
        lease_self_wrap gate compose-e2e "${run[@]}"
        exec "${run[@]}"
    ) >>"$clog" 2>&1 \
        || finish failed_before_cutover 1 "the compose end-to-end check failed, see $clog and $report; nothing was pushed"
    phase_set compose-check "done"
}

# Права активной учётной записи gh. Сам вывод gh auth status не печатается.
gh_has_write_packages() {
    local status scopes
    status=$(gh auth status --hostname github.com 2>&1) || true
    scopes=$(awk '/Logged in to|Failed to log in/ { active = "" } /Active account:/ { active = $NF }
        /Token scopes:/ && active != "false" { print; exit }' <<<"$status")
    [[ $scopes == *"'write:packages'"* ]]
}

registry_docker() {
    env -u DOCKER_CONTEXT DOCKER_CONFIG="$REGISTRY_DIR" ${DOCKER_ENDPOINT:+DOCKER_HOST="$DOCKER_ENDPOINT"} docker "$@"
}
registry_regctl() { env DOCKER_CONFIG="$REGISTRY_DIR" REGCTL_CONFIG="$REGISTRY_DIR/regctl.json" regctl "$@"; }

# Вход в оба реестра на время фазы: свои конфиги docker и regctl во временном каталоге (убирают
# цикл фаз и on_exit). Токены идут только по конвейеру — не аргументом, не в лог и не в
# конфиг пользователя.
registry_open() {
    local ghcr=${MIRROR_REGISTRY%%/*} forgejo=${REGISTRY%%/*} user base
    [[ -z $REGISTRY_DIR ]] || return 0
    gh_has_write_packages || finish "$(stop_status)" 1 \
        "the gh token has no write:packages scope, which $ghcr needs: the owner runs 'gh auth refresh -s write:packages', then scripts/release.sh ship $VER --continue"
    user=$(gh api user --jq .login) || user=""
    [[ $user =~ ^[A-Za-z0-9-]+$ ]] || finish "$(stop_status)" 1 "cannot read the gh user name (gh api user) for the login to $ghcr"
    [[ -s $FORGEJO_TOKEN_PATH ]] || finish "$(stop_status)" 1 "no Forgejo token file $FORGEJO_TOKEN_PATH (FORGEJO_TOKEN_FILE)"
    DOCKER_ENDPOINT=$(docker_endpoint)
    base=${CANTERLOT_RELEASE_SECRET_DIR:-${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}}
    REGISTRY_DIR=$(mktemp -d "$base/canterlot-registry.XXXXXX") \
        || finish "$(stop_status)" 1 "cannot create a temporary directory in $base"
    # Непустой auths: docker не уносит этот вход в связку ключей пользователя.
    printf '{"auths":{"%s":{},"%s":{}}}\n' "$forgejo" "$ghcr" >"$REGISTRY_DIR/config.json"
    tr -d '\r\n' <"$FORGEJO_TOKEN_PATH" | registry_docker login "$forgejo" -u "$FORGEJO_USER" --password-stdin \
        || finish "$(stop_status)" 1 "docker login to $forgejo failed: $FORGEJO_SCOPE_HINT"
    tr -d '\r\n' <"$FORGEJO_TOKEN_PATH" | registry_regctl registry login "$forgejo" -u "$FORGEJO_USER" --pass-stdin \
        || finish "$(stop_status)" 1 "regctl login to $forgejo failed: $FORGEJO_SCOPE_HINT"
    gh auth token --hostname github.com | registry_docker login "$ghcr" -u "$user" --password-stdin \
        || finish "$(stop_status)" 1 "docker login to $ghcr failed"
    gh auth token --hostname github.com | registry_regctl registry login "$ghcr" -u "$user" --pass-stdin \
        || finish "$(stop_status)" 1 "regctl login to $ghcr failed"
}
# Выход — из временного конфига: ~/.docker со входом пользователя не трогается ни при
# входе, ни при выходе.
registry_close() {
    [[ -n $REGISTRY_DIR ]] || return 0
    registry_docker logout "${REGISTRY%%/*}" >/dev/null 2>&1 || true
    registry_docker logout "${MIRROR_REGISTRY%%/*}" >/dev/null 2>&1 || true
    rm -rf -- "$REGISTRY_DIR"
    REGISTRY_DIR=""
}

# Тег X.Y.Z образа в реестре указывает на digest из ключа состояния; иначе стоп.
verify_remote_digest() {
    local ref want have
    ref="$(image_repo "$1" "$2"):$VER"
    want=$(state_get "$3")
    [[ -n $want ]] || finish "$(stop_status)" 1 "the state has no digest for $ref"
    have=$(registry_regctl image digest "$ref") || finish "$(stop_status)" 1 "cannot read the digest of $ref from the registry"
    [[ $have == "$want" ]] || finish "$(stop_status)" 1 \
        "$ref in the registry is $have and does not match the recorded digest $want: someone else pushed this tag; nothing more is done with it"
}
verify_remote_digests() {
    local name
    registry_open
    for name in "${IMAGE_NAMES[@]}"; do
        verify_remote_digest "$name" "$REGISTRY" "image_${name}_digest"
        verify_remote_digest "$name" "$MIRROR_REGISTRY" "image_${name}_mirror_digest"
    done
}

# GHCR на первой отправке в ещё не созданный пакет принимает слои и отвечает denied на
# манифест, а повтор того же тега проходит. Повтор один и только на denied.
# PUSHED_DIGEST — digest манифеста из строки «<тег>: digest: … size: …» самого push: тег в
# реестре изменяем, и прочитанный по нему позже digest может быть уже чужим.
PUSHED_DIGEST=""
PUSH_REFUSED=0
push_image() {
    local ref=$1 plog=$2 last="$2.last" rc=0
    PUSHED_DIGEST=""
    PUSH_REFUSED=0
    registry_docker push "$ref" >"$last" 2>&1 || rc=$?
    cat "$last" >>"$plog"
    if ((rc != 0)) && grep -q denied "$last"; then
        log "push $ref was denied, as GHCR does on the first push of a new package: one more try"
        rc=0
        registry_docker push "$ref" >"$last" 2>&1 || rc=$?
        cat "$last" >>"$plog"
    fi
    if ((rc != 0)) && grep -qiE 'denied|unauthorized|reqPackageAccess' "$last"; then PUSH_REFUSED=1; fi
    ((rc != 0)) || PUSHED_DIGEST=$(sed -n "s/^${ref##*:}: digest: \(sha256:[0-9a-f]\{64\}\) size: .*/\1/p" "$last" | sed -n '$p')
    rm -f "$last"
    return "$rc"
}

# Отказ в чтении или записи, а не «не найдено» и не сбой сети.
refused_by_registry() { grep -qiE '\[http 40[13]\]|unauthorized|denied|reqPackageAccess' "$1"; }

# Тега точно нет: реестр отвечает «не найдено». GHCR отказывает в чтении (401/403) и про ещё не
# созданный пакет, поэтому тогда спрашивается GitHub; всё прочее (сеть, 5xx) — не ответ.
tag_absent() {
    local name=$1 registry=$2 err=$3 out
    grep -qiE '\[http 404\]|not found|manifest unknown|name unknown' "$err" && return 0
    [[ $registry == "$MIRROR_REGISTRY" ]] && refused_by_registry "$err" || return 1
    ! out=$(gh api "users/${MIRROR_REGISTRY#*/}/packages/container/canterlot-$name" 2>&1) && [[ $out == *"HTTP 404"* ]]
}

# Тег X.Y.Z в основном реестре без записанного digest (прерывание после push, убранное в
# сторону состояние). Принимается только проверенный образ: в хранилище containerd id и есть
# digest манифеста, в обычном — digest config манифеста. 0 — принят и записан, 1 — тега нет;
# иначе стоп.
adopt_existing_tag() {
    local name=$1 plog=$2 err="$2.head" repo_ref ref id have config
    repo_ref=$(image_repo "$name")
    ref="$repo_ref:$VER"
    id=$(state_get "image_${name}_id")
    if ! have=$(registry_regctl image digest "$ref" 2>"$err"); then
        cat "$err" >>"$plog"
        if ! tag_absent "$name" "$REGISTRY" "$err"; then
            ! refused_by_registry "$err" || finish failed_before_cutover 1 "${REGISTRY%%/*} refused to read $ref, see $plog: $FORGEJO_SCOPE_HINT"
            finish failed_before_cutover 1 "cannot tell whether $ref already exists, see $plog; nothing is pushed over it"
        fi
        rm -f "$err"
        return 1
    fi
    rm -f "$err"
    if [[ $have != "$id" ]]; then
        config=$(registry_regctl manifest get --platform linux/amd64 --format raw-body "$repo_ref@$have" 2>>"$plog" \
            | jq -r '.config.digest // empty') || config=""
        [[ $config == "$id" ]] || finish failed_before_cutover 1 \
            "$ref already exists as $have, which is not the checked image $id: it is not overwritten; find out where it came from and delete that package version, or release the next patch version"
    fi
    log "$ref already holds the checked image ($have): not pushed again"
    state_set "image_${name}_digest" "$have"
}

# Копия манифеста по digest; как и push, повторяется один раз на denied первой отправки в пакет.
copy_image() {
    local src=$1 dst=$2 plog=$3 last="$3.last" rc=0
    registry_regctl image copy "$src" "$dst" >"$last" 2>&1 || rc=$?
    cat "$last" >>"$plog"
    if ((rc != 0)) && grep -q denied "$last"; then
        log "copy to $dst was denied, as GHCR does on the first push of a new package: one more try"
        rc=0
        registry_regctl image copy "$src" "$dst" >>"$plog" 2>&1 || rc=$?
    fi
    rm -f "$last"
    return "$rc"
}

# Тот же манифест в зеркале: копия по digest, чтобы digest совпал. Чужой тег не перезаписывается.
mirror_image() {
    local name=$1 plog=$2 err="$2.head" want src dst have
    if [[ -n $(state_get "image_${name}_mirror_digest") ]]; then
        verify_remote_digest "$name" "$MIRROR_REGISTRY" "image_${name}_mirror_digest"
        return 0
    fi
    want=$(state_get "image_${name}_digest")
    src="$(image_repo "$name")@$want"
    dst="$(image_repo "$name" "$MIRROR_REGISTRY"):$VER"
    if have=$(registry_regctl image digest "$dst" 2>"$err"); then
        [[ $have == "$want" ]] || finish failed_before_cutover 1 \
            "$dst already exists as $have, which differs from $want in ${REGISTRY%%/*}: it is not overwritten; find out where it came from and delete that package version, or release the next patch version"
    else
        cat "$err" >>"$plog"
        tag_absent "$name" "$MIRROR_REGISTRY" "$err" || finish failed_before_cutover 1 \
            "cannot tell whether $dst already exists, see $plog; nothing is copied over it"
        log "mirror $src to $dst (log $plog)"
        copy_image "$src" "$dst" "$plog" || finish failed_before_cutover 1 "regctl image copy to $dst failed, see $plog"
        have=$(registry_regctl image digest "$dst") || finish failed_before_cutover 1 "cannot read the digest of $dst from the registry"
        [[ $have == "$want" ]] || finish failed_before_cutover 1 \
            "$dst in the mirror is $have and differs from $want in ${REGISTRY%%/*}: nothing is recorded"
    fi
    rm -f "$err"
    state_set "image_${name}_mirror_digest" "$have"
}

# Отправка по id: это ровно те образы, что прошли scan и compose-check. Сначала все четыре — в
# основной реестр, затем те же манифесты — в зеркало. Digest пишется после каждого образа, так
# что --continue сверяет уже отправленные и досылает остальные.
phase_push_images() {
    local plog="$STATE_DIR/push-images-$VER.log" name ref digest
    state_set log_push-images "$plog"
    registry_open
    : >>"$plog"
    for name in "${IMAGE_NAMES[@]}"; do
        if [[ -n $(state_get "image_${name}_digest") ]]; then
            verify_remote_digest "$name" "$REGISTRY" "image_${name}_digest"
            continue
        fi
        ! adopt_existing_tag "$name" "$plog" || continue
        ref="$(image_repo "$name"):$VER"
        log "push $ref (log $plog)"
        registry_docker tag "$(state_get "image_${name}_id")" "$ref" >>"$plog" 2>&1 \
            || finish failed_before_cutover 1 "the local $name image $(state_get "image_${name}_id") cannot be tagged, see $plog; keep $STATE (it records the digests of the images already pushed). If the image was pruned, load exactly that image back and --continue; a rebuild gets another id, then release the next patch version"
        if ! push_image "$ref" "$plog"; then
            ((PUSH_REFUSED == 0)) || finish failed_before_cutover 1 "${REGISTRY%%/*} refused docker push $ref, see $plog: $FORGEJO_SCOPE_HINT"
            finish failed_before_cutover 1 "docker push $ref failed, see $plog"
        fi
        [[ -n $PUSHED_DIGEST ]] || finish failed_before_cutover 1 "docker push $ref reported no digest, see $plog"
        digest=$(registry_regctl image digest "$ref") || finish failed_before_cutover 1 "cannot read the digest of $ref from the registry"
        [[ $digest == "$PUSHED_DIGEST" ]] || finish failed_before_cutover 1 \
            "$ref in the registry is $digest, but the push of the checked image reported $PUSHED_DIGEST: the tag changed between the push and the lookup; nothing is recorded"
        state_set "image_${name}_digest" "$PUSHED_DIGEST"
    done
    for name in "${IMAGE_NAMES[@]}"; do mirror_image "$name" "$plog"; done
    write_images_json || finish failed_before_cutover 1 "cannot write $STATE_DIR/images-$VER.json"
    phase_set push-images "done"
}

# compose.yaml выпуска тянет образы без входа, а все прочие обращения здесь — с входом.
# Поэтому до боевого прогона манифесты спрашиваются в обоих реестрах без учётных данных: пустые
# HOME и конфиги docker и regctl. Новый пакет GHCR появляется закрытым после первой отправки;
# в Forgejo пакет виден так же, как его владелец.
require_anonymous_pull() {
    local alog=$1 model=$2 anon name registry ref closed="" pages=""
    local -a refs=()
    for registry in "$REGISTRY" "$MIRROR_REGISTRY"; do
        for name in "${IMAGE_NAMES[@]}"; do
            refs+=("$(image_repo "$name" "$registry")@$(state_get "image_${name}_digest")")
        done
        refs+=("$registry/canterlot-speech-model:$model")
    done
    anon=$(mktemp -d "${TMPDIR:-/tmp}/canterlot-anonymous.XXXXXX") \
        || finish failed_before_cutover 1 "cannot create a temporary directory for the anonymous check"
    for ref in "${refs[@]}"; do
        if ! env -u DOCKER_AUTH_CONFIG HOME="$anon" XDG_CONFIG_HOME="$anon" DOCKER_CONFIG="$anon" REGCTL_CONFIG="$anon/regctl.json" \
            regctl manifest head "$ref" >>"$alog" 2>&1; then
            closed+=" $ref"
            if [[ $ref == "$MIRROR_REGISTRY/"* ]]; then
                name=${ref#"$MIRROR_REGISTRY/"}
                name=${name%%[@:]*}
                pages+=" https://github.com/users/${MIRROR_REGISTRY#*/}/packages/container/$name/settings"
            elif [[ $pages != *"/-/packages"* ]]; then
                pages+=" (on ${REGISTRY%%/*} a package is as visible as its owner) https://${REGISTRY%%/*}/${REGISTRY#*/}/-/packages"
            fi
        fi
    done
    rm -rf -- "$anon"
    [[ -z $closed ]] || finish failed_before_cutover 1 \
        "cannot be read without a login (private, or the registry did not answer: see $alog):$closed. Make them public:$pages, then scripts/release.sh ship $VER --continue"
}

# Compose-файлы по digest — в файлы выпуска. Образ модели диктовки публикуется отдельно и
# один раз на модель: без него compose.yaml выпуска не поднимется, поэтому он проверяется в
# обоих реестрах.
phase_stage_assets() {
    local alog="$STATE_DIR/stage-assets-$VER.log" model ref registry
    state_set log_stage-assets "$alog"
    registry_open
    model=$(speech_model_default) || model=""
    [[ -n $model ]] || finish failed_before_cutover 1 "docker/compose/speech/speech-models.json has no default model"
    : >"$alog"
    for registry in "$REGISTRY" "$MIRROR_REGISTRY"; do
        ref="$registry/canterlot-speech-model:$model"
        registry_regctl manifest head "$ref" >>"$alog" 2>&1 || finish failed_before_cutover 1 \
            "$ref is not in the registry (see $alog): publish it once with scripts/speech/publish-model-image.sh --package <dir> --push (it fills both registries), then --continue"
    done
    require_anonymous_pull "$alog" "$model"
    write_images_json || finish failed_before_cutover 1 "cannot write $STATE_DIR/images-$VER.json"
    bash scripts/compose/release-assets.sh --dist "$DIST_ROOT/$SHA12" --images "$STATE_DIR/images-$VER.json" --version "$VER" >>"$alog" 2>&1 \
        || finish failed_before_cutover 1 "scripts/compose/release-assets.sh failed, see $alog"
    phase_set stage-assets "done"
}

# Единственное место, где двигается latest. В основном реестре это docker push проверенного
# образа (regctl туда не пишет), в зеркале — копия по digest. Оба обязаны указывать на digest
# выпуска.
phase_promote() {
    local plog="$STATE_DIR/promote-$VER.log" name ref digest have smoke
    state_set log_promote "$plog"
    if [[ ${BACKEND:-native} == installer ]]; then
        smoke="$STATE_DIR/check-proxy-promote-$VER.log"
        if ! run_negative_proxy "$smoke"; then
            phase_set promote failed
            finish promote_failed 1 "the origin-only smoke failed before moving latest, see $smoke; the release is published, --continue retries the promote"
        fi
        if ! installer_verify_live; then
            phase_set promote failed
            finish promote_failed 1 "the live evidence no longer verifies before moving latest, see $STATE_DIR/installer-live-$VER.log; the release is published, --continue retries the promote"
        fi
    fi
    verify_remote_digests
    for name in "${IMAGE_NAMES[@]}"; do
        ref="$(image_repo "$name"):latest"
        digest=$(state_get "image_${name}_digest")
        registry_docker tag "$(state_get "image_${name}_id")" "$ref" >>"$plog" 2>&1 || finish promote_failed 1 \
            "the local $name image $(state_get "image_${name}_id") cannot be tagged $ref, see $plog; the release is published, load that image back and --continue"
        push_image "$ref" "$plog" || finish promote_failed 1 \
            "cannot move $ref, see $plog; the release is published, --continue repeats the promote"
        have=$(registry_regctl image digest "$ref") || finish promote_failed 1 "cannot read the digest of $ref from the registry"
        [[ $PUSHED_DIGEST == "$digest" && $have == "$digest" ]] || finish promote_failed 1 \
            "$ref is $have and the push reported ${PUSHED_DIGEST:-no digest}, but the release is $digest; --continue repeats the promote"
    done
    for name in "${IMAGE_NAMES[@]}"; do
        ref=$(image_repo "$name" "$MIRROR_REGISTRY")
        registry_regctl image copy "$ref@$(state_get "image_${name}_digest")" "$ref:latest" >>"$plog" 2>&1 \
            || finish promote_failed 1 "cannot move $ref:latest, see $plog; the release is published, --continue repeats the promote"
    done
    phase_set promote "done"
}

phase_stage() {
    local slog="$STATE_DIR/stage-$VER.log"
    state_set log_stage "$slog"
    scripts/deploy/stage.sh "$SHA12" --source "$repo" --dist "$DIST_ROOT" >"$slog" 2>&1 \
        || finish failed_before_cutover 1 "scripts/deploy/stage.sh failed, see $slog"
    grep -q "staged $SHA12 everywhere" "$slog" || finish failed_before_cutover 1 "stage.sh did not report 'staged $SHA12 everywhere', see $slog"
    phase_set stage "done"
}

# --- ship на принятом хосте установщика ------------------------------------------------

installer_session() { printf '%s' "${INSTALLER_SESSION:-$STATE_DIR/installer-$VER}"; }

release_version_key() {
    local major minor patch
    IFS=. read -r major minor patch <<<"$1"
    printf '%d' "$((10#${major} * 1000000000000 + 10#${minor} * 1000000 + 10#${patch}))"
}

# Точный payload, тождество хоста и worker-а; read-only по отношению к стеку.
phase_payload() {
    local plog="$STATE_DIR/payload-$VER.log" session alog compat stable preflight_hash prev stable_prev
    session=$(installer_session)
    state_set log_payload "$plog"
    [[ -f $session/identity.facts && ! -L $session/identity.facts ]] \
        || finish failed_before_cutover 1 "the pinned pre-tag identity facts are missing"
    prev=$(sed -n 's/^hub_previous=//p' "$session/identity.facts" | head -1)
    [[ $prev =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
        || finish failed_before_cutover 1 "the pinned pre-tag identity names no installed version"
    if (( $(release_version_key "$prev") >= $(release_version_key 1.83.0) )); then
        alog="$STATE_DIR/compat-$VER.log"
        if ! scripts/deploy/installer.sh compat-build --session "$session" --version "$VER" --sha12 "$SHA12" \
            --origin "$SITE_ORIGIN_EFF" >"$alog" 2>&1; then
            finish failed_before_cutover 1 "the managed installer compatibility pin failed, see $alog"
        fi
        compat=$(sed -n 's/^compat_sha256=//p' "$alog" | head -1)
        [[ $compat =~ ^[0-9a-f]{64}$ ]] \
            || finish failed_before_cutover 1 "the managed compatibility pin is missing, see $alog"
        alog="$STATE_DIR/stable-$VER.log"
        if ! scripts/deploy/installer.sh stable --session "$session" --version "$VER" --sha12 "$SHA12" \
            --origin "$SITE_ORIGIN_EFF" --compat-sha256 "$compat" >"$alog" 2>&1; then
            finish failed_before_cutover 1 "the managed stable snapshot failed, see $alog"
        fi
        stable=$(sed -n 's/^stable_sha256=//p' "$alog" | head -1)
        [[ $stable =~ ^[0-9a-f]{64}$ ]] \
            || finish failed_before_cutover 1 "the managed stable snapshot is missing, see $alog"
        [[ -f $session/stable.facts && ! -L $session/stable.facts ]] \
            || finish failed_before_cutover 1 "the managed stable snapshot file is missing"
        stable_prev=$(sed -n 's/^hub_previous=//p' "$session/stable.facts" | head -1)
        [[ $stable_prev == "$prev" ]] \
            || finish failed_before_cutover 1 "the installed hub version moved since the pinned identity"
        if ! scripts/deploy/installer.sh stable-payload --dist "$DIST_ROOT/$SHA12" --session "$session" \
            --version "$VER" --sha12 "$SHA12" --origin "$SITE_ORIGIN_EFF" \
            --compat-sha256 "$compat" --stable-sha256 "$stable" >"$plog" 2>&1; then
            finish failed_before_cutover 1 "the managed installer payload pin failed, see $plog"
        fi
        preflight_hash=$(sed -n 's/^preflight_sha256=//p' "$plog" | head -1)
        [[ $preflight_hash =~ ^[0-9a-f]{64}$ ]] \
            || finish failed_before_cutover 1 "the managed preflight pin is missing, see $plog"
        [[ -f $session/preflight.facts && ! -L $session/preflight.facts \
            && $(sha256sum "$session/preflight.facts" | cut -d' ' -f1) == "$preflight_hash" ]] \
            || finish failed_before_cutover 1 "the managed preflight facts do not match the pinned hash"
        state_set_many compat_sha256 "$compat" stable_sha256 "$stable" preflight_sha256 "$preflight_hash"
        installer_facts "$plog"
        installer_facts "$session/preflight.facts"
    else
        if ! scripts/deploy/installer.sh preflight --dist "$DIST_ROOT/$SHA12" --version "$VER" --sha12 "$SHA12" \
            --session "$session" --origin "$SITE_ORIGIN_EFF" >"$plog" 2>&1; then
            finish failed_before_cutover 1 "the installer preflight failed, see $plog"
        fi
        installer_facts "$plog"
    fi
    [[ $(state_get payload_files) == "12" ]] \
        || finish failed_before_cutover 1 "the installer preflight did not pin exactly 12 publication files, see $plog"
    state_set installed_payload_files "$(state_get payload_files)"
    [[ $(state_get payload_manifest_sha256) =~ ^[0-9a-f]{64}$ ]] \
        || finish failed_before_cutover 1 "the payload manifest is not pinned, see $plog"
    [[ $(state_get ops_digest) =~ ^[0-9a-f]{64}$ ]] \
        || finish failed_before_cutover 1 "the hub operation baseline is not pinned, see $plog"
    phase_set payload "done"
}

phase_stage_installer() {
    local slog="$STATE_DIR/stage-installer-$VER.log" session prev compat stable preflight_hash alog window_sha baseline_sha
    session=$(installer_session)
    state_set log_stage-installer "$slog"
    if ! scripts/deploy/installer.sh stage --dist "$DIST_ROOT/$SHA12" --version "$VER" --sha12 "$SHA12" \
        --session "$session" >"$slog" 2>&1; then
        finish failed_before_cutover 1 "the installer payload staging failed, see $slog"
    fi
    installer_facts "$slog"
    [[ -n $(state_get stage_dir) ]] || finish failed_before_cutover 1 "the installer staging left no directory, see $slog"
    [[ $(state_get staged) == "yes" ]] || finish failed_before_cutover 1 "the installer staging is not confirmed, see $slog"
    [[ -f $session/preflight.facts && ! -L $session/preflight.facts ]] \
        || finish failed_before_cutover 1 "the installer preflight facts are missing for the maintenance mode decision"
    prev=$(sed -n 's/^hub_previous=//p' "$session/preflight.facts" | head -1)
    [[ $prev =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
        || finish failed_before_cutover 1 "the installer preflight names no installed version for maintenance"
    if (( $(release_version_key "$prev") >= $(release_version_key 1.83.0) )); then
        compat=$(state_get compat_sha256)
        stable=$(state_get stable_sha256)
        preflight_hash=$(state_get preflight_sha256)
        [[ $compat =~ ^[0-9a-f]{64}$ && $stable =~ ^[0-9a-f]{64}$ && $preflight_hash =~ ^[0-9a-f]{64}$ ]] \
            || finish failed_before_cutover 1 "the managed install has incomplete pinned evidence"
        [[ $(sha256sum "$session/preflight.facts" | cut -d' ' -f1) == "$preflight_hash" ]] \
            || finish failed_before_cutover 1 "the managed preflight facts changed before the window"
        [[ $(sed -n 's/^stable_sha256=//p' "$session/preflight.facts" | head -1) == "$stable" \
            && $(sed -n 's/^compat_sha256=//p' "$session/preflight.facts" | head -1) == "$compat" \
            && $(sed -n 's/^hub_previous=//p' "$session/preflight.facts" | head -1) == "$prev" ]] \
            || finish failed_before_cutover 1 "the managed preflight does not bind the expected pins"
        [[ -f $session/stable.facts && ! -L $session/stable.facts \
            && $(sha256sum "$session/stable.facts" | cut -d' ' -f1) == "$stable" ]] \
            || finish failed_before_cutover 1 "the managed stable snapshot changed before the window"
        alog="$STATE_DIR/window-$VER.log"
        state_set log_window "$alog"
        if ! scripts/deploy/installer.sh window --with-backup --dist "$DIST_ROOT/$SHA12" --session "$session" \
            --version "$VER" --sha12 "$SHA12" --origin "$SITE_ORIGIN_EFF" \
            --compat-sha256 "$compat" --stable-sha256 "$stable" >"$alog" 2>&1; then
            finish failed_before_cutover 1 "the managed installer window failed, see $alog"
        fi
        window_sha=$(sed -n 's/^window_sha256=//p' "$alog" | head -1)
        baseline_sha=$(sed -n 's/^baseline_sha256=//p' "$alog" | head -1)
        [[ $window_sha =~ ^[0-9a-f]{64}$ && $baseline_sha =~ ^[0-9a-f]{64}$ ]] \
            || finish failed_before_cutover 1 "the managed window named no pinned hashes, see $alog"
        [[ -f $session/window.facts && ! -L $session/window.facts \
            && $(sha256sum "$session/window.facts" | cut -d' ' -f1) == "$window_sha" ]] \
            || finish failed_before_cutover 1 "the managed window facts do not match the pinned hash"
        [[ -f $session/window.manifest && ! -L $session/window.manifest \
            && $(sha256sum "$session/window.manifest" | cut -d' ' -f1) == "$baseline_sha" ]] \
            || finish failed_before_cutover 1 "the managed window manifest does not match the pinned hash"
        state_set_many window_sha256 "$window_sha" baseline_sha256 "$baseline_sha"
        installer_facts "$alog"
    fi
    phase_set stage-installer "done"
}

# Общая оболочка двух независимых операций: сигнал откладывается только на вызов
# утилиты и запись его кода, чтобы --continue разбирал исход по записанному.
# Тело операции исполняется в подоболочке: отложенный сигнал безопасен только вокруг
# внешнего вызова и записи его кода без разбора $(...).
installer_operation_body() {
    local name=$1 slog=$2 rc=0 dispatched=no
    local prefix=${name%%-*}
    shift 2
    set +e
    ( "$@" ) >"$slog" 2>&1
    rc=$?
    set -e
    if grep -qx 'dispatched=yes' "$slog"; then dispatched=yes; fi
    state_set "${prefix}_exit" "$rc"
    state_set "${prefix}_dispatched" "$dispatched"
}

# Начало попытки: все поля исхода пишутся одной атомарной записью вместе с фазой.
# Иначе старый refused от прошлой попытки переживёт прерывание и разрешит повтор.
phase_start_operation() {
    local name=$1 prefix=${1%%-*} stamp slog=$2
    local -a pins=()
    if [[ $name == hub-update && ${SPLIT:-0} == 1 ]]; then
        pins=("${SPLIT_WINDOW_PINS[@]}")
        ((${#pins[@]})) || finish installer_unknown 1 "no verified split window for dispatch"
    fi
    stamp=$(ts)
    state_set_many "phase_$name" "started ${stamp}" \
        "${prefix}_status" "" "${prefix}_exit" "" "${prefix}_dispatched" no \
        "${prefix}_record" "" "${prefix}_update_exit" "" "log_$name" "$slog" "${pins[@]}"
    log "phase $name: started"
}

installer_operation() {
    local name=$1 slog=$2
    local prefix=${name%%-*}
    phase_start_operation "$name" "$slog"
    defer_signals
    ( installer_operation_body "$name" "$slog" "${@:3}" )
    exit_on_signals
    INSTALLER_RC=$(state_get "${prefix}_exit")
    INSTALLER_DISPATCHED=$(state_get "${prefix}_dispatched")
}

installer_maintenance_dir() {
    local session
    session=$(installer_session)
    if [[ ${SPLIT:-0} == 1 ]]; then
        printf '%s' "$STATE_DIR/installer-$VER/maintenance"
    else
        printf '%s' "$session"
    fi
}

installer_managed_maintenance() {
    local session stable prev state
    session=$(installer_session)
    state="$(installer_maintenance_dir)/maintenance-prepare.json"
    if [[ -f $state && ! -L $state ]]; then
        return 0
    fi
    stable="$session/stable.facts"
    [[ -f $stable && ! -L $stable ]] || return 1
    prev=$(sed -n 's/^hub_previous=//p' "$stable" | head -1)
    [[ $prev =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || return 1
    (( $(release_version_key "$prev") >= $(release_version_key 1.83.0) ))
}

installer_reconcile() {
    local session vlog rc=0
    local -a maint_args=()
    session=$(installer_session)
    vlog="$STATE_DIR/maintenance-reconcile-$VER.log"
    state_set log_maintenance "$vlog" || return 1
    if [[ ${SPLIT:-0} == 1 ]]; then
        maint_args=(--maintenance-dir "$STATE_DIR/installer-$VER/maintenance")
    fi
    scripts/deploy/installer.sh reconcile --dist "$DIST_ROOT/$SHA12" --version "$VER" --sha12 "$SHA12" \
        --session "$session" --origin "$SITE_ORIGIN_EFF" \
        --hub-record "$(state_get hub_record)" --worker-record "$(state_get worker_record)" \
        ${maint_args[@]+"${maint_args[@]}"} >"$vlog" 2>&1 || rc=$?
    if ((rc == 0)) && grep -qx 'reconciled=yes' "$vlog"; then
        return 0
    fi
    log "the maintenance reconciliation is incomplete (exit $rc); the hold remains and publication is withheld; see $vlog"
    return 1
}

phase_hub_update() {
    local st slog session rc dispatched status installer=scripts/deploy/installer.sh
    st=$(phase_status hub-update)
    session=$(installer_session)
    case "$st" in
        done)
            HUB_RECORD=$(state_get hub_record)
            return 0 ;;
        "")
            ;;
        refused)
            if [[ $(state_get hub_dispatched) == no && $(state_get hub_exit) == 2 \
                && -z $(state_get hub_record) && $(state_get hub_status) == refused ]]; then
                log "retrying the hub update after a freshly proven refusal before dispatch"
            else
                phase_set hub-update ambiguous
                finish installer_unknown 1 "the saved hub state says refused but does not prove a pre-dispatch refusal; nothing is repeated"
            fi ;;
        *)
            if [[ -z $(state_get hub_exit) ]]; then
                phase_set hub-update ambiguous
                finish installer_unknown 1 "the hub update was dispatched or may have been, but no exit was recorded; nothing is repeated, reconcile against the operation records and the stack by hand"
            fi
            if [[ $(state_get hub_exit) == 0 ]]; then
                local vlog="$STATE_DIR/hub-verify-$VER.log"
                if ( scripts/deploy/installer.sh hub-verify --dist "$DIST_ROOT/$SHA12" --version "$VER" --sha12 "$SHA12" \
                    --session "$session" >"$vlog" 2>&1 ); then
                    installer_facts "$vlog"
                    phase_set hub-update "done"
                    HUB_RECORD=$(state_get hub_record)
                    stop_if_signaled
                    return 0
                fi
                phase_set hub-update ambiguous
                finish installer_unknown 1 "the hub update returned 0 before the interruption, but its evidence does not verify; see $vlog and the operation records; nothing is repeated"
            fi
            case "$(state_get hub_exit)" in
                1) phase_set hub-update failed
                   finish installer_update_failed 1 "the hub update failed with exit 1; production is not rolled back by shell; reconcile by hand" ;;
                *) phase_set hub-update ambiguous
                   finish installer_unknown 1 "the hub update has interrupt-time exit $(state_get hub_exit); even a matching Done record is not safe to repeat" ;;
            esac
            ;;
    esac
    slog="$STATE_DIR/hub-update-$VER.log"
    if [[ ${SPLIT:-0} == 1 ]]; then
        slog="$session/hub-update.log"
        installer=split_installer
    fi
    local -a window_args=()
    local window_sha
    window_sha=$(state_get window_sha256)
    if [[ ${SPLIT:-0} != 1 && -n $window_sha ]]; then
        window_args=(--window-sha256 "$window_sha")
    fi
    installer_operation hub-update "$slog" "$installer" hub --dist "$DIST_ROOT/$SHA12" \
        --version "$VER" --sha12 "$SHA12" --session "$session" --origin "$SITE_ORIGIN_EFF" \
        ${window_args[@]+"${window_args[@]}"}
    rc=$INSTALLER_RC
    dispatched=$INSTALLER_DISPATCHED
    installer_facts "$slog"
    HUB_RECORD=$(state_get hub_record)
    case "$rc" in
        0)
            [[ $(state_get hub_update_exit) == 0 ]] \
                || finish installer_unknown 1 "the hub wrapper exited 0 but the utility exited $(state_get hub_update_exit); see $slog"
            [[ -n $HUB_RECORD ]] || finish installer_unknown 1 "the hub update reported success without a record id; see $slog"
            phase_set hub-update "done"
            stop_if_signaled ;;
        2)
            if [[ $dispatched == no ]]; then
                if [[ ${SPLIT:-0} == 1 ]]; then
                    local refusal_hash
                    refusal_hash=$(sha256sum "$slog" | cut -d' ' -f1)
                    state_set_many phase_hub-update "refused $(ts)" hub_status refused hub_refusal_sha256 "$refusal_hash"
                else
                    phase_set hub-update refused
                    state_set hub_status refused
                fi
                finish failed_before_cutover 1 "the hub update refused before dispatch, see $slog; nothing changed and --continue may retry after the cause is fixed"
            fi
            phase_set hub-update ambiguous
            state_set hub_status ambiguous
            finish installer_unknown 1 "the hub update refused after dispatch, see $slog; reconcile by hand"
            ;;
        1)
            phase_set hub-update failed
            state_set hub_status failed
            finish installer_update_failed 1 "the hub update failed after dispatch (exit 1), see $slog; never retried automatically, reconcile against the operation records"
            ;;
        *)
            phase_set hub-update ambiguous
            state_set hub_status ambiguous
            finish installer_unknown 1 "the hub update has no reliable outcome (exit $rc, dispatched $dispatched), see $slog; even a matching Done record does not make it safe to repeat"
            ;;
    esac
}

phase_worker_update() {
    local st slog session rc dispatched
    st=$(phase_status worker-update)
    session=$(installer_session)
    case "$st" in
        done)
            WORKER_RECORD=$(state_get worker_record)
            return 0 ;;
        "")
            ;;
        refused)
            if [[ $(state_get worker_dispatched) == no && $(state_get worker_exit) == 2 \
                && -z $(state_get worker_record) && $(state_get worker_status) == refused ]]; then
                log "retrying the worker update after a freshly proven refusal before dispatch"
            else
                phase_set worker-update ambiguous
                finish installer_unknown 1 "the saved worker state says refused but does not prove a pre-dispatch refusal; nothing is repeated"
            fi ;;
        *)
            if [[ -z $(state_get worker_exit) ]]; then
                phase_set worker-update ambiguous
                finish installer_unknown 1 "the worker update was dispatched or may have been, but no exit was recorded; nothing is repeated, reconcile by hand"
            fi
            if [[ $(state_get worker_exit) == 0 ]]; then
                local vlog="$STATE_DIR/worker-verify-$VER.log"
                if ( scripts/deploy/installer.sh worker-verify --dist "$DIST_ROOT/$SHA12" --version "$VER" --sha12 "$SHA12" \
                    --session "$session" >"$vlog" 2>&1 ); then
                    installer_facts "$vlog"
                    if installer_managed_maintenance && ! installer_reconcile; then
                        WORKER_RECORD=$(state_get worker_record)
                        finish installer_unknown 1 "the worker update is verified but maintenance reconciliation is incomplete; nothing is published; resolve the exact reconciliation and run --continue, it repeats no update, backup, handoff or dispatch"
                    fi
                    phase_set worker-update "done"
                    WORKER_RECORD=$(state_get worker_record)
                    stop_if_signaled
                    return 0
                fi
                phase_set worker-update ambiguous
                finish installer_unknown 1 "the worker update returned 0 before the interruption, but its evidence does not verify; see $vlog; nothing is repeated"
            fi
            case "$(state_get worker_exit)" in
                1) phase_set worker-update failed
                   finish installer_update_failed 1 "the worker update failed with exit 1; reconcile by hand" ;;
                *) phase_set worker-update ambiguous
                   finish installer_unknown 1 "the worker update has interrupt-time exit $(state_get worker_exit); even a matching Done record is not safe to repeat" ;;
            esac
            ;;
    esac
    slog="$STATE_DIR/worker-update-$VER.log"
    installer_operation worker-update "$slog" scripts/deploy/installer.sh worker --dist "$DIST_ROOT/$SHA12" \
        --version "$VER" --sha12 "$SHA12" --session "$session" --origin "$SITE_ORIGIN_EFF" \
        --hub-record "$(state_get hub_record)"
    rc=$INSTALLER_RC
    dispatched=$INSTALLER_DISPATCHED
    installer_facts "$slog"
    WORKER_RECORD=$(state_get worker_record)
    case "$rc" in
        0)
            [[ $(state_get worker_update_exit) == 0 ]] \
                || finish installer_unknown 1 "the worker wrapper exited 0 but the utility exited $(state_get worker_update_exit); see $slog"
            [[ -n $WORKER_RECORD ]] || finish installer_unknown 1 "the worker update reported success without a record id; see $slog"
            if installer_managed_maintenance && ! installer_reconcile; then
                finish installer_unknown 1 "the worker update is verified but maintenance reconciliation is incomplete; nothing is published; resolve the exact reconciliation and run --continue, it repeats no update, backup, handoff or dispatch"
            fi
            phase_set worker-update "done"
            stop_if_signaled ;;
        2)
            if [[ $dispatched == no ]]; then
                phase_set worker-update refused
                state_set worker_status refused
                finish failed_before_cutover 1 "the worker update refused before dispatch, see $slog; the hub is already updated and the worker was not changed; --continue may retry after the cause is fixed"
            fi
            phase_set worker-update ambiguous
            state_set worker_status ambiguous
            finish installer_unknown 1 "the worker update refused after dispatch, see $slog; reconcile by hand"
            ;;
        1)
            phase_set worker-update failed
            state_set worker_status failed
            finish installer_update_failed 1 "the worker update failed after dispatch (exit 1), see $slog; never retried automatically, reconcile against the operation records"
            ;;
        *)
            phase_set worker-update ambiguous
            state_set worker_status ambiguous
            finish installer_unknown 1 "the worker update has no reliable outcome (exit $rc, dispatched $dispatched), see $slog; even a matching Done record does not make it safe to repeat"
            ;;
    esac
}

# Негативная проверка без входа: --positive остаётся за оркестратором.
run_negative_proxy() {
    local plog=$1
    # Без сеанса: только origin. --positive/--installer остаются в чек-листе владельца.
    scripts/check-proxy.sh "$SITE_ORIGIN_EFF" >"$plog" 2>&1
}

installer_verify_live() {
    local session vlog
    local -a maint_args=()
    session=$(installer_session)
    vlog="$STATE_DIR/installer-live-$VER.log"
    if [[ ${SPLIT:-0} == 1 ]]; then
        maint_args=(--maintenance-dir "$STATE_DIR/installer-$VER/maintenance")
    fi
    scripts/deploy/installer.sh verify --dist "$DIST_ROOT/$SHA12" --version "$VER" --sha12 "$SHA12" \
        --session "$session" ${maint_args[@]+"${maint_args[@]}"} >"$vlog" 2>&1 || return 1
    scripts/deploy/installer.sh live --dist "$DIST_ROOT/$SHA12" --version "$VER" --sha12 "$SHA12" --session "$session" \
        --origin "$SITE_ORIGIN_EFF" --hub-record "$(state_get hub_record)" \
        --worker-record "$(state_get worker_record)" ${maint_args[@]+"${maint_args[@]}"} >>"$vlog" 2>&1
}

# Отказ репетиции только из переходных кодов (и без сигнала) — повторяемый.
rehearsal_transient() {
    local r=$1 code
    cutover_result_complete "$r" || return 1
    [[ -z $(kv "$r" signal) ]] || return 1
    [[ $(kv "$r" exit_code) =~ ^[01]$ ]] || return 1
    [[ -n $(kv "$r" fail_codes) ]] || return 1
    for code in $(kv "$r" fail_codes | tr ',' ' '); do
        [[ $TRANSIENT_CODES == *" $code "* ]] || return 1
    done
}

# --- ship: выбор пути (быстрый / с репетицией без vzdump / полный) --------------------

set_route() {
    ROUTE_PATH=$1
    ROUTE_REHEARSAL=$2
    ROUTE_VZDUMP=$3
    ROUTE_REASONS=$(one_line "$4")
    # Решение и всё, что его сопровождает (route_fallback, refused_fast), пишутся одной записью.
    state_set_many route_path "$ROUTE_PATH" route_rehearsal "$ROUTE_REHEARSAL" route_vzdump "$ROUTE_VZDUMP" \
        route_reasons "$ROUTE_REASONS" "${@:5}"
    log "release path: $ROUTE_PATH (rehearsal $ROUTE_REHEARSAL, vzdump $ROUTE_VZDUMP): $ROUTE_REASONS"
}
load_route() {
    ROUTE_PATH=$(state_get route_path)
    ROUTE_REHEARSAL=$(state_get route_rehearsal)
    ROUTE_VZDUMP=$(state_get route_vzdump)
    ROUTE_REASONS=$(state_get route_reasons)
}
# Путь решается по развёрнутому релизу, который читает fastpath.sh, и по git diff.
# Любая неясность (скрипт упал, вывод не разобран, пути и флаги не согласуются) — полный
# путь. Решение принимается один раз за запуск; до начала боевого прогона каждый
# запуск (и --continue) решает заново: развёрнутый релиз мог смениться.
decide_route() {
    local out="" path reh vz reasons
    [[ $ROUTE_DECIDED == 0 ]] || return 0
    ROUTE_DECIDED=1
    if [[ $(state_get route_fallback) == yes ]]; then
        load_route
        log "release path: $ROUTE_PATH (kept from the saved fallback to the full path): $ROUTE_REASONS"
        return 0
    fi
    if [[ $FORCE_FULL == 1 ]]; then
        set_route full run run "--full: the full path was asked for (rehearsal and vzdump)"
        return 0
    fi
    if ! out=$(scripts/deploy/fastpath.sh "$SHA12" --source "$repo" --dist "$DIST_ROOT"); then
        set_route full run run "fastpath.sh failed, the live release is unknown: full path"
        return 0
    fi
    path=$(printf '%s\n' "$out" | sed -n 's/^path=//p' | sed -n 1p)
    reh=$(printf '%s\n' "$out" | sed -n 's/^rehearsal=//p' | sed -n 1p)
    vz=$(printf '%s\n' "$out" | sed -n 's/^vzdump=//p' | sed -n 1p)
    reasons=$(printf '%s\n' "$out" | sed -n 's/^reasons=//p' | sed -n 1p)
    case "$path/$reh/$vz" in
        fast/skip/skip | rehearsed/run/skip | full/run/run) ;;
        *)
            set_route full run run "fastpath.sh output was not understood (path '$path', rehearsal '$reh', vzdump '$vz'): full path"
            return 0 ;;
    esac
    [[ -n $reasons ]] || reasons="fastpath.sh gave no reasons"
    set_route "$path" "$reh" "$vz" "$reasons"
}

run_rehearsal() {
    local n skip=()
    n=$(next_seq rehearsals rehearsal)
    REHEARSAL_RESULT="$STATE_DIR/rehearsal-$VER-$n.result"
    REHEARSAL_LOG="$STATE_DIR/rehearsal-$VER-$n.log"
    state_set rehearsal_result "$REHEARSAL_RESULT"
    state_set log_rehearsal "$REHEARSAL_LOG"
    log "rehearsal #$n: scripts/deploy/cutover.sh $SHA12 --rehearse (log $REHEARSAL_LOG)"
    REHEARSAL_RC=0
    [[ $ROUTE_VZDUMP != skip ]] || skip=(--skip-ct-backup)
    scripts/deploy/cutover.sh "$SHA12" --rehearse "${skip[@]}" --source "$repo" --dist "$DIST_ROOT" \
        --result "$REHEARSAL_RESULT" >"$REHEARSAL_LOG" 2>&1 || REHEARSAL_RC=$?
    state_set rehearsal_exit "$REHEARSAL_RC"
}

rehearsal_passed() {
    local r=$REHEARSAL_RESULT
    [[ $REHEARSAL_RC == 0 ]] && cutover_result_complete "$r" && [[ $(kv "$r" status) == pass ]] \
        && [[ $(kv "$r" exit_code) == 0 && -z $(kv "$r" signal) ]] && [[ $(kv "$r" soft_failures) == 0 ]] \
        && [[ -n $(kv "$r" token) ]]
}

phase_rehearsal() {
    local retried=0
    decide_route
    if [[ $ROUTE_REHEARSAL == skip ]]; then
        phase_set rehearsal skipped
        return 0
    fi
    phase_set rehearsal started
    run_rehearsal
    stop_if_signaled
    # cutover.sh сам пересчитал условия и не согласился пропустить vzdump: полный путь.
    if ! rehearsal_passed && [[ $ROUTE_VZDUMP == skip ]] && [[ $(kv "$REHEARSAL_RESULT" fail_codes) == fast_path_refused ]]; then
        set_route full run run "cutover.sh refused to skip the vzdump (fast_path_refused): the live release or the migrations differ from the decision; full path" \
            route_fallback yes
        run_rehearsal
        stop_if_signaled
    fi
    if ! rehearsal_passed; then
        REHEARSAL_CODES=$(kv "$REHEARSAL_RESULT" fail_codes)
        if rehearsal_transient "$REHEARSAL_RESULT"; then
            retried=1
            REHEARSAL_RETRIED=yes
            state_set retried_codes "$REHEARSAL_CODES"
            log "rehearsal failed only with transient codes ($REHEARSAL_CODES): one fresh rehearsal in $RETRY_DELAY s"
            sleep "$RETRY_DELAY"
            stop_if_signaled
            run_rehearsal
            stop_if_signaled
        fi
    fi
    if ! rehearsal_passed; then
        phase_set rehearsal failed
        REHEARSAL_CODES=$(kv "$REHEARSAL_RESULT" fail_codes)
        local why="rehearsal failed"
        if ! cutover_result_complete "$REHEARSAL_RESULT"; then
            why+=" without a complete result file (exit $REHEARSAL_RC)"
        else
            why+=": status $(kv "$REHEARSAL_RESULT" status), codes ${REHEARSAL_CODES:-none}, soft failures $(kv "$REHEARSAL_RESULT" soft_failures)"
            [[ -z $(kv "$REHEARSAL_RESULT" signal) ]] || why+=", signal $(kv "$REHEARSAL_RESULT" signal)"
        fi
        ((retried == 0)) || why+=" (after one retry)"
        finish failed_before_cutover 1 "$why; see $REHEARSAL_LOG"
    fi
    TOKEN=$(kv "$REHEARSAL_RESULT" token)
    log "rehearsal PASS: plan $(kv "$REHEARSAL_RESULT" plan), token valid until $(kv "$REHEARSAL_RESULT" token_valid_until)"
    phase_set rehearsal "done"
}

# Токен отвергнут до любой записи: срок или изменённый план.
token_rejected_before_writes() {
    local r=$1 code
    cutover_result_complete "$r" || return 1
    [[ $(kv "$r" status) == refused && $(kv "$r" phase) == token && -z $(kv "$r" signal) ]] || return 1
    [[ $(kv "$r" vzdump_done) == no && $(kv "$r" worker_stopped) == no ]] || return 1
    [[ -n $(kv "$r" fail_codes) ]] || return 1
    for code in $(kv "$r" fail_codes | tr ',' ' '); do
        [[ $TOKEN_CODES == *" $code "* ]] || return 1
    done
}

# Фаза execute записана как started, но результат её cutover — проверенный отказ быстрого пути до
# любой записи: переход в refused_fast (с решением о полном пути) допишется сейчас.
recover_proven_refusal() {
    local r
    [[ $(phase_status execute) == started ]] || return 0
    r=$(state_get cutover_result)
    [[ -n $r ]] || return 0
    if fast_rejected_before_writes "$r"; then
        log "the saved execute attempt is a proven pre-write refusal of the fast path ($r): recovered as refused_fast, full path"
        state_set_many route_path full route_rehearsal run route_vzdump run \
            route_reasons "recovered: cutover.sh refused the fast path before any write (see $r); full path" \
            route_fallback yes phase_execute "refused_fast $(ts)"
        return 0
    fi
    # Сигнал между концом боевого прогона и записью refused_token оставлял execute=started:
    # прод не тронут, но --continue считал прогон начатым и не повторял его.
    if token_rejected_before_writes "$r"; then
        log "the saved execute attempt is a proven pre-write token rejection ($r): recovered as refused_token, a fresh rehearsal follows"
        phase_set execute "refused_token"
    fi
}
# Отказ быстрого пути до любой записи: cutover.sh сам пересчитал условия и не согласился.
fast_rejected_before_writes() {
    local r=$1
    cutover_result_complete "$r" || return 1
    [[ $(kv "$r" status) == refused && $(kv "$r" phase) == eligibility && -z $(kv "$r" signal) ]] || return 1
    [[ $(kv "$r" vzdump_done) == no && $(kv "$r" worker_stopped) == no ]] || return 1
    [[ $(kv "$r" fail_codes) == fast_path_refused ]]
}

# Отказ боевого прогона на воротах чтения до любой записи: результат доказывает, что не
# было ни vzdump, ни остановки воркера, ни flip хаба, и сигнала нет. phase=preflight —
# та фаза, которую cutover.sh пишет для общего preflight и для ворот чтения (read_gates).
readgate_rejected_before_writes() {
    local r=$1
    cutover_result_complete "$r" || return 1
    [[ $(kv "$r" status) == refused && $(kv "$r" phase) == preflight && -z $(kv "$r" signal) ]] || return 1
    [[ $(kv "$r" vzdump_done) == no && $(kv "$r" worker_stopped) == no && $(kv "$r" hub_flipped) == no ]]
}

# --continue: доказанный отказ боевого прогона на воротах чтения повторяется свежей
# репетицией и боевым прогоном тем же путём. Лимит — READGATE_RETRY_LIMIT на выпуск.
retry_readgate_refusal() {
    local r n
    r=$(state_get cutover_result)
    n=$(state_get execute_readgate_retries)
    n=${n:-0}
    if ((n >= READGATE_RETRY_LIMIT)); then
        log "the real cutover refused at the read gates before any write ($r), and $n retries of $READGATE_RETRY_LIMIT are used up: not retried again"
        record_attempt continue_refused 1 "the real cutover refused at the read gates before any write and $n retries of $READGATE_RETRY_LIMIT are used up; production unchanged, nothing published"
        exit "$FINISH_CODE"
    fi
    n=$((n + 1))
    # Путь выбран до первого боевого прогона: повтор идёт тем же путём, fastpath заново не спрашивается.
    case "$ROUTE_PATH" in
        fast | rehearsed | full) ROUTE_DECIDED=1 ;;
    esac
    state_set_many execute_readgate_retries "$n" phase_execute "refused_readgate $(ts)"
    log "the saved execute attempt refused at the read gates before any write ($r): retry $n of $READGATE_RETRY_LIMIT, a fresh rehearsal then the real run on the $ROUTE_PATH path"
}

run_execute() {
    local n rc=0 args=() note
    n=$(next_seq executes cutover)
    CUTOVER_RESULT="$STATE_DIR/cutover-$VER-$n.result"
    CUTOVER_LOG="$STATE_DIR/cutover-$VER-$n.log"
    if [[ $ROUTE_PATH == fast ]]; then
        args=(--fast)
        note="real cutover (fast path, no token): scripts/deploy/cutover.sh --execute $SHA12 --fast (log $CUTOVER_LOG)"
    else
        args=(--confirm "$TOKEN")
        [[ $ROUTE_VZDUMP != skip ]] || args+=(--skip-ct-backup)
        note="real cutover: scripts/deploy/cutover.sh --execute $SHA12 --confirm <rehearsal token>${ROUTE_VZDUMP:+ (vzdump $ROUTE_VZDUMP)} (log $CUTOVER_LOG)"
    fi
    # Сигнал откладывается, пока не записаны и начало, и код выхода боевого прогона: по ним
    # --continue разбирает его исход.
    defer_signals
    # Фаза отмечается начатой ДО запуска: после этого --continue её не повторит.
    (state_set cutover_result "$CUTOVER_RESULT"; state_set log_cutover "$CUTOVER_LOG"; phase_set execute started; log "$note")
    scripts/deploy/cutover.sh --execute "$SHA12" "${args[@]}" --source "$repo" --dist "$DIST_ROOT" \
        --result "$CUTOVER_RESULT" >"$CUTOVER_LOG" 2>&1 || rc=$?
    (state_set execute_exit "$rc"; log "cutover exited $rc")
    exit_on_signals
    CUTOVER_RC=$rc
}

# Боевой прогон завершён чисто, только если согласны все признаки: статус done,
# exit_code=0 в файле, настоящий код выхода процесса 0 и пустой signal.
# Иначе — пусто (согласовано) или описание расхождения.
cutover_inconsistency() {
    local r=$1 rc=$2
    [[ $(kv "$r" status) == "done" && $(kv "$r" exit_code) == 0 && $rc == 0 && -z $(kv "$r" signal) ]] && return 0
    printf 'status %s, exit_code %s, process exit %s, signal %s' \
        "$(kv "$r" status)" "$(kv "$r" exit_code)" "${rc:-unknown}" "$(kv "$r" signal)"
}

phase_execute() {
    local r status token_retry=0 fast_retry=0
    while :; do
        run_execute
        r=$CUTOVER_RESULT
        if ((fast_retry == 0)) && fast_rejected_before_writes "$r"; then
            fast_retry=1
            log "cutover.sh refused the $ROUTE_PATH path before any write: one fresh full rehearsal, then the real run"
            # Доказанный отказ до записи и решение «полный путь» сохраняются ОДНОЙ записью: --continue
            # после прерванного возврата начинает со свежей полной репетиции, не с боевого прогона.
            set_route full run run "cutover.sh refused the $ROUTE_PATH path before any write (was: $ROUTE_REASONS); full path" \
                route_fallback yes phase_execute "refused_fast $(ts)"
            log "phase execute: refused_fast"
            phase_rehearsal
            check_pin
            continue
        fi
        if ((token_retry == 0)) && token_rejected_before_writes "$r"; then
            token_retry=1
            log "the token was rejected before any write ($(kv "$r" fail_codes)): one fresh rehearsal, then the real run"
            phase_set execute "refused_token"
            phase_rehearsal
            check_pin
            continue
        fi
        break
    done
    if ! cutover_result_complete "$r"; then
        phase_set execute unknown
        finish cutover_unknown 1 "the real cutover left no complete result file ($r): read $CUTOVER_LOG; the cutover is never re-run"
    fi
    status=$(kv "$r" status)
    case "$status" in
        "done")
            local bad
            bad=$(cutover_inconsistency "$r" "$CUTOVER_RC")
            if [[ -n $bad ]]; then
                phase_set execute inconsistent
                finish stopped_before_publish 1 "the real cutover result is inconsistent ($bad): production may be on $SHA12, nothing published; read $CUTOVER_LOG and the STOP block, if any"
            fi
            phase_set execute "done" ;;
        stop_and_report)
            phase_set execute stop_and_report
            finish stop_and_report 1 "cutover STOP-AND-REPORT after the hub flip (block $(kv "$r" stop_block)); nothing published" ;;
        failed_before_flip)
            phase_set execute failed_before_flip
            finish failed_before_flip 1 "cutover failed before the hub flip (recovery $(kv "$r" recovery), codes $(kv "$r" fail_codes)); nothing published" ;;
        refused)
            phase_set execute refused
            finish failed_before_cutover 1 "the real cutover refused before any write (codes $(kv "$r" fail_codes)); production unchanged, nothing published" ;;
        *)
            phase_set execute unknown
            finish cutover_unknown 1 "unexpected cutover status '$status' in $r" ;;
    esac
}

phase_proxy() {
    local plog="$STATE_DIR/check-proxy-$VER.log"
    state_set log_proxy "$plog"
    # Только проверки без сеанса: --positive шлёт владельцу push о входе.
    if run_negative_proxy "$plog"; then
        PROXY_CHECK=pass
        phase_set proxy "done"
    else
        PROXY_CHECK=fail
        phase_set proxy failed
    fi
}

phase_publish() {
    local r=$CUTOVER_RESULT plog="$STATE_DIR/publish-$VER.log" rc=0 fresh="$STATE_DIR/check-proxy-publish-$VER.log"
    if [[ ${BACKEND:-native} == installer ]]; then
        dist_ok || finish stopped_before_publish 1 "the pinned dist of $SHA12 no longer verifies (source, SHA256SUMS); publication withheld"
        [[ -n $(state_get hub_record) && -n $(state_get worker_record) ]] \
            || finish stopped_before_publish 1 "the installer operation records are missing; publication withheld"
        if ! installer_verify_live; then
            phase_set publish withheld
            finish stopped_before_publish 1 "the installer evidence or the payload changed after the update, see $STATE_DIR/installer-live-$VER.log; publication withheld"
        fi
        if ! run_negative_proxy "$fresh"; then
            PROXY_CHECK=fail
            phase_set publish withheld
            finish stopped_before_publish 1 "the negative proxy check failed again right before publication, see $fresh; publication withheld"
        fi
        PROXY_CHECK=pass
    else
        if [[ $(kv "$r" soft_failures) != 0 ]]; then
            phase_set publish withheld
            finish stopped_before_publish 1 "cutover done with soft failures $(kv "$r" soft_failures) ($(kv "$r" soft_by_kind)); publication withheld until reviewed (then scripts/publish-release.sh $TAG by hand)"
        fi
        if [[ $PROXY_CHECK != pass ]]; then
            phase_set publish withheld
            finish stopped_before_publish 1 "check-proxy.sh failed after the cutover, see $(state_get log_proxy); publication withheld"
        fi
    fi
    state_set log_publish "$plog"
    phase_set publish started
    # Сигнал откладывается, пока не записано, что релиз опубликован.
    defer_signals
    scripts/publish-release.sh "$TAG" >"$plog" 2>&1 || rc=$?
    if ((rc == 0)); then
        PUBLISHED=yes
        (phase_set publish "done")
    fi
    exit_on_signals
    if ((rc != 0)); then
        phase_set publish failed
        finish publish_failed 1 "scripts/publish-release.sh failed (publication may be partial), see $plog; it is re-entrant: --continue"
    fi
}

# После начала боевого прогона --continue только дочитывает его итог.
resume_after_execute() {
    local r
    r=$(state_get cutover_result)
    CUTOVER_RESULT=$r
    CUTOVER_LOG=$(state_get log_cutover)
    REHEARSAL_RESULT=$(state_get rehearsal_result)
    REHEARSAL_LOG=$(state_get log_rehearsal)
    load_route
    if ! cutover_result_complete "$r" || [[ $(kv "$r" status) != "done" ]] \
        || [[ -n $(cutover_inconsistency "$r" "$(state_get execute_exit)") ]]; then
        log "the real cutover already ran (phase execute: $(state_get phase_execute)); it is never re-run"
        local why
        if cutover_result_complete "$r"; then
            why="cutover status $(kv "$r" status), process exit $(state_get execute_exit); $(cutover_inconsistency "$r" "$(state_get execute_exit)"); STOP block: $(kv "$r" stop_block)"
        else
            why="no complete cutover result ($r): read $CUTOVER_LOG and check whether cutover.sh still runs"
        fi
        log "$why"
        record_attempt continue_refused 1 "the real cutover already ran and is not done cleanly ($why); it is never re-run, nothing published"
        exit "$FINISH_CODE"
    fi
    [[ $(phase_status execute) == "done" ]] || phase_set execute "done"
    log "the real cutover is done ($r): resuming check-proxy, publication, latest and the journal"
}

ship() {
    local p
    VER=$1
    TAG="v$VER"
    STATE_DIR=${CANTERLOT_RELEASE_DIR:-$repo/.superpowers/deploy}
    GATE_DIR=${CANTERLOT_GATE_DIR:-$repo/.superpowers/gate}
    DIST_ROOT=${CANTERLOT_DIST_ROOT:-$repo/.superpowers/deploy/dist}
    RETRY_DELAY=${RELEASE_RETRY_DELAY:-120}
    MIN_FREE_MB=${RELEASE_MIN_FREE_MB:-10240}
    mkdir -p "$STATE_DIR"
    STATE="$STATE_DIR/release-$VER.state"
    RESULT="$STATE_DIR/release-$VER.result"
    LOG="$STATE_DIR/release-$VER.log"
    JOURNAL="$STATE_DIR/pilot-deploy-log.md"
    INSTALLER_SESSION="$STATE_DIR/installer-$VER"
    # Ход — и в терминал, и в лог; отвалившийся терминал не останавливает запись в лог.
    # tee не должен умирать от сигнала всей группе (Ctrl-C, kill -TERM -<pgid>): иначе
    # первая же запись обработчика EXIT уходит в трубу без читателя. Игнор переживает exec,
    # а pid после него — по-прежнему pid самого tee (для restore_log_streams).
    exec > >(trap '' INT TERM HUP; exec tee -a --output-error=warn "$LOG") 2>&1
    TEE_PID=$!
    trap on_exit EXIT
    # Сигнал — выход с итогом interrupted; отложен он только на боевом прогоне и публикации.
    exit_on_signals
    # Отвалившийся терминал выпуск не останавливает (запуск в фоне).
    trap '' HUP
    new_attempt || { log "cannot create an attempt result in $STATE_DIR"; exit 4; }
    log "release.sh ship $VER$([[ $CONTINUE == 1 ]] && echo ' --continue') attempt $ATTEMPT (pid $$, log $LOG, result $ATTEMPT_RESULT)"
    # Выпуск один на чекаут. Блокировку наследуют дети: пока жив cutover.sh,
    # даже после гибели release.sh, второй запуск её не получит.
    exec 9>>"$STATE_DIR/release.lock"
    if ! flock -n 9; then
        log "another scripts/release.sh holds $STATE_DIR/release.lock: not starting"
        [[ ! -f $STATE ]] || report_state
        record_attempt blocked 3 "another scripts/release.sh holds $STATE_DIR/release.lock"
        exit "$FINISH_CODE"
    fi
    if [[ -f $STATE ]]; then
        if [[ $(state_get mode) == split ]]; then
            log "the saved state $STATE belongs to the split prebuild/stage/activate path: legacy ship is refused"
            record_attempt refused 2 "the state $STATE records mode=split; use scripts/release.sh stage/activate with --continue, not legacy ship"
            exit "$FINISH_CODE"
        fi
        if [[ $CONTINUE == 0 ]]; then
            report_state
            record_attempt state_exists 3 "a saved release state exists ($STATE): resume with --continue"
            exit "$FINISH_CODE"
        fi
        SHA=$(state_get sha)
        if ! [[ $SHA =~ ^[0-9a-f]{40}$ ]]; then
            log "state $STATE has no pinned sha"
            record_attempt refused 2 "state $STATE has no pinned sha"
            exit "$FINISH_CODE"
        fi
    elif [[ $CONTINUE == 1 ]]; then
        log "no saved state $STATE: nothing to continue (run without --continue)"
        record_attempt refused 2 "no saved state $STATE: nothing to continue"
        exit "$FINISH_CODE"
    fi
    [[ ! -f $STATE ]] || [[ $(state_get route_forced) != yes ]] || FORCE_FULL=1
    preconditions
    # Backend закреплён до тега: состояние прошлой попытки с другим backend уже
    # отвергнуто в preconditions, новый ship пишет его вместе с sha.
    set_phases
    RUN_STARTED=1
    STARTED_AT=$(ts)
    if [[ -z $SHA ]]; then
        SHA=$(git rev-parse HEAD)
        # Одной записью: сигнал между ключами оставил бы состояние без sha, с которым
        # --continue отказывает.
        state_set_many format 1 version "$VER" tag "$TAG" sha "$SHA" backend "$BACKEND" started_at "$STARTED_AT"
        log "pinned $SHA in $STATE (backend $BACKEND)"
    fi
    SHA12=${SHA:0:12}
    if [[ ${BACKEND} == installer ]]; then
        # Нативный выбор пути и восстановление к принятому хосту не относятся: ветка
        # стоит до них, а не после.
        :
    else
        if [[ $FORCE_FULL == 1 ]]; then state_set route_forced yes; fi
        load_route
        # Остаток краха старой схемы (execute=started при сохранённом проверенном отказе): восстановить.
        recover_proven_refusal
        # Отказ до записи (refused_fast, refused_token, refused_readgate) боевым прогоном не
        # считается: дальше идёт свежая репетиция. Всё остальное, начавшее боевой прогон, не
        # повторяется никогда.
        case "$(phase_status execute)" in
            '' | refused_fast | refused_token | refused_readgate) ;;
            refused)
                if readgate_rejected_before_writes "$(state_get cutover_result)"; then
                    retry_readgate_refusal
                else
                    resume_after_execute
                fi ;;
            *) resume_after_execute ;;
        esac
    fi
    if [[ $(phase_status proxy) == "done" ]]; then PROXY_CHECK=pass; fi
    if [[ $(phase_status publish) == "done" ]]; then PUBLISHED=yes; fi
    for p in "${PHASES[@]}"; do
        # Вход в реестр живёт не дольше фазы, которой он нужен: во время боевого прогона
        # его на диске нет.
        registry_close
        CURRENT_PHASE=$p
        stop_if_signaled
        case "$p" in
            journal) break ;;
            rehearsal | execute)
                # Пока боевой прогон не начат, репетиция каждый раз свежая (токен 2 ч).
                if [[ $(phase_status execute) == "done" ]]; then continue; fi ;;
            *)
                if [[ $(phase_status "$p") == "done" ]]; then
                    log "phase $p: already done"
                    # --continue не верит тегам: пока latest не переведён, отправленные
                    # образы сверяются с реестром.
                    [[ $p != push-images || $(phase_status promote) == "done" ]] || verify_remote_digests
                    continue
                fi ;;
        esac
        check_pin
        "phase_${p//-/_}"
    done
    CURRENT_PHASE=journal
    if [[ ${BACKEND} == installer ]]; then
        finish "done" 0 "hub ${SHA12} and worker on $VER updated by the installer, check-proxy passed, $TAG published, compose images $VER are latest"
    else
        finish "done" 0 "hub, worker and PWA on $SHA12, check-proxy passed, $TAG published, compose images $VER are latest"
    fi
}

case "${1:-}" in
    prepare)
        [[ $# == 2 ]] || usage
        prepare "$2" ;;
    ship)
        [[ $# -ge 2 && $# -le 4 ]] || usage
        [[ ${2:-} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || usage
        ship_ver=$2
        shift 2
        for ship_arg in "$@"; do
            case "$ship_arg" in
                --continue) CONTINUE=1 ;;
                --full) FORCE_FULL=1 ;;
                *) usage ;;
            esac
        done
        ship "$ship_ver" ;;
    prebuild | validate | stage | activate)
        [[ $# -ge 2 ]] || usage
        [[ ${2:-} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || usage
        # shellcheck disable=SC1091 # путь к библиотеке задаётся рабочей копией
        source "$driver/scripts/deploy/release-split.sh"
        split_cmd=$1
        split_ver=$2
        shift 2
        split_main "$split_cmd" "$split_ver" "$@" ;;
    *) usage ;;
esac
