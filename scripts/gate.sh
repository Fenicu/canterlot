#!/usr/bin/env bash
# Полный гейт перед выпуском. Заменяет частный /tmp/gate/run.sh и гоняет веб
# ровно один раз:
#   Сначала проверяет оба lock-файла по опубликованным предупреждениям OSV.
#   1. npm ci в web/ — один раз на весь прогон;
#   2. scripts/check.sh --all --no-web — версия, fmt, clippy, nextest, речь;
#   3. scripts/check-web.sh — вся веб-половина (статические проверки, vitest,
#      сборка PWA, vitest.build и прокрутка в Chromium).
#
#   scripts/gate.sh                  полный гейт с аттестацией .superpowers/gate/<full sha>.ok;
#                                    по умолчанию --runner prefer: первый доступный раннер,
#                                    иначе эта VM
#   scripts/gate.sh --rerun-failed   перезапустить только то, что упало на этом же коммите
#   scripts/gate.sh --stress         добавить нагрузочный профиль nextest (stress) в прогон;
#                                    без флага он идёт сам при версии X.Y.0, а патч-выпуски
#                                    его пропускают
#   scripts/gate.sh --no-attest      гейт без аттестации (нужен, если рабочая копия грязная)
#   scripts/gate.sh --runner prefer|local|auto|<машина>
#                                    prefer (по умолчанию) — первый доступный статический
#                                    раннер из конфига воркера, иначе эта VM; local — на этой
#                                    VM; auto или имя машины — на раннере через
#                                    canterlot-worker job run (см. «Гейт на раннере»)
#   scripts/gate.sh --from-job <id>  ничего не гоняет: пишет аттестацию по собранным результатам
#                                    гейта раннера, запущенного через job_run из сессии агента
#                                    (см. «Аттестация по задаче»); с другими ключами не сочетается
#   scripts/gate.sh --help
#
# Обычный прогон пишет в .superpowers/gate/<sha8>/ логи, сводку и состояние state.tsv
# (коды шагов, идентичности упавших тестов). --rerun-failed читает состояние предыдущего
# завершённого прогона того же HEAD: прошедшие шаги не трогает, упавшие по тестам шаги
# перезапускает только на этих тестах, упавшие не по тестам — целиком. Каждый тест можно
# перезапустить не более одного раза на коммит; повторное падение — настоящий провал.
# Перезапуск с аттестацией принимает только состояние прохода на чистом дереве (tree=clean).
# Гейт берёт одну аренду gate на весь прогон (scripts/lease.sh). Переменные:
#   CANTERLOT_TEST_PG_PORT  порт тестовой PostgreSQL (по умолчанию 55441);
#   CANTERLOT_WORKER_BIN    бинарник воркера для аренды (по умолчанию установка
#                           воркера в $HOME/.local/opt/canterlot/current/bin);
#   CANTERLOT_GATE_TMPDIR   временный каталог гейта; по умолчанию локальный гейт берёт
#                           свой каталог /dev/shm/cg-XXXXXX, иначе /tmp (см. «временный
#                           каталог в памяти»); путь должен быть коротким: сокет
#                           исполнения не влезает в SUN_LEN при длинном пути;
#   CANTERLOT_GATE_SHM      корень каталога в памяти (по умолчанию /dev/shm; шов для тестов);
#   CANTERLOT_NO_LEASE=1    идти без аренды (отладка).
#   CANTERLOT_WORKER_CONFIG конфиг воркера для prefer и --from-job (по умолчанию
#                           $HOME/.config/canterlot/worker.toml);
#   CANTERLOT_GATE_RUNNER_PROBE
#                           команда пробы доступности раннера: ей передаётся ssh-алиас,
#                           код 0 означает доступен. Пусто — настоящий ssh; шов только
#                           для тестов, гейт всё равно идёт через настоящего воркера.
#
# Аттестация пишется только при полном успехе, чистой рабочей копии и неизменном HEAD:
# release.sh ship принимает только аттестацию ровно того коммита, который выкатывает.
#
# Гейт на раннере (--runner prefer|auto|<машина>). Нужна чистая рабочая копия: на раннер
# уходит ровно полный sha HEAD. prefer читает [[runners.ssh]] из конфига воркера и идёт
# на первого доступного статического раннера (проба ssh -o BatchMode=yes -o ConnectTimeout=5
# <ssh> true, через шов CANTERLOT_GATE_RUNNER_PROBE); облако prefer не выбирает — оно стоит
# денег. Нет конфига, записей или доступных раннеров — обычный гейт на этой VM. auto и явное
# имя машины сохраняют прежний смысл. Метка ядра kernel-6.12 больше не требуется. Скрипт зовёт
#   canterlot-worker job run --machine <значение> --lease gate --source <repo>@<sha> \
#       --output .gate-out --wait -- scripts/gate/runner-gate.sh <sha>
# носитель кладёт этот коммит в чистую рабочую копию на раннере, scripts/gate/runner-gate.sh
# гоняет в ней контейнерный гейт (те же шаги, что и здесь), а результат
# (.gate-out/result.txt и state.tsv) возвращается в каталог результатов задачи на этой VM.
# Аттестацию .superpowers/gate/<full sha>.ok в прежнем формате плюс строка runner=<машина,
# как её назвал раннер> гейт пишет сам, только если result.txt называет этот sha, каждый шаг
# вышел с 0, код задачи 0, а HEAD не сместился и дерево осталось чистым. Рабочий гейт на
# раннере берёт аренду gate на самом раннере (--lease gate), а не на этой VM.
# Отмены у `job run` нет: Ctrl-C останавливает только ожидание, задача на раннере
# продолжает работать. Скрипт называет её идентификатор; отменить её можно в PWA.
# --rerun-failed с явным --runner auto|<машина> не поддерживается. С prefer перезапуск идёт
# локально, если на этом коммите есть локальное состояние; без него — полный гейт через prefer.
#
# Аттестация по задаче (--from-job). `job run` из сессии агента отказывает, поэтому сессия сама
# ставит задачу MCP-инструментом job_run (shell «scripts/gate/runner-gate.sh <sha>», source на
# этот коммит, outputs .gate-out, без env), а после неё зовёт --from-job <id задачи>. Скрипт
# берёт <data_dir>/job-outputs/<id>/.gate-out (data_dir — из конфига воркера), копирует его в
# .superpowers/gate/<sha8>/runner/ и пишет аттестацию с source=job и job=<id>, если проходят
# те же проверки результата, что у --runner, и раннер назван. Код выхода задачи, её команду и
# env скрипту прочитать нечем, поэтому они не проверяются: это защита от ошибок, а не от
# нечестного процесса под тем же пользователем (он и без того может записать .ok сам).
# --job-outputs <каталог> подменяет <data_dir>/job-outputs; это шов тестов (test_seams=1).
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
original_args=("$@")

usage() {
    echo 'Использование: scripts/gate.sh [--rerun-failed] [--stress] [--no-attest] [--runner prefer|local|auto|<машина>]'
    echo '              scripts/gate.sh --from-job <id задачи>'
}

attest=1
rerun=0
want_stress=0
runner=prefer
runner_given=0
from_job_given=0
from_job=""
job_outputs_override=""
while (($#)); do
    case "$1" in
        --no-attest) attest=0 ;;
        --rerun-failed) rerun=1 ;;
        --stress) want_stress=1 ;;
        --runner)
            [[ $# -ge 2 ]] || { usage >&2; exit 2; }
            runner=$2
            runner_given=1
            shift
            ;;
        --runner=*) runner=${1#--runner=}; runner_given=1 ;;
        --from-job)
            [[ $# -ge 2 ]] || { usage >&2; exit 2; }
            from_job=$2
            from_job_given=1
            shift
            ;;
        --from-job=*) from_job=${1#--from-job=}; from_job_given=1 ;;
        --job-outputs)
            [[ $# -ge 2 && -n "$2" ]] || { usage >&2; exit 2; }
            job_outputs_override=$2
            shift
            ;;
        --job-outputs=?*) job_outputs_override=${1#--job-outputs=} ;;
        --help | -h) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
    shift
done
if [[ "$runner" != local && "$runner" != prefer && ! "$runner" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
    printf 'гейт: --runner: ожидается prefer, local, auto или имя машины, а не «%s»\n' "$runner" >&2
    exit 2
fi
if ((from_job_given)); then
    if ((rerun || want_stress || !attest || runner_given)); then
        echo 'гейт: --from-job ничего не гоняет и не сочетается с --rerun-failed, --stress, --no-attest и --runner' >&2
        exit 2
    fi
    # Идентификатор становится частью пути: только UUID.
    if [[ ! "$from_job" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]]; then
        printf 'гейт: --from-job: ожидается идентификатор задачи (UUID), а не «%s»\n' "$from_job" >&2
        exit 2
    fi
elif [[ -n "$job_outputs_override" ]]; then
    echo 'гейт: --job-outputs работает только вместе с --from-job' >&2
    exit 2
fi
if [[ "$runner" != local && "$runner" != prefer ]] && ((rerun)); then
    printf 'гейт: --rerun-failed не поддерживается вместе с --runner auto|<машина> (v1): гейт на раннере идёт целиком; уберите --rerun-failed или --runner\n' >&2
    exit 2
fi

# Значения частного скрипта остаются умолчаниями и перекрываются окружением.
export CANTERLOT_WORKER_BIN="${CANTERLOT_WORKER_BIN:-$HOME/.local/opt/canterlot/current/bin/canterlot-worker}"
export CANTERLOT_TEST_PG_PORT="${CANTERLOT_TEST_PG_PORT:-55441}"
# Сокет исполнения — <TMPDIR>/canterlot/<uuid>.sock, а supervisor::ipc отвергает
# путь длиннее 107 байт: длинный TMPDIR сессии роняет тесты хаба, супервизоров и
# адаптеров. До аренды и для гейта на раннере берём короткий /tmp; локальный гейт после
# аренды переходит в каталог в памяти (ниже); свой путь — в CANTERLOT_GATE_TMPDIR.
export TMPDIR="${CANTERLOT_GATE_TMPDIR:-/tmp}"

# Тестовые швы: подмена шагов и выбора наборов выката. В обычном прогоне пусто;
# они используются только scripts/gate/test.sh, чтобы гонять гейт без сети.
step_npm="${CANTERLOT_GATE_STEP_NPM:-}"
step_check="${CANTERLOT_GATE_STEP_CHECK:-}"
step_deploy="${CANTERLOT_GATE_STEP_DEPLOY:-}"
step_web="${CANTERLOT_GATE_STEP_WEB:-}"
step_stress="${CANTERLOT_GATE_STEP_STRESS:-}"
step_needed="${CANTERLOT_GATE_DEPLOY_NEEDED:-}"
step_release_build="${CANTERLOT_GATE_STEP_RELEASE_BUILD:-}"
step_release_needed="${CANTERLOT_GATE_RELEASE_BUILD_NEEDED:-}"
# Конфиг воркера: из него prefer берёт раннеры, а --from-job — data_dir.
worker_config="${CANTERLOT_WORKER_CONFIG:-$HOME/.config/canterlot/worker.toml}"
# Подменённый шаг — уже не доказательство качества: такой прогон не имеет права
# дать аттестацию, которую примет release.sh. Метка живёт и в состоянии, чтобы
# перезапуск не «отмыл» швы, использованные в первом прогоне.
seams_active=0
for seam in "$step_npm" "$step_check" "$step_deploy" "$step_web" "$step_stress" "$step_needed" \
    "$step_release_build" "$step_release_needed"; do
    [[ -n "$seam" ]] && seams_active=1
done
if ((seams_active)); then
    printf 'ВНИМАНИЕ: включены тестовые швы CANTERLOT_GATE_STEP_* / CANTERLOT_GATE_DEPLOY_NEEDED: это НЕ настоящий гейт; аттестация получит test_seams=1 и будет отклонена release.sh\n' >&2
fi

# Версия выпуска решает, нужен ли нагрузочный профиль: X.Y.0 — минорный или мажорный
# выпуск, X.Y.Z с Z>0 — патч, и он профиль не гоняет. --stress включает его явно.
workspace_version() {
    [[ -f Cargo.toml ]] || return 0
    sed -n 's/^version = "\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)"$/\1/p' Cargo.toml | head -n 1
}
stress_needed=0
if ((want_stress)); then
    stress_needed=1
elif [[ "$(workspace_version)" =~ ^[0-9]+\.[0-9]+\.0$ ]]; then
    stress_needed=1
fi
# Явный --stress уходит и на раннер; версию там читает уже его рабочая копия.
runner_extra=()
((want_stress)) && runner_extra+=(--stress)

die() { printf 'гейт: %s\n' "$*" >&2; exit 1; }

clean_tree() {
    # git status может упасть (битый индекс, отказ safe.directory): пустой вывод
    # тогда ничего не значит, поэтому проверка обязана провалиться, а не пройти.
    local out
    out=$(git status --porcelain) || return 1
    [[ -z "$out" ]]
}

# --- гейт на раннере ---------------------------------------------------------------
# Идёт мимо аренды этой VM и мимо шагов ниже: всё делает scripts/gate/runner-gate.sh на
# раннере. Здесь только отправка, ожидание и проверка собранного результата.
rj_err=""
rj_fifo=""
rj_note() { printf 'гейт: %s\n' "$*" >&2; }

# Задача на раннере переживает этот скрипт: у `job run` нет отмены.
runner_interrupted() {
    local code=$1 id=""
    [[ -z "$rj_fifo" ]] || rm -f "$rj_fifo"
    [[ -f "$rj_err" ]] && id=$(sed -n 's/^canterlot job: \([0-9a-f-]\{36\}\) accepted$/\1/p' "$rj_err" | head -n 1)
    printf '\nгейт: прерван. Задача%s на раннере продолжает работать: у canterlot-worker job run нет отмены. Отмените её в PWA (карточка задачи) или дождитесь конца; результат останется в каталоге результатов воркера.\n' \
        "${id:+ $id}" >&2
    exit "$code"
}

# Значение ключа в state.tsv раннера (первое вхождение).
# Для кода шага важна единственность записи. Первое совпадение может
# скрыть второй, неуспешный результат того же шага.
unique_state_value() {
    awk -F '\t' -v k="$2" '$1==k{n++;v=$2} END{if(n==1)print v}' "$1"
}
runner_state() { awk -F '\t' -v k="$2" '$1==k{print $2;exit}' "$1"; }

# Веб-шаг печатает список только после проверки отчёта Playwright. При импорте
# и повторе сверяем его с состоянием и сводкой того же прохода.
scroll_cases=$(paste -sd, scripts/gate/scroll-cases.txt)
[[ -n "$scroll_cases" ]] || die 'empty scroll case list'
scroll_log_ok() {
    [[ -f "$1" && ! -L "$1" ]] &&
        [[ "$(grep -a '^scroll_passed=' "$1")" == "scroll_passed=$scroll_cases" ]]
}
scroll_evidence_ok() {
    local state="$1/state.tsv"
    scroll_log_ok "$1/web.log" &&
        [[ "$(unique_state_value "$state" web_exit)" == 0 ]] &&
        [[ "$(unique_state_value "$state" web_failed)" == ok ]] &&
        [[ "$(grep '^scroll_passed' "$state")" == $'scroll_passed\t'"$scroll_cases" ]] &&
        [[ "$(awk 'NR==1 {for(i=1;i<=NF;i++) if($i~/^web=/) print $i}' "$1/result.txt")" == web=0 ]]
}

# Причина, по которой собранный результат гейта раннера не доказывает коммит <sha>; пустой
# вывод — доказывает. Общая для --runner и --from-job.
#   runner_result_reason <каталог .gate-out> <полный sha>
runner_result_reason() {
    local result="$1/result.txt" state="$1/state.tsv" sha=$2 first key value
    if [[ ! -f "$result" || ! -f "$state" ]]; then
        printf 'в каталоге результатов нет .gate-out/result.txt или state.tsv (%s)\n' "${1%/.gate-out}"
        return 0
    fi
    read -r first _ <"$result" || first=""
    if [[ "$first" != "${sha:0:8}" ]]; then
        printf 'result.txt называет коммит «%s», а не %s\n' "${first:-пусто}" "${sha:0:8}"
    elif [[ "$(runner_state "$state" schema)" != 1 || "$(runner_state "$state" completed)" != 1 ]]; then
        printf 'state.tsv: неизвестный формат или прогон не завершён\n'
    elif [[ "$(runner_state "$state" sha)" != "$sha" ]]; then
        printf 'sha в state.tsv не %s\n' "$sha"
    elif [[ "$(runner_state "$state" tree)" != clean ]]; then
        printf 'state.tsv: tree=%s, а не clean\n' "$(runner_state "$state" tree)"
    elif [[ "$(runner_state "$state" seams)" != 0 ]]; then
        printf 'state.tsv: на раннере были включены тестовые швы (или seams не записан)\n'
    else
        for key in advisories_exit npm_ci_exit check_exit stress_exit deploy_exit web_exit; do
            value=$(unique_state_value "$state" "$key")
            if [[ "$value" != 0 && ! ("$key" == deploy_exit && "$value" == skipped) \
                && ! ("$key" == stress_exit && "$value" == skipped) ]]; then
                printf '%s=%s\n' "$key" "${value:-нет}"
                return 0
            fi
        done
        if ! scroll_evidence_ok "$1"; then
            printf 'invalid scroll_passed evidence for Chromium\n'
        fi
    fi
}

# Аттестация по результату раннера: прежние ключи, раннер, дополнительные строки, сводка.
#   write_runner_attestation <sha> <.gate-out> <started> <finished> <duration_s> <логи> <раннер> [строка]...
write_runner_attestation() {
    local sha=$1 state="$2/state.tsv" result="$2/result.txt" attestation=".superpowers/gate/$1.ok"
    local tmp key line
    tmp="$attestation.tmp.$$"
    {
        printf 'sha=%s\n' "$sha"
        printf 'started=%s\n' "$3"
        printf 'finished=%s\n' "$4"
        printf 'duration_s=%s\n' "$5"
        for key in advisories npm_ci check stress deploy web; do
            printf '%s_exit=%s\n' "$key" "$(runner_state "$state" "${key}_exit")"
            printf '%s_duration_s=%s\n' "$key" "$(runner_state "$state" "${key}_duration_s")"
        done
        printf 'scroll_passed=%s\n' "$scroll_cases"
        printf 'logs=%s\n' "$6"
        printf 'runner=%s\n' "$7"
        shift 7
        (($# == 0)) || printf '%s\n' "$@"
        while IFS= read -r line; do
            printf 'summary=%s\n' "$line"
        done <"$result"
    } >"$tmp"
    mv -f "$tmp" "$attestation"
    printf 'гейт: аттестация записана в %s\n' "$attestation"
}

runner_gate() {
    local sha short log_dir started_at started_s tee_pid code=0 outputs collected state result
    local ran_on why requested=$runner total_s
    if ! clean_tree; then
        rj_note 'рабочая копия грязная: на раннер уходит ровно закоммиченный sha; закоммитьте или уберите изменения (--no-attest этого не отменяет)'
        git status --short >&2 || true
        exit 1
    fi
    [[ -x "$CANTERLOT_WORKER_BIN" ]] || die "нет воркера $CANTERLOT_WORKER_BIN (переменная CANTERLOT_WORKER_BIN)"
    sha=$(git rev-parse HEAD)
    short=${sha:0:8}
    log_dir=".superpowers/gate/$short"
    mkdir -p "$log_dir"
    rj_err="$log_dir/runner-job.err"
    : >"$rj_err"
    started_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    started_s=$SECONDS
    printf 'гейт %s на раннере %s: логи %s\n' "$short" "$requested" "$log_dir"

    # stderr команды идёт и на экран, и в файл (из него берутся идентификатор задачи и
    # каталог результатов); через канал, чтобы дождаться tee до чтения файла.
    rj_fifo="$log_dir/.runner-job.fifo.$$"
    rm -f "$rj_fifo"
    mkfifo "$rj_fifo"
    tee "$rj_err" <"$rj_fifo" >&2 &
    tee_pid=$!
    trap 'runner_interrupted 130' INT
    trap 'runner_interrupted 143' TERM
    "$CANTERLOT_WORKER_BIN" job run --title "Гейт $short" --machine "$requested" \
        --lease gate --timeout-minutes 240 --expected-minutes 45 \
        --source "$PWD@$sha" --output .gate-out --wait \
        -- scripts/gate/runner-gate.sh "$sha" "${runner_extra[@]}" \
        >"$log_dir/runner-job.out" 2>"$rj_fifo" || code=$?
    wait "$tee_pid" 2>/dev/null || true
    trap - INT TERM
    rm -f "$rj_fifo"
    cat "$log_dir/runner-job.out"

    outputs=$(sed -n 's/^canterlot job: outputs: //p' "$rj_err" | tail -n 1)
    collected="$outputs/.gate-out"
    state="$collected/state.tsv"
    result="$collected/result.txt"
    if [[ -n "$outputs" && -d "$collected" ]]; then
        mkdir -p "$log_dir/runner"
        cp -a "$collected/." "$log_dir/runner/" || true
        [[ -f "$result" ]] && cat "$result"
    fi

    # Причина отказа в аттестации: первая из проверок, не прошедшая.
    why=""
    if ((code != 0)); then
        why="код задачи $code, не 0"
    elif [[ -z "$outputs" || ! -d "$outputs" ]]; then
        why='задача не вернула каталог результатов'
    else
        why=$(runner_result_reason "$collected" "$sha")
    fi
    if [[ -n "$why" ]]; then
        rj_note "провал на раннере: $why; аттестация не пишется (логи $log_dir)"
        exit 1
    fi

    total_s=$((SECONDS - started_s))
    if ((!attest)); then
        printf 'гейт: успех без аттестации (--no-attest), логи в %s\n' "$log_dir"
        exit 0
    fi
    # Аттестация честна только для того же чистого коммита, что был отправлен.
    if [[ "$(git rev-parse HEAD)" != "$sha" ]]; then
        rj_note "HEAD сместился с $sha за прогон; аттестация не пишется"
        exit 1
    fi
    if ! clean_tree; then
        rj_note 'рабочая копия стала грязной за прогон; аттестация не пишется'
        git status --short >&2 || true
        exit 1
    fi

    ran_on=$(runner_state "$state" runner)
    if [[ -z "$ran_on" ]]; then
        ran_on=$requested
        [[ "$ran_on" != auto ]] || ran_on=unknown
    fi
    printf 'гейт %s за %ds на раннере %s\n' "$short" "$total_s" "$ran_on"
    write_runner_attestation "$sha" "$collected" "$started_at" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
        "$total_s" "$log_dir" "$ran_on"
    exit 0
}

# --- аттестация по задаче job_run ----------------------------------------------------
# Каталог собранных результатов: <data_dir>/job-outputs, data_dir — из конфига воркера (у
# воркера это обязательный ключ). Из конфига берётся только он.
worker_outputs_root() {
    python3 -I - "$worker_config" <<'PY'
import os, sys, tomllib
try:
    cfg = tomllib.load(open(sys.argv[1], "rb"))
except (OSError, tomllib.TOMLDecodeError) as exc:
    print(f"cannot parse worker config: {type(exc).__name__}", file=sys.stderr)
    sys.exit(1)
data = cfg.get("data_dir")
if not isinstance(data, str) or not os.path.isabs(data):
    print("worker config has no absolute data_dir", file=sys.stderr)
    sys.exit(1)
print(os.path.join(data, "job-outputs"))
PY
}

job_refuse() {
    rj_note "задача $from_job: $1; аттестация не пишется"
    exit 1
}

from_job_gate() {
    local sha short log_dir root job_dir collected state why real top ran_on started finished duration
    local extra=(source=job "job=$from_job")
    local iso='^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$'
    if ! clean_tree; then
        git status --short >&2 || true
        job_refuse 'рабочая копия грязная'
    fi
    sha=$(git rev-parse HEAD)
    short=${sha:0:8}

    if [[ -n "$job_outputs_override" ]]; then
        printf 'ВНИМАНИЕ: --job-outputs подменяет каталог результатов воркера: это шов тестов; аттестация получит test_seams=1 и будет отклонена release.sh\n' >&2
        root=$job_outputs_override
        seams_active=1
    else
        [[ -f "$worker_config" ]] \
            || job_refuse "нет конфига воркера $worker_config (переменная CANTERLOT_WORKER_CONFIG)"
        root=$(worker_outputs_root) || job_refuse "не удалось взять data_dir из конфига воркера $worker_config"
    fi
    job_dir="$root/$from_job"
    collected="$job_dir/.gate-out"
    state="$collected/state.tsv"
    [[ -d "$job_dir" ]] \
        || job_refuse "нет каталога результатов $job_dir: задача ещё не завершена, не собрала outputs или результаты уже убраны"
    # Результаты лежат у воркера. Всё, что внутри рабочей копии, могла написать сама сессия.
    real=$(realpath -e -- "$job_dir") || job_refuse "не удалось разрешить путь $job_dir"
    top=$(realpath -e -- "$PWD") || job_refuse "не удалось разрешить путь $PWD"
    [[ "$real/" != "$top/"* ]] || job_refuse "каталог результатов $job_dir лежит внутри рабочей копии"
    # Носитель копирует только обычные файлы и каталоги: ссылку положил кто-то другой.
    [[ ! -L "$job_dir" && ! -L "$collected" && ! -L "$collected/result.txt" && ! -L "$state" ]] \
        || job_refuse "в каталоге результатов $job_dir есть символическая ссылка"

    why=$(runner_result_reason "$collected" "$sha")
    [[ -z "$why" ]] || job_refuse "$why"
    ran_on=$(runner_state "$state" runner)
    [[ -n "$ran_on" ]] || job_refuse 'в state.tsv нет имени раннера (задача шла не через runner-gate.sh или прервана)'
    started=$(runner_state "$state" started)
    finished=$(runner_state "$state" finished)
    [[ "$started" =~ $iso && "$finished" =~ $iso ]] || job_refuse 'в state.tsv нет started/finished'
    duration=$(($(date -u -d "$finished" +%s) - $(date -u -d "$started" +%s)))

    # Копия рядом с аттестацией: каталог результатов воркер со временем убирает.
    log_dir=".superpowers/gate/$short"
    mkdir -p "$log_dir/runner"
    cp -a "$collected/." "$log_dir/runner/"
    cat "$collected/result.txt"
    ((!seams_active)) || extra+=(test_seams=1)
    write_runner_attestation "$sha" "$collected" "$started" "$finished" "$duration" "$log_dir" "$ran_on" "${extra[@]}"
    exit 0
}

# --- выбор места для --runner prefer -------------------------------------------------
# prefer смотрит статических раннеров из конфига воркера в порядке записей и идёт на
# первого доступного. Облако не рассматривается: оно стоит денег. Проба идёт через шов
# CANTERLOT_GATE_RUNNER_PROBE, чтобы тесты обходились без сети; в обычном прогоне шов пуст.
runner_probe="${CANTERLOT_GATE_RUNNER_PROBE:-}"

runner_reachable() {
    local ssh=$1
    if [[ -n "$runner_probe" ]]; then
        bash -c "$runner_probe" gate-probe "$ssh" </dev/null >/dev/null 2>&1
    else
        # -n: без него ssh съест stdin цикла, и следующие раннеры из конфига не проверятся.
        ssh -n -o BatchMode=yes -o ConnectTimeout=5 "$ssh" true >/dev/null 2>&1
    fi
}

choose_prefer_runner() {
    local cfg="$worker_config" entries="" machine ssh
    if [[ -f "$cfg" ]]; then
        # Как в scripts/deploy/verify.sh: tomllib, только имена machine и ssh, без секретов.
        if ! entries=$(python3 -I - "$cfg" <<'PY'
import sys, tomllib
try:
    cfg = tomllib.load(open(sys.argv[1], "rb"))
except (OSError, tomllib.TOMLDecodeError) as exc:
    print(f"cannot parse worker config: {type(exc).__name__}", file=sys.stderr)
    sys.exit(1)
for entry in cfg.get("runners", {}).get("ssh", []) or []:
    machine, alias = entry.get("machine", ""), entry.get("ssh", "")
    if machine and alias:
        print(f"{machine}\t{alias}")
PY
        ); then
            printf 'гейт: не удалось прочитать %s — гейт идёт на этой машине\n' "$cfg" >&2
            printf '%s\n' local
            return 0
        fi
    fi
    while IFS=$'\t' read -r machine ssh; do
        [[ -n "$machine" && -n "$ssh" ]] || continue
        if runner_reachable "$ssh"; then
            printf 'гейт: раннер %s доступен — гейт идёт на нём\n' "$machine" >&2
            printf '%s\n' "$machine"
            return 0
        fi
    done <<<"$entries"
    printf 'гейт: раннеров нет или они недоступны — гейт идёт на этой машине\n' >&2
    printf '%s\n' local
}

if ((from_job_given)); then
    from_job_gate
fi

if [[ "$runner" == prefer ]]; then
    # Состояние предыдущего прогона лежит только локально: результаты раннера — в
    # .superpowers/gate/<short>/runner/. Есть состояние — перезапускаем на этой машине;
    # нет — повторяем полный гейт через prefer, чтобы обычная пара вызовов работала и
    # после первого прогона на раннере.
    prefer_sha=$(git rev-parse HEAD)
    prefer_short=${prefer_sha:0:8}
    if ((rerun)) && [[ -f ".superpowers/gate/$prefer_short/state.tsv" ]]; then
        printf 'гейт: есть локальное состояние этого коммита — --rerun-failed идёт на этой машине\n'
        runner=local
    else
        if ((rerun)); then
            printf 'гейт: локального состояния этого коммита нет — --rerun-failed запускает полный гейт через prefer\n'
            rerun=0
        fi
        runner=$(choose_prefer_runner)
    fi
fi

if [[ "$runner" != local ]]; then
    runner_gate
fi

# Грязная копия не даёт аттестации, а без неё гейт нужен только по явной просьбе.
if ((attest)) && ! clean_tree; then
    echo 'гейт: рабочая копия грязная, аттестация невозможна; запустите с --no-attest' >&2
    git status --short >&2 || true
    exit 1
fi

# shellcheck disable=SC1091 # путь к scripts/lease.sh задаётся рабочей копией
source scripts/lease.sh
lease_self_wrap gate "gate.sh${original_args[*]:+ ${original_args[*]}}" \
    bash "$PWD/scripts/gate.sh" "${original_args[@]}"

# --- временный каталог в памяти ----------------------------------------------------
# e2e-тест воркера делает 90–160 fsync, а /tmp машины лежит на диске, который делят сборки
# других сессий: один fsync занимал от 2 до 470 мс, opencode_e2e шёл 55 с на /tmp и 34 с на
# tmpfs. Поэтому локальный гейт после аренды (каталог создаёт уже процесс под арендой, и
# ловушка EXIT принадлежит ему) берёт свой каталог /dev/shm/cg-XXXXXX: путь короткий, сокет
# <TMPDIR>/<каталог теста>/canterlot/<uuid>.sock остаётся далеко от 107 байт. Обратно на /tmp,
# если корня нет или он не пишется, смонтирован noexec (тесты запускают из TMPDIR двойники
# CLI, проверяем запуском пробы, а не по опциям монтирования) или свободно меньше
# gate_shm_min_kb. CANTERLOT_GATE_TMPDIR перекрывает выбор; контейнерный гейт задаёт его сам.
# Тесты, которым нужен путь вне /dev (share_file и проба пути отказывают в /dev), берут /tmp
# сами. Порог 4 ГБ: пик TMPDIR полного прогона на 36 потоках — 0,14 ГБ, запас в разы
# покрывает всплески между замерами и профиль stress, а меньше 4 ГБ свободного в /dev/shm
# значит, что память машины уже занята, и диск надёжнее.
gate_shm_root="${CANTERLOT_GATE_SHM:-/dev/shm}"
gate_shm_min_kb=$((4 * 1024 * 1024))
gate_tmp=""
remove_gate_tmp() {
    # Точный путь, созданный этим прогоном; ни шаблонов, ни родительского каталога.
    if [[ -n "$gate_tmp" ]]; then
        rm -rf -- "$gate_tmp"
        gate_tmp=""
    fi
}
use_memory_tmpdir() {
    local free_kb
    if [[ ! -d "$gate_shm_root" || ! -w "$gate_shm_root" ]]; then
        tmp_why="$gate_shm_root нет или он не пишется"
        return 1
    fi
    free_kb=$(df -Pk -- "$gate_shm_root" 2>/dev/null | awk 'NR == 2 { print $4 }') || free_kb=""
    if [[ ! "$free_kb" =~ ^[0-9]+$ ]] || ((free_kb < gate_shm_min_kb)); then
        tmp_why="в $gate_shm_root свободно ${free_kb:-?} КБ, нужно не меньше $gate_shm_min_kb"
        return 1
    fi
    trap remove_gate_tmp EXIT
    gate_tmp=$(mktemp -d "$gate_shm_root/cg-XXXXXX") || {
        gate_tmp=""
        tmp_why="не удалось создать каталог в $gate_shm_root"
        return 1
    }
    printf '#!/bin/sh\nexit 0\n' >"$gate_tmp/exec-probe" && chmod 0700 "$gate_tmp/exec-probe"
    if ! "$gate_tmp/exec-probe" 2>/dev/null; then
        remove_gate_tmp
        tmp_why="$gate_shm_root не даёт запускать файлы (noexec)"
        return 1
    fi
    rm -f -- "$gate_tmp/exec-probe"
    export TMPDIR=$gate_tmp
}
tmp_why=""
if [[ -n "${CANTERLOT_GATE_TMPDIR:-}" ]]; then
    tmp_why="задан CANTERLOT_GATE_TMPDIR"
elif ! use_memory_tmpdir; then
    export TMPDIR=/tmp
fi

if [[ -n "${CANTERLOT_GATE_DEPLOY_NEEDED:-}" ]]; then
    deploy_needed() { [[ "${CANTERLOT_GATE_DEPLOY_NEEDED}" == 1 ]]; }
else
    # shellcheck disable=SC1091 # путь к scripts/deploy/changed.sh задаётся рабочей копией
    source scripts/deploy/changed.sh
    deploy_needed() { deploy_tests_needed all; }
fi
# Настоящая сборка выпуска нужна, когда с последнего тега менялись её входы (scripts/release-build/,
# scripts/build-release.sh, docker/release*, служба речи, тулчейн, внешние пакеты Cargo.lock);
# тот же помощник, что у наборов выката.
if [[ -n "$step_release_needed" ]]; then
    release_build_wanted() { [[ "$step_release_needed" == 1 ]]; }
else
    if ! declare -F release_build_needed >/dev/null; then
        # shellcheck disable=SC1091 # путь к scripts/deploy/changed.sh задаётся рабочей копией
        source scripts/deploy/changed.sh
    fi
    release_build_wanted() { release_build_needed ""; }
fi
# Причина, по которой настоящая сборка здесь невозможна (пусто — можно). Контейнер гейта (локальный
# gate-remote.sh и раннер) собирает без docker, а сборочный контейнер туда не вложить: шаг честно
# пропускается, а собрать вручную можно `scripts/build-release.sh --gate` на машине с docker.
release_build_unavailable() {
    local docker=${CANTERLOT_DOCKER:-docker}
    if [[ "${CANTERLOT_GATE_CONTAINER:-}" == 1 ]]; then
        printf 'гейт идёт в контейнере без docker\n'
    elif ! command -v "$docker" >/dev/null 2>&1; then
        printf 'нет docker (%s)\n' "$docker"
    elif ! "$docker" info >/dev/null 2>&1; then
        printf 'docker не отвечает (%s info)\n' "$docker"
    fi
}

# Аренда могла ждать долго: начало прогона и HEAD фиксируются после неё.
sha=$(git rev-parse HEAD)
short=${sha:0:8}
log_dir=".superpowers/gate/$short"
mkdir -p "$log_dir"
started_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
started=$SECONDS

if ((attest)) && ! clean_tree; then
    echo 'гейт: рабочая копия стала грязной, пока ждали аренду; аттестация невозможна' >&2
    git status --short >&2 || true
    exit 1
fi
# Чистота дерева этого прохода уходит в состояние (ключ tree): --no-attest идёт и на грязном
# дереве, а --rerun-failed берёт прошедшие шаги из состояния как есть. Без метки перезапуск
# аттестовал бы чистый коммит по шагам, которые проверяли другое содержимое.
tree_clean=1
clean_tree || tree_clean=0

printf 'гейт %s: pg=127.0.0.1:%s, логи %s\n' "$short" "$CANTERLOT_TEST_PG_PORT" "$log_dir"
printf 'гейт %s: TMPDIR=%s%s\n' "$short" "$TMPDIR" "${tmp_why:+ ($tmp_why)}"

# --- чтение состояния предыдущего прогона -------------------------------------
state_value() { awk -F '\t' -v k="$2" '$1==k{print $2;exit}' "$1"; }
state_values() { awk -F '\t' -v k="$2" '$1==k{print $2}' "$1"; }
state_has() {
    awk -F '\t' -v k="$2" -v v="$3" '$1==k&&$2==v{f=1}END{exit !f}' "$1"
}
in_array() {
    local needle=$1 item
    shift
    for item in "$@"; do [[ "$item" == "$needle" ]] && return 0; done
    return 1
}

prev=""
prev_started=""
declare -a done_ids=() prev_flaky=() prev_rust=() prev_stress=() prev_deploy=() to_rerun=()
declare -A flaky_pass=()
if ((rerun)); then
    prev="$log_dir/state.tsv"
    [[ -f "$prev" ]] || die "нет состояния предыдущего завершённого прогона для --rerun-failed на коммите $short"
    [[ "$(state_value "$prev" schema)" == 1 ]] || die 'неизвестный формат состояния предыдущего прогона'
    [[ "$(state_value "$prev" completed)" == 1 ]] || die 'предыдущий прогон не завершён'
    [[ "$(state_value "$prev" sha)" == "$sha" ]] \
        || die "--rerun-failed требует состояние для того же коммита $sha, а не для другого"
    clean_tree || die '--rerun-failed требует чистого дерева: рабочая копия грязная'
    # Состояние без tree=clean — проход на грязном дереве (--no-attest), дерево, ставшее грязным
    # за проход, или старый формат: его шаги чистый коммит не доказывают. Метка наследуется, чтобы
    # перезапуск --no-attest её не снял.
    if [[ "$(state_value "$prev" tree)" != clean ]]; then
        ((!attest)) || die 'предыдущий прогон шёл на грязном дереве (или его состояние этого не помнит): его шаги не доказывают этот коммит; запустите полный гейт без --rerun-failed'
        tree_clean=0
    fi
    prev_started=$(state_value "$prev" started)
    [[ "$(state_value "$prev" seams)" == 1 ]] && seams_active=1
    mapfile -t done_ids < <(state_values "$prev" rerun_done)
    mapfile -t prev_flaky < <(state_values "$prev" flaky)
    # Третье поле строки flaky — проход, в котором тест упал (pass-<n>); в состоянии,
    # записанном до появления логов проходов, его нет.
    while IFS=$'\t' read -r id pass_name; do
        [[ -z "$id" || -z "${pass_name:-}" ]] || flaky_pass["$id"]=$pass_name
    done < <(awk -F '\t' '$1=="flaky"{print $2 "\t" $3}' "$prev")
    mapfile -t prev_rust < <(state_values "$prev" rust_fail)
    mapfile -t prev_stress < <(state_values "$prev" stress_fail)
    mapfile -t prev_deploy < <(state_values "$prev" deploy_fail)
    npm_status=$(state_value "$prev" npm_ci_exit); npm_s=$(state_value "$prev" npm_ci_duration_s)
    check_status=$(state_value "$prev" check_exit); check_s=$(state_value "$prev" check_duration_s)
    stress_exit=$(state_value "$prev" stress_exit); stress_s=$(state_value "$prev" stress_duration_s)
    deploy_exit=$(state_value "$prev" deploy_exit); deploy_s=$(state_value "$prev" deploy_duration_s)
    release_build_exit=$(state_value "$prev" release_build_exit); release_build_s=$(state_value "$prev" release_build_duration_s)
    release_build_reason=$(state_value "$prev" release_build_reason)
    # Состояние прогона до появления шага: шаг тогда не шёл.
    [[ -n "$release_build_exit" ]] || release_build_exit=skipped
    : "${release_build_s:=0}"
    web_status=$(state_value "$prev" web_exit); web_s=$(state_value "$prev" web_duration_s)
    # Профиль, который шёл в первом проходе, перезапускается и без --stress: иначе
    # упавший нагрузочный шаг тихо стал бы skipped и аттестация скрыла бы провал.
    if [[ "$(state_value "$prev" stress_required)" == 1 ]] \
        || [[ -n "$stress_exit" && "$stress_exit" != 0 && "$stress_exit" != skipped ]]; then
        stress_needed=1
    fi
else
    npm_status=0 npm_s=0 check_status=0 check_s=0 stress_exit=skipped stress_s=0 \
        deploy_exit=skipped deploy_s=0 web_status=0 web_s=0
    release_build_exit=skipped release_build_s=0 release_build_reason=""
fi

# Что перезапускаем: skip — прошедший шаг берём из состояния, full — весь шаг,
# tests — только упавшие тесты Rust и наборов выката.
npm_action=full check_action=full deploy_action=full web_action=full release_build_action=full
stress_action=skip
check_sel="" check_speech_sel="" stress_sel="" deploy_sel=""
if ((stress_needed)); then
    if ((!rerun)); then
        stress_action=full
    elif [[ "$stress_exit" == 0 ]]; then
        stress_action=skip
    elif [[ "$(state_value "$prev" stress_failed)" == tests ]]; then
        stress_action=tests
    else
        stress_action=full
    fi
    [[ "$stress_action" == skip ]] || stress_exit=0
fi
if ((rerun)); then
    [[ "$npm_status" == 0 ]] && npm_action=skip || npm_action=full
    if [[ "$check_status" == 0 ]]; then
        check_action=skip
    elif [[ "$(state_value "$prev" check_failed)" == tests ]]; then
        check_action=tests
    else
        check_action=full
    fi
    if [[ "$deploy_exit" == 0 || "$deploy_exit" == skipped ]]; then
        deploy_action=skip
    elif [[ "$(state_value "$prev" deploy_failed)" == tests ]]; then
        deploy_action=tests
    else
        deploy_action=full
    fi
    if [[ "$web_status" == 0 ]]; then
        scroll_evidence_ok "$log_dir" || die 'invalid scroll_passed evidence, run a full gate'
        web_action=skip
    else
        web_action=full
    fi
    # Сборка выпуска не делится на тесты: прошла или пропущена — берём из состояния, иначе целиком.
    if [[ "$release_build_exit" == 0 || "$release_build_exit" == skipped ]]; then
        release_build_action=skip
    fi

    if [[ "$check_action" == tests ]]; then to_rerun+=("${prev_rust[@]}"); fi
    if [[ "$stress_action" == tests ]]; then to_rerun+=("${prev_stress[@]}"); fi
    if [[ "$deploy_action" == tests ]]; then to_rerun+=("${prev_deploy[@]}"); fi
    for id in "${to_rerun[@]}"; do
        if in_array "$id" "${done_ids[@]}"; then
            die "тест $id уже перезапускался на этом коммите: повторный перезапуск запрещён"
        fi
    done
fi

# --- логи предыдущего прохода ----------------------------------------------------
# Следующий проход пишет в те же файлы. Пока он ничего не записал, копия логов шагов,
# result.txt, failures.txt и state.tsv предыдущего прохода уходит в pass-<n>/ (n = 1, 2, ...).
# Копия, а не перенос: шаг, который проход пропускает, оставляет свой лог на верхнем уровне
# (из него собирается result.txt), а читатели вроде release.sh и аттестации смотрят только
# на верхний уровень, где всегда лежит последний проход.
prev_pass=""
archive_previous_pass() {
    local n=1 f
    while [[ -e "$log_dir/pass-$n" ]]; do n=$((n + 1)); done
    for f in advisories.log npm-ci.log check.log stress.log deploy.log release-build.log web.log result.txt failures.txt state.tsv deploy; do
        [[ -e "$log_dir/$f" ]] || continue
        [[ -n "$prev_pass" ]] || { prev_pass=pass-$n; mkdir -p "$log_dir/$prev_pass"; }
        cp -a "$log_dir/$f" "$log_dir/$prev_pass/$f"
    done
    rm -f "$log_dir/failures.txt"
}
archive_previous_pass

# Точный фильтр nextest: binary_id(=<id>) & test(=<name>) для каждой идентичности.
nextest_quote() {
    local s=$1
    s=${s//\\/\\\\}
    s=${s//\"/\\\"}
    printf '%s' "$s"
}
# canterlot-speech идёт отдельным запуском (check.sh и воркспейс его исключает), поэтому упавшие
# тесты речи (binary id `canterlot-speech` или `canterlot-speech::<цель>`) уходят в свой фильтр:
# в воркспейсном запуске они не нашлись бы, а `--no-tests=fail` провалил бы и перезапуск остальных.
if [[ "$check_action" == tests ]]; then
    for id in "${prev_rust[@]}"; do
        IFS='|' read -r _ binary name <<<"$id"
        one="(binary_id(=$(nextest_quote "$binary")) & test(=$(nextest_quote "$name")))"
        if [[ "$binary" == canterlot-speech || "$binary" == canterlot-speech::* ]]; then
            check_speech_sel+="${check_speech_sel:+ | }$one"
        else
            check_sel+="${check_sel:+ | }$one"
        fi
    done
fi
if [[ "$stress_action" == tests ]]; then
    for id in "${prev_stress[@]}"; do
        IFS='|' read -r _ binary name <<<"$id"
        stress_sel+="${stress_sel:+ | }(binary_id(=$(nextest_quote "$binary")) & test(=$(nextest_quote "$name")))"
    done
fi
if [[ "$deploy_action" == tests ]]; then
    for id in "${prev_deploy[@]}"; do
        deploy_sel+="${deploy_sel:+ }${id#deploy|}"
    done
fi
# Куда шаги кладут machine-readable отчёты: JUnit nextest — фиксированный путь на профиль.
junit="target/nextest/default/junit.xml"
stress_junit="target/nextest/stress/junit.xml"

# --- запуск шага ---------------------------------------------------------------
# В обычном прогоне вызывает настоящий скрипт; в тесте — подменённую команду.
# Режим и выбор передаются подмене через окружение (GATE_STEP_*).
run_gate_step() {
    local rc=0
    run_gate_step_cmd "$@" || rc=$?
    tree_after_step "$1"
    return "$rc"
}
run_gate_step_cmd() {
    local kind=$1 cmd=$2 mode=$3
    shift 3
    local selection="$*" speech_selection=""
    # Шаг check получает два фильтра: воркспейс и canterlot-speech (второй пуст, если речь не падала).
    if [[ "$kind" == check ]]; then
        selection="${1:-}"
        speech_selection="${2:-}"
    fi
    if [[ -n "$cmd" ]]; then
        GATE_STEP_KIND="$kind" GATE_STEP_MODE="$mode" GATE_STEP_SELECTION="$selection" \
            GATE_STEP_SELECTION_SPEECH="$speech_selection" \
            bash -c "$cmd" gate "$@"
    else
        case "$kind" in
            advisories) python3 -I scripts/gate/advisories.py ;;
            npm) (cd web && npm ci --no-audit --no-fund) ;;
            check)
                if [[ "$mode" == tests ]]; then
                    (
                        # shellcheck disable=SC1090 # окружение cargo из домашнего каталога разработчика
                        source ~/.cargo/env 2>/dev/null || true
                        # shellcheck disable=SC2030 # намеренный экспорт внутри шага; его читает и шаг stress
                        export DATABASE_URL="${DATABASE_URL:-postgres://canterlot:canterlot@127.0.0.1:${CANTERLOT_TEST_PG_PORT}/canterlot}"
                        rc=0
                        # Воркспейс и речь — два запуска, как в check.sh; оба идут, даже если первый упал.
                        if [[ -n "${1:-}" ]]; then
                            cargo nextest run --workspace --exclude canterlot-speech --all-features \
                                --profile default --test-threads "${CANTERLOT_TEST_THREADS:-$(nproc)}" \
                                -E "$1" --no-tests=fail || rc=$?
                        fi
                        if [[ -n "${2:-}" ]]; then
                            cargo nextest run -p canterlot-speech \
                                --profile default --test-threads "${CANTERLOT_TEST_THREADS:-$(nproc)}" \
                                -E "$2" --no-tests=fail || rc=$?
                        fi
                        exit "$rc"
                    )
                else
                    bash scripts/check.sh --all --no-web
                fi
                ;;
            stress)
                (
                    # shellcheck disable=SC1090 # окружение cargo из домашнего каталога разработчика
                    source ~/.cargo/env 2>/dev/null || true
                    # Профиль stress сам выбирает ровно нагрузочные тесты; в режиме
                    # tests точный фильтр сужает его до упавших, круги остаются полными.
                    args=()
                    [[ -z "${1:-}" ]] || args=(-E "$1")
                    # shellcheck disable=SC2031 # DATABASE_URL выставляет соседняя ветка check
                    DATABASE_URL="${DATABASE_URL:-postgres://canterlot:canterlot@127.0.0.1:${CANTERLOT_TEST_PG_PORT}/canterlot}" \
                        cargo nextest run --workspace --exclude canterlot-speech --all-features \
                            --profile stress --test-threads "${CANTERLOT_TEST_THREADS:-$(nproc)}" \
                            "${args[@]}" --no-tests=fail
                )
                ;;
            deploy)
                if [[ "$mode" == tests ]]; then
                    RUN_SUITES="$1" bash scripts/deploy/tests/run.sh
                else
                    bash scripts/deploy/tests/run.sh
                fi
                ;;
            release_build) bash scripts/build-release.sh --gate ;;
            web) bash scripts/check-web.sh ;;
        esac
    fi
}
# После каждого шага: HEAD тот же и дерево чистое. Проверки только в начале и в конце прохода
# не видят, что HEAD временно сменили или файл правили и вернули, пока шёл другой шаг.
tree_after_step() {
    if ((tree_clean)) && { [[ "$(git rev-parse HEAD)" != "$sha" ]] || ! clean_tree; }; then
        tree_clean=0
        printf 'гейт: после шага %s HEAD сместился или дерево грязное: этот проход не аттестуется\n' "$1" >&2
    fi
}

# --- разбор отчётов в идентичности упавших тестов ------------------------------
# Идентичности канонические: rust|binary|test и deploy|suite. Те же строки идут
# в состояние и в flaky= аттестации при перезапуске.
rust_failures() {
    # Упавшие тесты берутся из JUnit и из лога шага. Одного JUnit мало: check.sh --all после
    # воркспейса гоняет canterlot-speech с тем же профилем, и тот перезаписывает junit.xml
    # (упавшие тесты воркспейса тогда видны только в логе).
    local junit=$1 log=$2
    python3 -I - "$junit" "$log" <<'PY'
import os
import re
import sys
import xml.etree.ElementTree as ET

junit, log = sys.argv[1:3]
seen = []


def add(ident):
    if ident not in seen:
        seen.append(ident)


if os.path.isfile(junit):
    try:
        root = ET.parse(junit).getroot()
    except Exception:
        root = None
    if root is not None:
        for suite in root.iter('testsuite'):
            binary = suite.get('name', '')
            for case in suite.iter('testcase'):
                if any(child.tag in ('failure', 'error') for child in case):
                    add(f"rust|{binary}|{case.get('name', '')}")

# Строка итога nextest: «FAIL [   0.028s] (4385/5330) <binary id> <тест>». TRY n — попытка
# с повтором, это не итог.
final = re.compile(
    r'^\s+(?:FAIL|LEAK-FAIL|TIMEOUT|EXEC-FAIL|ABORT|SIG[A-Z0-9]+) \[\s*[\d.]+s\]\s+'
    r'(?:\(\s*\d+/\s*\d+\)\s+)?(\S+) (\S.*?)\s*$')
if os.path.isfile(log):
    with open(log, errors='replace') as fh:
        for line in fh:
            m = final.match(line.rstrip('\n'))
            if m:
                add(f"rust|{m.group(1)}|{m.group(2)}")
for ident in seen:
    print(ident)
PY
}

deploy_failures() {
    local dir=$1 f rc name
    [[ -d "$dir" ]] || return 0
    for f in "$dir"/*.rc; do
        [[ -f "$f" ]] || continue
        read -r rc _ <"$f" || continue
        [[ "$rc" == 0 ]] && continue
        name=${f##*/}
        printf 'deploy|%s\n' "${name%.rc}"
    done
}

# --- причины падений ------------------------------------------------------------
# failure_reasons <check.log> <каталог deploy> <тестов не больше> <строк на тест> <id>...
# Для каждого теста печатает «FAIL <binary> <тест>» и строки паники из его вывода в check.log
# (блок `--- STDERR:` / `--- STDOUT:` важнее встроенного вывода под строкой FAIL; при отсутствии
# паники — первые строки вывода). Набор выката берёт строки FAIL из deploy/<набор>.log.
failure_reasons() {
    python3 -I - "$@" <<'PY'
import os
import re
import sys

log, deploy_dir, max_tests, max_lines = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
ids = sys.argv[5:]
lines = []
if os.path.isfile(log):
    with open(log, errors='replace') as fh:
        lines = [x.rstrip('\n') for x in fh]

# Граница вывода: строка статуса nextest («FAIL [ 0.028s] (1/2) bin test», «Summary [ 1s] ...»),
# заголовок итогового блока или линейка.
status = re.compile(r'^\s*(?:TRY \d+ )?[A-Z][A-Za-z-]*(?: \d+(?:/\d+)?)? \[\s*[\d.]+s\]\s*(?:\(\s*\d+/\s*\d+\)\s*)?(.*)$')
block = re.compile(r'^--- (STDOUT|STDERR):\s+(.*?)\s+---\s*$')
rule = re.compile(r'^\s*-{8,}\s*$')

sections = []  # (ключ «binary тест», итоговый ли блок, строки)
cur = None
for line in lines:
    m_status, m_block = status.match(line), block.match(line)
    if m_status or m_block or rule.match(line):
        cur = None
        if m_block:
            cur = (' '.join(m_block.group(2).split()), True, [])
        elif m_status and not re.match(r'^\s*(?:TRY \d+ )?(?:PASS|SKIP|Summary|SLOW|FLAKY|Starting|LEAK)\b', line):
            cur = (' '.join(m_status.group(1).split()), False, [])
        if cur:
            sections.append(cur)
    elif cur is not None:
        cur[2].append(line)


def panic_lines(body):
    out, grab = [], False
    for line in body:
        text = line.strip()
        if 'panicked at' in line:
            grab = True
        elif not text or text.startswith(('note:', 'stack backtrace')):
            grab = False
        if grab:
            out.append(line)
    return out


def reasons(key):
    mine = [sec for sec in sections if sec[0] == key]
    for want_block in (True, False):
        picked = []
        for sec in mine:
            if sec[1] == want_block:
                for line in panic_lines(sec[2]):
                    if line.strip() and line not in picked:
                        picked.append(line)
        if picked:
            return picked
    for sec in mine:
        body = [x for x in sec[2] if x.strip()]
        if body:
            return body
    return None


def dedent(body):
    pad = min(len(x) - len(x.lstrip()) for x in body)
    return [x[pad:] for x in body]


def emit(title, body):
    print(f'  {title}')
    if not body:
        print('    (вывода этого теста в логе нет)')
        return
    body = dedent(body)
    for line in body[:max_lines]:
        print(f'    {line}')
    if len(body) > max_lines:
        print(f'    ... ещё строк: {len(body) - max_lines}')


for ident in ids[:max_tests]:
    kind, _, rest = ident.partition('|')
    if kind == 'deploy':
        path = os.path.join(deploy_dir, rest + '.log')
        body = []
        if os.path.isfile(path):
            with open(path, errors='replace') as fh:
                text = [x.rstrip('\n') for x in fh if x.strip()]
            body = [x for x in text if x.startswith('FAIL')] or text[-max_lines:]
        emit(f'FAIL набор выката {rest}', body)
    else:
        binary, _, name = rest.partition('|')
        emit(f'FAIL {binary} {name}', reasons(f'{binary} {name}'))
if len(ids) > max_tests:
    print(f'  ... и ещё {len(ids) - max_tests} упавших тестов (см. {log})')
PY
}

# --- состояние прогона ---------------------------------------------------------
declare -a state_lines=() check_ids=() stress_ids=() deploy_ids=() all_failures=() flaky_ids=()
state_add() { state_lines+=("$1"$'\t'"$2"); }
write_state() {
    local tmp="$log_dir/state.tsv.$$"
    printf '%s\n' "${state_lines[@]}" >"$tmp"
    mv -f "$tmp" "$log_dir/state.tsv"
}
step_failure_kind() {
    local status=$1
    shift
    if [[ "$status" == 0 || "$status" == skipped ]]; then
        printf 'ok\n'
    elif (($#)); then
        printf 'tests\n'
    else
        printf 'other\n'
    fi
}

# Исключения действуют до даты пересмотра по UTC. Старое состояние без
# результата или результат другого дня нельзя переиспользовать.
advisories_day=${started_at%%T*}
if ((rerun)) && [[ "$(unique_state_value "$prev" advisories_exit)" == 0 &&
                  "$(unique_state_value "$prev" advisories_day)" == "$advisories_day" ]]; then
    advisories_status=0
    advisories_s=$(state_value "$prev" advisories_duration_s)
    printf '\n==> OSV: переиспользован прошедший шаг\n'
else
    printf '\n==> OSV (Cargo.lock, web/package-lock.json)\n'
    s=$SECONDS
    advisories_status=0
    run_gate_step advisories "" full >"$log_dir/advisories.log" 2>&1 || advisories_status=$?
    advisories_s=$((SECONDS - s))
    cat "$log_dir/advisories.log"
    printf '    OSV: %ds, код %s\n' "$advisories_s" "$advisories_status"
fi

# --- npm ci: один раз, дальше check-web.sh видит свежий node_modules ---
if [[ "$npm_action" != skip ]]; then
    printf '\n==> npm ci\n'
    s=$SECONDS
    npm_status=0
    run_gate_step npm "$step_npm" full >"$log_dir/npm-ci.log" 2>&1 || npm_status=$?
    npm_s=$((SECONDS - s))
    printf '    npm ci: %ds, код %s\n' "$npm_s" "$npm_status"
else
    printf '\n==> npm ci: переиспользован прошедший шаг\n'
fi

# --- Rust, речь и версия без веб-половины ---
if [[ "$check_action" != skip ]]; then
    printf '\n==> scripts/check.sh --all --no-web (%s)\n' "$check_action"
    s=$SECONDS
    check_status=0
    # Чужой отчёт прежнего прогона не должен сойти за отчёт этого (например, если упал fmt).
    rm -f "$junit"
    run_gate_step check "$step_check" "$check_action" "$check_sel" "$check_speech_sel" >"$log_dir/check.log" 2>&1 || check_status=$?
    check_s=$((SECONDS - s))
    printf '    check.sh --all --no-web: %ds, код %s\n' "$check_s" "$check_status"
    mapfile -t check_ids < <(rust_failures "$junit" "$log_dir/check.log")
else
    printf '\n==> scripts/check.sh --all --no-web: переиспользован прошедший шаг\n'
fi

# --- нагрузочный профиль nextest: минорный или мажорный выпуск, либо --stress ---
if [[ "$stress_action" == skip ]]; then
    if ((stress_needed)); then
        printf '\n==> nextest --profile stress: переиспользован прошедший шаг\n'
    else
        printf '\n==> nextest --profile stress: skipped (патч-выпуск без --stress)\n'
    fi
else
    printf '\n==> nextest --profile stress (%s)\n' "$stress_action"
    s=$SECONDS
    stress_exit=0
    # Чужой отчёт прежнего прогона не должен сойти за отчёт этого.
    rm -f "$stress_junit"
    run_gate_step stress "$step_stress" "$stress_action" "$stress_sel" >"$log_dir/stress.log" 2>&1 || stress_exit=$?
    stress_s=$((SECONDS - s))
    printf '    nextest --profile stress: %ds, код %s\n' "$stress_s" "$stress_exit"
    mapfile -t stress_ids < <(rust_failures "$stress_junit" "$log_dir/stress.log")
fi

# --- наборы scripts/deploy: отдельным шагом, не вместе с веб-половиной ---
printf '\n==> scripts/deploy/tests/run.sh\n'
if [[ "$deploy_action" == skip ]]; then
    printf '    deploy tests: переиспользован прошедший шаг (%s)\n' "$deploy_exit"
elif ! deploy_needed; then
    printf '    deploy tests: skipped (no changes since the last release tag)\n'
else
    s=$SECONDS
    deploy_status=0
    mkdir -p "$log_dir/deploy"
    if [[ "$deploy_action" == tests ]]; then
        RUN_LOG_DIR="$PWD/$log_dir/deploy" run_gate_step deploy "$step_deploy" tests "$deploy_sel" \
            >"$log_dir/deploy.log" 2>&1 || deploy_status=$?
    else
        RUN_LOG_DIR="$PWD/$log_dir/deploy" run_gate_step deploy "$step_deploy" full \
            >"$log_dir/deploy.log" 2>&1 || deploy_status=$?
    fi
    deploy_exit=$deploy_status
    deploy_s=$((SECONDS - s))
    printf '    deploy tests: %ds, код %s\n' "$deploy_s" "$deploy_exit"
    mapfile -t deploy_ids < <(deploy_failures "$log_dir/deploy")
fi

# --- настоящая сборка выпуска: только когда менялись её входы и есть docker ---
printf '\n==> scripts/build-release.sh --gate\n'
if [[ "$release_build_action" == skip ]]; then
    printf '    release build: переиспользован прошедший шаг (%s%s)\n' "$release_build_exit" "${release_build_reason:+: $release_build_reason}"
elif ! release_build_wanted; then
    release_build_exit=skipped release_build_s=0
    release_build_reason='входы сборки выпуска не менялись с последнего тега'
    printf '    release build: skipped (%s)\n' "$release_build_reason"
elif release_build_reason=$(release_build_unavailable) && [[ -n "$release_build_reason" ]]; then
    release_build_exit=skipped release_build_s=0
    printf '    release build: skipped, входы сборки выпуска менялись, но собрать нельзя: %s\n' "$release_build_reason"
    printf '    release build: соберите вручную на машине с docker: scripts/build-release.sh --gate\n'
else
    release_build_reason=""
    s=$SECONDS
    release_build_exit=0
    run_gate_step release_build "$step_release_build" full >"$log_dir/release-build.log" 2>&1 || release_build_exit=$?
    release_build_s=$((SECONDS - s))
    printf '    release build: %ds, код %s\n' "$release_build_s" "$release_build_exit"
    if [[ "$release_build_exit" != 0 ]]; then
        printf '    release build: лог %s/release-build.log, последние строки:\n' "$log_dir"
        tail -n 15 "$log_dir/release-build.log" | sed 's/^/        /'
    fi
fi

# --- вся веб-половина: один прогон ---
if [[ "$web_action" != skip ]]; then
    printf '\n==> scripts/check-web.sh (%s)\n' "$web_action"
    s=$SECONDS
    web_status=0
    run_gate_step web "$step_web" "$web_action" >"$log_dir/web.log" 2>&1 || web_status=$?
    if [[ "$web_status" == 0 ]] && ! scroll_log_ok "$log_dir/web.log"; then
        printf 'missing or inconsistent scroll_passed evidence for Chromium\n' >&2
        web_status=1
    fi
    web_s=$((SECONDS - s))
    printf '    check-web.sh: %ds, код %s\n' "$web_s" "$web_status"
else
    printf '\n==> scripts/check-web.sh: переиспользован прошедший шаг\n'
fi

# --- состояние и отчёт о нестабильных тестах ---
all_failures=("${check_ids[@]}" "${stress_ids[@]}" "${deploy_ids[@]}")
if [[ -n "$prev_started" ]]; then
    state_add started "$prev_started"
    state_add rerun_of "$prev_started"
else
    state_add started "$started_at"
fi
state_add schema 1
state_add sha "$sha"
# Шаги закончились: дерево чистое, только если оно было чистым в начале и осталось таким же
# на том же HEAD.
if ((tree_clean)) && { [[ "$(git rev-parse HEAD)" != "$sha" ]] || ! clean_tree; }; then
    tree_clean=0
fi
if ((tree_clean)); then state_add tree clean; else state_add tree dirty; fi
state_add seams "$seams_active"
state_add finished "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
state_add completed 1
mode_name=full
((rerun)) && mode_name=rerun
state_add mode "$mode_name"
state_add advisories_exit "$advisories_status"
state_add advisories_duration_s "$advisories_s"
state_add advisories_day "$advisories_day"
state_add advisories_failed "$(step_failure_kind "$advisories_status")"
state_add npm_ci_exit "$npm_status"
state_add npm_ci_duration_s "$npm_s"
state_add npm_ci_failed "$(step_failure_kind "$npm_status")"
state_add check_exit "$check_status"
state_add check_duration_s "$check_s"
state_add check_failed "$(step_failure_kind "$check_status" "${check_ids[@]}")"
for id in "${check_ids[@]}"; do state_add rust_fail "$id"; done
state_add stress_required "$stress_needed"
state_add stress_exit "$stress_exit"
state_add stress_duration_s "$stress_s"
state_add stress_failed "$(step_failure_kind "$stress_exit" "${stress_ids[@]}")"
for id in "${stress_ids[@]}"; do state_add stress_fail "$id"; done
state_add deploy_exit "$deploy_exit"
state_add deploy_duration_s "$deploy_s"
state_add deploy_failed "$(step_failure_kind "$deploy_exit" "${deploy_ids[@]}")"
for id in "${deploy_ids[@]}"; do state_add deploy_fail "$id"; done
state_add release_build_exit "$release_build_exit"
state_add release_build_duration_s "$release_build_s"
state_add release_build_failed "$(step_failure_kind "$release_build_exit")"
[[ -z "$release_build_reason" ]] || state_add release_build_reason "$release_build_reason"
state_add web_exit "$web_status"
if [[ "$web_status" == 0 ]]; then state_add scroll_passed "$scroll_cases"; fi
state_add web_duration_s "$web_s"
state_add web_failed "$(step_failure_kind "$web_status")"
for id in "${done_ids[@]}" "${to_rerun[@]}"; do state_add rerun_done "$id"; done
for id in "${prev_flaky[@]}"; do
    state_add flaky "$id${flaky_pass[$id]:+$'\t'${flaky_pass[$id]}}"
    in_array "$id" "${flaky_ids[@]}" || flaky_ids+=("$id")
done
for id in "${to_rerun[@]}"; do
    if in_array "$id" "${all_failures[@]}"; then continue; fi
    # Тест упал в предыдущем проходе, чьи логи только что ушли в $prev_pass.
    [[ -n "${flaky_pass[$id]:-}" || -z "$prev_pass" ]] || flaky_pass["$id"]=$prev_pass
    state_add flaky "$id${flaky_pass[$id]:+$'\t'${flaky_pass[$id]}}"
    in_array "$id" "${flaky_ids[@]}" || flaky_ids+=("$id")
done
write_state

# Сводка в формате прежнего result.txt: коды и времена, затем nextest
# и первые упавшие тесты.
mapfile -t rust_summary < <(grep -E 'Summary \[' "$log_dir/check.log" || true)
mapfile -t stress_summary < <(grep -E 'Summary \[' "$log_dir/stress.log" 2>/dev/null || true)
mapfile -t failed_rust < <(grep -hE '^ +FAIL \[' "$log_dir/check.log" "$log_dir/stress.log" 2>/dev/null | head || true)

{
    printf '%s npm=%s check=%s %ss stress=%s %ss deploy=%s %ss web=%s %ss release_build=%s %ss advisories=%s %ss\n' \
        "$short" "$npm_status" "$check_status" "$check_s" "$stress_exit" "$stress_s" \
        "$deploy_exit" "$deploy_s" "$web_status" "$web_s" "$release_build_exit" "$release_build_s" "$advisories_status" "$advisories_s"
    ((${#rust_summary[@]})) && printf '%s\n' "${rust_summary[@]}"
    ((${#stress_summary[@]})) && printf '%s\n' "${stress_summary[@]}"
    ((${#failed_rust[@]})) && printf '%s\n' "${failed_rust[@]}"
    true
} >"$log_dir/result.txt"
cat "$log_dir/result.txt"
if ((${#all_failures[@]})); then
    {
        printf '\n==> причины падений (%s)\n' "$log_dir"
        if ((${#check_ids[@]} + ${#deploy_ids[@]})); then
            failure_reasons "$log_dir/check.log" "$log_dir/deploy" 5 12 \
                "${check_ids[@]}" "${deploy_ids[@]}"
        fi
        if ((${#stress_ids[@]})); then
            failure_reasons "$log_dir/stress.log" "$log_dir/deploy" 5 12 "${stress_ids[@]}"
        fi
    } | tee "$log_dir/failures.txt"
fi
total_s=$((SECONDS - started))
printf 'гейт %s за %ds\n' "$short" "$total_s"

if ((advisories_status != 0 || npm_status != 0 || check_status != 0 || web_status != 0)) \
    || [[ "$stress_exit" != 0 && "$stress_exit" != skipped ]] \
    || [[ "$deploy_exit" != 0 && "$deploy_exit" != skipped ]] \
    || [[ "$release_build_exit" != 0 && "$release_build_exit" != skipped ]]; then
    printf 'гейт: провал, аттестация не пишется; логи в %s\n' "$log_dir" >&2
    exit 1
fi

if ((rerun)); then
    printf '\n==> отчёт о нестабильных тестах\n'
    if ((${#flaky_ids[@]})); then
        for id in "${flaky_ids[@]}"; do
            printf '  %s\n' "$id"
            if [[ -n "${flaky_pass[$id]:-}" ]]; then
                failed_log=check.log
                in_array "$id" "${prev_stress[@]}" && failed_log=stress.log
                printf '    лог прохода, где тест упал: %s\n' "$log_dir/${flaky_pass[$id]}/$failed_log"
                failure_reasons "$log_dir/${flaky_pass[$id]}/$failed_log" "$log_dir/${flaky_pass[$id]}/deploy" 1 12 "$id" | tail -n +2
            else
                printf '    лог прохода, где тест упал, не записан (состояние старого формата)\n'
            fi
        done
    else
        printf '  нет\n'
    fi
    printf 'Каждый нестабильный тест должен получить строку в .superpowers/carry/flaky-tests.md (скрипт файл не меняет)\n'
fi

if ((!attest)); then
    printf 'гейт: успех без аттестации (--no-attest), логи в %s\n' "$log_dir"
    exit 0
fi

# Аттестация честна только для того же чистого коммита, что был в начале.
head_now=$(git rev-parse HEAD)
if [[ "$head_now" != "$sha" ]]; then
    printf 'гейт: HEAD сместился с %s на %s за прогон; аттестация не пишется\n' "$sha" "$head_now" >&2
    exit 1
fi
if ! clean_tree; then
    echo 'гейт: рабочая копия стала грязной за прогон; аттестация не пишется' >&2
    git status --short >&2 || true
    exit 1
fi
# tree_clean помнит каждую проверку прохода (начало, после каждого шага, конец): дерево, бывшее
# грязным в любой из них, не аттестуется, даже если к этой строке оно снова чистое.
if ((!tree_clean)); then
    echo 'гейт: дерево было грязным или HEAD смещался за проход (tree=dirty в состоянии); аттестация не пишется' >&2
    exit 1
fi

attestation=".superpowers/gate/$sha.ok"
tmp="$attestation.tmp.$$"
{
    printf 'sha=%s\n' "$sha"
    printf 'started=%s\n' "$started_at"
    printf 'finished=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    printf 'duration_s=%s\n' "$total_s"
    printf 'advisories_exit=%s\n' "$advisories_status"
    printf 'advisories_duration_s=%s\n' "$advisories_s"
    printf 'npm_ci_exit=%s\n' "$npm_status"
    printf 'npm_ci_duration_s=%s\n' "$npm_s"
    printf 'check_exit=%s\n' "$check_status"
    printf 'check_duration_s=%s\n' "$check_s"
    printf 'stress_exit=%s\n' "$stress_exit"
    printf 'stress_duration_s=%s\n' "$stress_s"
    printf 'deploy_exit=%s\n' "$deploy_exit"
    printf 'deploy_duration_s=%s\n' "$deploy_s"
    printf 'release_build_exit=%s\n' "$release_build_exit"
    printf 'release_build_duration_s=%s\n' "$release_build_s"
    [[ -z "$release_build_reason" ]] || printf 'release_build_note=%s\n' "$release_build_reason"
    printf 'web_exit=%s\n' "$web_status"
    printf 'scroll_passed=%s\n' "$scroll_cases"
    printf 'web_duration_s=%s\n' "$web_s"
    printf 'logs=%s\n' "$log_dir"
    if ((seams_active)); then printf 'test_seams=1\n'; fi
    if ((rerun)); then
        printf 'rerun_of=%s\n' "$prev_started"
        for id in "${flaky_ids[@]}"; do printf 'flaky=%s\n' "$id"; done
    fi
    while IFS= read -r line; do
        printf 'summary=%s\n' "$line"
    done <"$log_dir/result.txt"
} >"$tmp"
mv -f "$tmp" "$attestation"
printf 'гейт: аттестация записана в %s\n' "$attestation"
