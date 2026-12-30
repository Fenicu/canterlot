# shellcheck shell=bash
# Самообёртка проверок в аренду тяжёлых задач воркера (docs/development.md,
# «Очередь тяжёлых задач»). Подключается через source.
#
#   lease_self_wrap KIND LABEL CMD ARGS...
#
# Перезапускает CMD под `canterlot-worker lease run --kind KIND --label LABEL`, если
# аренда ещё не взята. Бинарник: $CANTERLOT_WORKER_BIN, затем canterlot-worker в PATH,
# затем установка воркера $HOME/.local/opt/canterlot/current/bin/canterlot-worker.
# Без бинарника или со старым бинарником (нет подкоманды `lease`)
# печатает одну строку в stderr и возвращается: скрипт идёт дальше без аренды.
# Управляемый локальный запрет обслуживания (`CANTERLOT_ADMISSION_FENCE` или
# `$HOME/.local/state/canterlot-worker/admission-fence.json`) закрывает и обычный запуск,
# и запасной путь без бинарника/сокета; повреждённый запрет тоже отказ.
# CANTERLOT_NO_LEASE=1 отключает обёртку; CANTERLOT_LEASE_DRY=1 печатает решение и
# завершает скрипт (для тестов классификации).
_lease_admission_open() {
    local path="" marker="" base="" dir="" explicit=0 state=""
    if [[ -n "${CANTERLOT_ADMISSION_FENCE:-}" ]]; then
        path=$CANTERLOT_ADMISSION_FENCE
        explicit=1
    elif [[ -n "${HOME:-}" ]]; then
        local default="${HOME}/.local/state/canterlot-worker/admission-fence.json"
        local default_marker="${HOME}/.local/state/canterlot-worker/admission-fence.managed"
        if [[ -e "$default" || -L "$default" || -e "$default_marker" || -L "$default_marker" ]]; then
            path=$default
        fi
    fi
    [[ -n "$path" ]] || return 0
    if [[ "$path" == */* ]]; then
        dir=${path%/*}
        base=${path##*/}
    else
        dir=.
        base=$path
    fi
    if [[ "$base" == ?*.* ]]; then
        base=${base%.*}
    fi
    marker="${dir}/${base}.managed"
    if [[ ! -e "$path" && ! -L "$path" ]]; then
        if (( explicit )) || [[ -e "$marker" || -L "$marker" ]]; then
            echo "canterlot lease: admission fence is missing" >&2
            return 75
        fi
        return 0
    fi
    if ! state="$(python3 -I - "$path" "$marker" <<'PY'
import json, os, sys, uuid

path, marker = sys.argv[1], sys.argv[2]
fail = lambda: sys.exit(2)

def is_uuid(value):
    if type(value) is not str:
        return False
    try:
        parsed = uuid.UUID(value)
    except Exception:
        return False
    return parsed.int != 0 and str(parsed) == value

def is_int(value):
    return type(value) is int

if os.path.islink(path) or not os.path.isfile(path):
    fail()
if os.path.islink(marker) or not os.path.isfile(marker):
    fail()
try:
    if open(marker, 'rb').read() != b'1\n':
        fail()
    doc = json.load(open(path, encoding='utf-8'))
except Exception:
    fail()
required = {
    'version', 'installation_id', 'participant_id', 'active',
    'last_operation_id', 'last_round', 'process_generation', 'lease_generation',
    'issued', 'unknown_jobs', 'issued_leases',
}
if type(doc) is not dict or set(doc) != required:
    fail()
if not is_int(doc['version']) or doc['version'] != 1:
    fail()
if not is_uuid(doc['installation_id']) or not is_uuid(doc['participant_id']):
    fail()
if type(doc['active']) is not bool:
    fail()
if not is_int(doc['last_round']) or doc['last_round'] < 0:
    fail()
op = doc['last_operation_id']
if op is not None and not is_uuid(op):
    fail()
for key in ('process_generation', 'lease_generation'):
    value = doc[key]
    if value is not None and not is_uuid(value):
        fail()
issued, unknown, leases = doc['issued'], doc['unknown_jobs'], doc['issued_leases']
if type(issued) is not list or type(unknown) is not list or type(leases) is not list:
    fail()
if len(issued) > 4096 or len(unknown) > 4096 or len(leases) > 4096:
    fail()
seen = set()
for item in issued:
    if type(item) is not dict or set(item) != {'job_id', 'attempt', 'command_id', 'dispatch_attempt', 'lease'}:
        fail()
    if not is_uuid(item['job_id']) or not is_uuid(item['command_id']):
        fail()
    if not is_int(item['attempt']) or item['attempt'] < 1:
        fail()
    if not is_int(item['dispatch_attempt']) or item['dispatch_attempt'] < 0:
        fail()
    if item['lease'] not in ('none', 'build', 'gate'):
        fail()
    key = (item['job_id'], item['attempt'])
    if key in seen:
        fail()
    seen.add(key)
seen = set()
for item in unknown:
    if type(item) is not dict or set(item) != {'job_id', 'attempt'}:
        fail()
    if not is_uuid(item['job_id']) or not is_int(item['attempt']) or item['attempt'] < 1:
        fail()
    key = (item['job_id'], item['attempt'])
    if key in seen:
        fail()
    seen.add(key)
for item in leases:
    if type(item) is not dict:
        fail()
    keys = set(item)
    if not keys.issubset({'lease_id', 'wrapper_pid', 'start_ticks', 'kind', 'requested_at_ms'}):
        fail()
    if not {'wrapper_pid', 'start_ticks', 'kind', 'requested_at_ms'}.issubset(keys):
        fail()
    if 'lease_id' in item and item['lease_id'] is not None:
        if type(item['lease_id']) is not str or not item['lease_id']:
            fail()
    if not is_int(item['wrapper_pid']) or item['wrapper_pid'] < 1:
        fail()
    if not is_int(item['start_ticks']) or item['start_ticks'] < 0:
        fail()
    if item['kind'] not in ('build', 'gate'):
        fail()
    if not is_int(item['requested_at_ms']) or item['requested_at_ms'] < 0:
        fail()
active = doc['active']
if active:
    if op is None or doc['last_round'] < 1:
        fail()
    if doc['process_generation'] is None or doc['lease_generation'] is None:
        fail()
else:
    if doc['process_generation'] is not None or doc['lease_generation'] is not None:
        fail()
    if issued or unknown or leases:
        fail()
    if doc['last_round'] == 0:
        if op is not None:
            fail()
    elif op is None:
        fail()
print('closed' if active else 'open')
PY
)"; then
        echo "canterlot lease: admission fence is corrupt or unavailable" >&2
        return 75
    fi
    case "$state" in
        open) return 0 ;;
        closed)
            echo "canterlot lease: admission is closed for maintenance" >&2
            return 75
            ;;
        *)
            echo "canterlot lease: admission fence is corrupt or unavailable" >&2
            return 75
            ;;
    esac
}

lease_self_wrap() {
    local kind=$1 label=$2
    shift 2
    local reason="" bin=""
    _lease_admission_open || return $?
    if [[ -n "${CANTERLOT_LEASE_HELD:-}" ]]; then
        reason=held
    fi
    if [[ -n "${reason}" ]]; then
        :
    elif [[ "${CANTERLOT_NO_LEASE:-}" == 1 ]]; then
        reason=disabled
    else
        bin="${CANTERLOT_WORKER_BIN:-}"
        if [[ -z "$bin" || ! -x "$bin" ]]; then
            bin=$(command -v canterlot-worker 2>/dev/null || true)
        fi
        if [[ -z "$bin" && -n "${HOME:-}" ]]; then
            local installed="$HOME/.local/opt/canterlot/current/bin/canterlot-worker"
            if [[ -x "$installed" ]]; then
                bin=$installed
            fi
        fi
        if [[ -z "$bin" ]]; then
            reason=no-binary
        elif ! "$bin" lease --help >/dev/null 2>&1; then
            reason=old-binary
        fi
    fi
    if [[ "${CANTERLOT_LEASE_DRY:-}" == 1 ]]; then
        printf 'canterlot lease dry: kind=%s wrap=%s\n' "$kind" "${reason:-yes}"
        exit 0
    fi
    # Проверка бинарника могла ждать; перед запасным запуском запрет читается заново.
    if [[ -n "$reason" ]]; then
        _lease_admission_open || return $?
    fi
    case "$reason" in
        "") exec "$bin" lease run --kind "$kind" --label "$label" -- "$@" ;;
        no-binary)
            echo "canterlot lease: canterlot-worker not found, running without lease" >&2
            export CANTERLOT_LEASE_HELD=unleased
            ;;
        old-binary)
            echo "canterlot lease: $bin has no lease subcommand, running without lease" >&2
            export CANTERLOT_LEASE_HELD=unleased
            ;;
    esac
}
