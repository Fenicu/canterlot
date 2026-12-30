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
_lease_resolve_fence() {
    _LA_PATH=""
    _LA_MARKER=""
    _LA_LOCK=""
    _LA_FALLBACKS=""
    _LA_STATE=""
    _LA_EXPLICIT=0
    if [[ -n "${CANTERLOT_ADMISSION_FENCE:-}" ]]; then
        _LA_PATH=$CANTERLOT_ADMISSION_FENCE
        _LA_EXPLICIT=1
    elif [[ -n "${HOME:-}" ]]; then
        local default="${HOME}/.local/state/canterlot-worker/admission-fence.json"
        local default_marker="${HOME}/.local/state/canterlot-worker/admission-fence.managed"
        if [[ -e "$default" || -L "$default" || -e "$default_marker" || -L "$default_marker" ]]; then
            _LA_PATH=$default
        fi
    fi
    [[ -n "$_LA_PATH" ]] || return 0
    local dir base
    if [[ "$_LA_PATH" == */* ]]; then
        dir=${_LA_PATH%/*}
        base=${_LA_PATH##*/}
    else
        dir=.
        base=$_LA_PATH
    fi
    if [[ "$base" == ?*.* ]]; then
        base=${base%.*}
    fi
    _LA_MARKER="${dir}/${base}.managed"
    _LA_LOCK="${dir}/${base}.lock"
    _LA_FALLBACKS="${dir}/${base}.fallbacks.json"
}

_lease_find_worker_bin() {
    local bin="${CANTERLOT_WORKER_BIN:-}"
    if [[ -z "$bin" || ! -x "$bin" ]]; then
        bin=$(command -v canterlot-worker 2>/dev/null || true)
    fi
    if [[ -z "$bin" && -n "${HOME:-}" ]]; then
        local installed="$HOME/.local/opt/canterlot/current/bin/canterlot-worker"
        if [[ -x "$installed" ]]; then
            bin=$installed
        fi
    fi
    printf '%s' "$bin"
}

# Запасная проверка схемы для старых/недоступных бинарников воркера. Новый бинарник
# отвечает через скрытую `lease admission`, поэтому основной путь не дублирует Rust.
_lease_admission_python() {
    local mode=$1
    local pid=${2:-0}
    local out="" rc=0
    out="$(python3 -I - "$mode" "$_LA_PATH" "$_LA_MARKER" "$_LA_LOCK" "$_LA_FALLBACKS" "$pid" <<'PY'
import fcntl, json, os, sys, uuid

mode, path, marker, lock_path, registry_path, raw_pid = sys.argv[1:]
caller_pid = int(raw_pid)


class Invalid(Exception):
    pass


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


def regular_file(path):
    try:
        st = os.lstat(path)
    except OSError:
        return False
    return os.path.isfile(path) and not os.path.islink(path) and st.st_mode & 0o170000 == 0o100000


def proc_stat(pid):
    try:
        text = open(f'/proc/{pid}/stat', encoding='utf-8').read()
    except OSError:
        return None
    end = text.rfind(')')
    if end < 0:
        return None
    fields = text[end + 1:].split()
    if len(fields) < 20:
        return None
    try:
        return fields[0], int(fields[1]), int(fields[19])
    except ValueError:
        return None


def alive(pid, start_ticks):
    if pid <= 0 or start_ticks <= 0:
        return False
    info = proc_stat(pid)
    if info is None:
        return False
    state, _, ticks = info
    return state not in ('Z', 'X') and ticks == start_ticks


def load_fence():
    if not regular_file(path) or not regular_file(marker):
        raise Invalid()
    try:
        if open(marker, 'rb').read() != b'1\n':
            raise Invalid()
        doc = json.load(open(path, encoding='utf-8'))
    except Invalid:
        raise
    except Exception:
        raise Invalid()
    required = {
        'version', 'installation_id', 'participant_id', 'active',
        'last_operation_id', 'last_round', 'process_generation', 'lease_generation',
        'issued', 'unknown_jobs', 'issued_leases',
    }
    allowed = required | {'issued_fallbacks', 'lease_observer_expected', 'lease_observation_lost'}
    if type(doc) is not dict or not required.issubset(doc) or not set(doc).issubset(allowed):
        raise Invalid()
    if not is_int(doc['version']) or doc['version'] != 1:
        raise Invalid()
    if not is_uuid(doc['installation_id']) or not is_uuid(doc['participant_id']):
        raise Invalid()
    if type(doc['active']) is not bool:
        raise Invalid()
    if not is_int(doc['last_round']) or doc['last_round'] < 0:
        raise Invalid()
    op = doc['last_operation_id']
    if op is not None and not is_uuid(op):
        raise Invalid()
    for key in ('process_generation', 'lease_generation'):
        value = doc[key]
        if value is not None and not is_uuid(value):
            raise Invalid()
    issued = doc['issued']
    unknown = doc['unknown_jobs']
    leases = doc['issued_leases']
    fallbacks = doc.get('issued_fallbacks', [])
    expected = doc.get('lease_observer_expected', False)
    lost = doc.get('lease_observation_lost', False)
    if type(issued) is not list or type(unknown) is not list or type(leases) is not list or type(fallbacks) is not list:
        raise Invalid()
    if type(expected) is not bool or type(lost) is not bool or (lost and not expected):
        raise Invalid()
    if len(issued) > 4096 or len(unknown) > 4096 or len(leases) > 4096 or len(fallbacks) > 4096:
        raise Invalid()
    seen = set()
    for item in issued:
        if type(item) is not dict or set(item) != {'job_id', 'attempt', 'command_id', 'dispatch_attempt', 'lease'}:
            raise Invalid()
        if not is_uuid(item['job_id']) or not is_uuid(item['command_id']):
            raise Invalid()
        if not is_int(item['attempt']) or item['attempt'] < 1:
            raise Invalid()
        if not is_int(item['dispatch_attempt']) or item['dispatch_attempt'] < 0:
            raise Invalid()
        if item['lease'] not in ('none', 'build', 'gate'):
            raise Invalid()
        key = (item['job_id'], item['attempt'])
        if key in seen:
            raise Invalid()
        seen.add(key)
    seen = set()
    for item in unknown:
        if type(item) is not dict or set(item) != {'job_id', 'attempt'}:
            raise Invalid()
        if not is_uuid(item['job_id']) or not is_int(item['attempt']) or item['attempt'] < 1:
            raise Invalid()
        key = (item['job_id'], item['attempt'])
        if key in seen:
            raise Invalid()
        seen.add(key)
    for item in leases:
        if type(item) is not dict:
            raise Invalid()
        keys = set(item)
        if not keys.issubset({'lease_id', 'wrapper_pid', 'start_ticks', 'kind', 'requested_at_ms'}):
            raise Invalid()
        if not {'wrapper_pid', 'start_ticks', 'kind', 'requested_at_ms'}.issubset(keys):
            raise Invalid()
        if 'lease_id' in item and item['lease_id'] is not None:
            if type(item['lease_id']) is not str or not item['lease_id']:
                raise Invalid()
        if not is_int(item['wrapper_pid']) or item['wrapper_pid'] < 1:
            raise Invalid()
        if not is_int(item['start_ticks']) or item['start_ticks'] < 0:
            raise Invalid()
        if item['kind'] not in ('build', 'gate'):
            raise Invalid()
        if not is_int(item['requested_at_ms']) or item['requested_at_ms'] < 0:
            raise Invalid()
    fids, fprocs = set(), set()
    for item in fallbacks:
        if type(item) is not dict or set(item) != {'fallback_id', 'pid', 'start_ticks'}:
            raise Invalid()
        if not is_uuid(item['fallback_id']):
            raise Invalid()
        if not is_int(item['pid']) or item['pid'] < 1:
            raise Invalid()
        if not is_int(item['start_ticks']) or item['start_ticks'] < 1:
            raise Invalid()
        if item['fallback_id'] in fids or (item['pid'], item['start_ticks']) in fprocs:
            raise Invalid()
        fids.add(item['fallback_id'])
        fprocs.add((item['pid'], item['start_ticks']))
    if doc['active']:
        if op is None or doc['last_round'] < 1:
            raise Invalid()
        if doc['process_generation'] is None or doc['lease_generation'] is None:
            raise Invalid()
    else:
        if doc['process_generation'] is not None or doc['lease_generation'] is not None:
            raise Invalid()
        if issued or unknown or leases or fallbacks or expected or lost:
            raise Invalid()
        if doc['last_round'] == 0:
            if op is not None:
                raise Invalid()
        elif op is None:
            raise Invalid()
    return doc


def load_registry():
    if not os.path.exists(registry_path):
        return {'version': 1, 'fallbacks': []}
    if not regular_file(registry_path):
        raise Invalid()
    try:
        doc = json.load(open(registry_path, encoding='utf-8'))
    except Exception:
        raise Invalid()
    if type(doc) is not dict or set(doc) != {'version', 'fallbacks'}:
        raise Invalid()
    if not is_int(doc['version']) or doc['version'] != 1 or type(doc['fallbacks']) is not list or len(doc['fallbacks']) > 4096:
        raise Invalid()
    fids, fprocs = set(), set()
    for item in doc['fallbacks']:
        if type(item) is not dict or set(item) != {'fallback_id', 'pid', 'start_ticks'}:
            raise Invalid()
        if not is_uuid(item['fallback_id']):
            raise Invalid()
        if not is_int(item['pid']) or item['pid'] < 1:
            raise Invalid()
        if not is_int(item['start_ticks']) or item['start_ticks'] < 1:
            raise Invalid()
        if item['fallback_id'] in fids or (item['pid'], item['start_ticks']) in fprocs:
            raise Invalid()
        fids.add(item['fallback_id'])
        fprocs.add((item['pid'], item['start_ticks']))
    return doc


def ancestor_start(pid):
    current = os.getpid()
    seen = set()
    for _ in range(256):
        if current <= 0 or current in seen:
            return None
        seen.add(current)
        info = proc_stat(current)
        if info is None:
            return None
        _, parent, ticks = info
        if current == pid:
            return ticks
        if parent <= 0 or parent == current:
            return None
        current = parent
    return None


def write_atomic(path, data):
    directory = os.path.dirname(path) or '.'
    name = os.path.basename(path)
    temporary = os.path.join(directory, f'.{name}.{uuid.uuid4()}.tmp')
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, 'wb') as file:
            file.write(data)
            file.flush()
            os.fsync(file.fileno())
        os.replace(temporary, path)
        dir_fd = os.open(directory, os.O_RDONLY)
        try:
            os.fsync(dir_fd)
        finally:
            os.close(dir_fd)
    except Exception:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


try:
    if not os.path.exists(path) and not os.path.islink(path):
        raise Invalid()
    flags = os.O_RDWR | os.O_CREAT
    if hasattr(os, 'O_NOFOLLOW'):
        flags |= os.O_NOFOLLOW
    lock_fd = os.open(lock_path, flags, 0o600)
    try:
        fcntl.flock(lock_fd, fcntl.LOCK_EX if mode == 'register' else fcntl.LOCK_SH)
        doc = load_fence()
        if mode == 'check':
            if doc['active']:
                sys.exit(75)
            print('open')
            sys.exit(0)
        if doc['active']:
            sys.exit(75)
        if caller_pid <= 0:
            raise Invalid()
        caller_ticks = ancestor_start(caller_pid)
        if caller_ticks is None or caller_ticks <= 0:
            raise Invalid()
        registry = load_registry()
        registry['fallbacks'] = [item for item in registry['fallbacks'] if alive(item['pid'], item['start_ticks'])]
        if any(item['pid'] == caller_pid and item['start_ticks'] == caller_ticks for item in registry['fallbacks']):
            print('registered')
            sys.exit(0)
        if len(registry['fallbacks']) >= 4096:
            raise Invalid()
        registry['fallbacks'].append({
            'fallback_id': str(uuid.uuid4()),
            'pid': caller_pid,
            'start_ticks': caller_ticks,
        })
        payload = json.dumps(registry, separators=(',', ':')).encode('utf-8')
        write_atomic(registry_path, payload)
        print('registered')
        sys.exit(0)
    finally:
        os.close(lock_fd)
except Invalid:
    sys.exit(2)
except Exception:
    sys.exit(2)
PY
)" || rc=$?
    if (( rc == 75 )); then
        echo "canterlot lease: admission is closed for maintenance" >&2
        return 75
    fi
    if (( rc != 0 )); then
        echo "canterlot lease: admission fence is corrupt or unavailable" >&2
        return 75
    fi
    case "$mode" in
        check)
            [[ "$out" == "open" ]] || {
                echo "canterlot lease: admission fence is corrupt or unavailable" >&2
                return 75
            }
            _LA_STATE=open
            ;;
        register)
            [[ "$out" == "registered" ]] || {
                echo "canterlot lease: admission fence is corrupt or unavailable" >&2
                return 75
            }
            _LA_STATE=registered
            ;;
    esac
    return 0
}

_lease_admission_check() {
    local bin=$1
    _lease_resolve_fence
    [[ -n "$_LA_PATH" ]] || {
        _LA_STATE=unmanaged
        return 0
    }
    if [[ ! -e "$_LA_PATH" && ! -L "$_LA_PATH" ]]; then
        if (( _LA_EXPLICIT )) || [[ -e "$_LA_MARKER" || -L "$_LA_MARKER" ]]; then
            echo "canterlot lease: admission fence is missing" >&2
            return 75
        fi
        return 0
    fi
    local out="" rc=0
    if [[ -n "$bin" && -x "$bin" ]]; then
        out="$("$bin" lease admission 2>/dev/null)" || rc=$?
        if (( rc == 0 )); then
            case "$out" in
                open|prior)
                    _LA_STATE=$out
                    return 0
                    ;;
            esac
        elif (( rc == 75 )); then
            echo "canterlot lease: admission is closed or unavailable" >&2
            return 75
        fi
        rc=0
        out=""
    fi
    _lease_admission_python check
}

_lease_admission_register() {
    local bin=$1 pid=$2
    _lease_resolve_fence
    [[ -n "$_LA_PATH" ]] || return 0
    if [[ ! -e "$_LA_PATH" && ! -L "$_LA_PATH" ]]; then
        if (( _LA_EXPLICIT )) || [[ -e "$_LA_MARKER" || -L "$_LA_MARKER" ]]; then
            echo "canterlot lease: admission fence is missing" >&2
            return 75
        fi
        return 0
    fi
    local out="" rc=0
    if [[ -n "$bin" && -x "$bin" ]]; then
        out="$("$bin" lease admission --register-fallback --pid "$pid" 2>/dev/null)" || rc=$?
        if (( rc == 0 )); then
            case "$out" in
                registered|prior)
                    _LA_STATE=$out
                    return 0
                    ;;
            esac
        elif (( rc == 75 )); then
            echo "canterlot lease: admission is closed or unavailable" >&2
            return 75
        fi
        rc=0
        out=""
    fi
    _lease_admission_python register "$pid"
}

lease_self_wrap() {
    local kind=$1 label=$2
    shift 2
    local reason="" bin=""
    bin=$(_lease_find_worker_bin)
    _lease_admission_check "$bin" || return $?
    if [[ -n "${CANTERLOT_LEASE_HELD:-}" ]]; then
        reason=held
    fi
    if [[ -n "${reason}" ]]; then
        :
    elif [[ "${CANTERLOT_NO_LEASE:-}" == 1 ]]; then
        reason=disabled
    else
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
    case "$reason" in
        "") exec "$bin" lease run --kind "$kind" --label "$label" -- "$@" ;;
        held)
            # На открытом управляемом запрете устаревшая/унаследованная HELD тоже
            # регистрирует процесс до продолжения; закрытый запрет уже проверен выше.
            if [[ -n "${_LA_PATH:-}" && "${_LA_STATE:-}" == "open" ]]; then
                _lease_admission_register "$bin" "$$" || return $?
            fi
            ;;
        no-binary)
            _lease_admission_register "$bin" "$$" || return $?
            echo "canterlot lease: canterlot-worker not found, running without lease" >&2
            export CANTERLOT_LEASE_HELD=unleased
            ;;
        old-binary)
            _lease_admission_register "$bin" "$$" || return $?
            echo "canterlot lease: $bin has no lease subcommand, running without lease" >&2
            export CANTERLOT_LEASE_HELD=unleased
            ;;
        disabled) _lease_admission_register "$bin" "$$" || return $? ;;
    esac
}
