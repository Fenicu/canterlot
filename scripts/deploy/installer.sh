#!/usr/bin/env bash
# Драйвер принятого хоста установщика для scripts/release.sh ship.
#
#   installer.sh detect
#   installer.sh pin    --dist DIR --version X.Y.Z --sha12 SHA --session DIR
#   installer.sh verify --dist DIR --version X.Y.Z --sha12 SHA --session DIR
#   installer.sh preflight --dist DIR --version X.Y.Z --sha12 SHA --session DIR --origin URL
#   installer.sh stage  --dist DIR --version X.Y.Z --sha12 SHA --session DIR
#   installer.sh hub    --dist DIR --version X.Y.Z --sha12 SHA --session DIR --origin URL
#   installer.sh worker --dist DIR --version X.Y.Z --sha12 SHA --session DIR --origin URL
#   installer.sh live   --version X.Y.Z --sha12 SHA --session DIR --origin URL \
#                       --hub-record ID --worker-record ID
#   installer.sh reconcile --dist DIR --version X.Y.Z --sha12 SHA --session DIR \
#                       --hub-record ID --worker-record ID [--maintenance-dir DIR]
#   installer.sh reconcile-rollback --dist DIR --version X.Y.Z --sha12 SHA --session DIR \
#                       --origin URL [--maintenance-dir DIR]
#   installer.sh compat-build --session DIR --version X.Y.Z --sha12 SHA --origin URL
#   installer.sh stable --session DIR --version X.Y.Z --sha12 SHA --origin URL \
#                       --compat-sha256 HASH
#   installer.sh stable-payload --dist DIR --session DIR --version X.Y.Z --sha12 SHA \
#                       --origin URL --compat-sha256 HASH --stable-sha256 HASH
#   installer.sh window --dist DIR --session DIR --version X.Y.Z --sha12 SHA --origin URL \
#                       --compat-sha256 HASH --stable-sha256 HASH [--with-backup [--previous-window DIR]]
#
# Проверки только читают хост; пишет этот драйвер лишь точный staging на хосте хаба,
# распакованную утилиту целевой версии у воркера и файлы сеанса под --session.
# Никакой нативной обвязки (stage.sh, fastpath, cutover, SQL по нативной базе) здесь
# нет: хаб обновляет установленная утилита `canterlot update --from-dir`, воркер —
# доверенная утилита целевого выпуска, распакованная из publish.
#
# Коды выхода: 0 — успех; 1 — операция отправлена и достоверно не удалась; 2 — отказ
# до отправки (ничего не менялось); 3 — исход отправленной операции неоднозначен.
set -euo pipefail
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
if [[ ${1:-} == --prepared-here && ( ${2:-} == window || ${2:-} == hub ) ]]; then
    # Новый драйвер, но конфигурация и HEAD — из проверенного чекаута выпуска.
    REPO_ROOT=$PWD
    shift
fi
# shellcheck disable=SC1091 # путь к deploy.conf задаётся рабочей копией
source "${REPO_ROOT}/scripts/deploy/deploy.conf"

HUB_ROOT="${INSTALLER_HUB_ROOT%/}"
[[ -n ${HUB_ROOT} ]] || HUB_ROOT="/"
WORKER_HOME="${INSTALLER_WORKER_HOME%/}"
HUB_OPS="/var/lib/canterlot/ops"
HUB_COMPOSE="/etc/canterlot/compose/compose.yaml"
HUB_CONFIG="/etc/canterlot/hub/hub.toml"

ts() { date -u +%H:%M:%S; }
log() { printf '[installer %s] %s\n' "$(ts)" "$*"; }
die() {
    printf '[installer %s] REFUSED: %s\n' "$(ts)" "$*" >&2
    exit 2
}
# Строка одной строкой: в состояние и итог она попадает как значение.
one_line() { printf '%s' "$1" | tr '\n\r' '  '; }
shq() {
    local s="$1"
    s="${s//\'/\'\\\'\'}"
    printf "'%s'" "${s}"
}
# Путь хоста от корня раскладки. В работе корень `/`; стенд подменяет его целиком.
host_path() {
    local path="$1"
    if [[ $HUB_ROOT == "/" ]]; then
        printf '%s' "$path"
    elif [[ $path == "$HUB_ROOT"/* ]]; then
        printf '%s' "$path"
    else
        printf '%s%s' "$HUB_ROOT" "$path"
    fi
}
worker_path() { printf '%s%s' "$WORKER_HOME" "$1"; }

remote() { ssh -n -o BatchMode=yes -o ConnectTimeout=10 "${HUB_SSH}" "$@" </dev/null; }
remote_pipe() { ssh -o BatchMode=yes -o ConnectTimeout=30 "${HUB_SSH}" "$@"; }
# Одна удалённая команда без stdin; сбой транспорта отличается от ответа хоста.
remote_out() {
    local out
    out="$(remote "$1")" || return 3
    printf '%s' "${out}"
}
remote_test() {
    local path="$1" out
    out="$(remote "if [ -e $(shq "${path}") ] || [ -L $(shq "${path}") ]; then echo yes; else echo no; fi")" || return 3
    case "${out}" in
        yes) return 0 ;;
        no) return 1 ;;
        *) return 3 ;;
    esac
}
remote_readlink() {
    local out
    out="$(remote "readlink -f $(shq "$1")")" || return 3
    [[ -n ${out} ]] || return 3
    printf '%s' "${out}"
}
remote_sha() {
    local out
    out="$(remote "sha256sum $(shq "$1")")" || return 3
    printf '%s' "${out%% *}"
}

TMP="$(mktemp -d "${TMPDIR:-/tmp}/canterlot-installer.XXXXXX")" || exit 2
trap 'rm -rf -- "${TMP}"' EXIT
SESSION=""
DIST=""
VER=""
SHA12=""
ORIGIN="${SITE_ORIGIN:-}"
COMPAT_SHA256=""
STABLE_SHA256=""
WINDOW_SHA256=""
WITH_BACKUP=no
PREVIOUS_WINDOW=""
MAINTENANCE_DIR=""
ALLOW_MANAGED_ACTIVITY=no
MAINTENANCE_MIN_VERSION="1.83.0"
MAX_AGE="${INSTALLER_SNAPSHOT_MAX_AGE_H:-24}"
GRPC_PORT="${INSTALLER_GRPC_PORT:-7443}"
SNAPSHOT_WAIT="${INSTALLER_SNAPSHOT_WAIT_S:-900}"
SNAPSHOT_POLL="${INSTALLER_SNAPSHOT_POLL_S:-10}"
UPDATE_TIMEOUT="${INSTALLER_UPDATE_TIMEOUT:-1800}"
HUB_WAIT="${INSTALLER_HUB_WAIT:-180}"
MIN_FREE_MB="${INSTALLER_MIN_FREE_MB:-2048}"
COMPAT_TIMEOUT="${INSTALLER_COMPAT_TIMEOUT:-600}"
COMPAT_TEST_NAME="spec_compat::new_control_side_speaks_to_the_old_release_binary"

need_value() { [[ -n ${!1:-} ]] || die "$2"; }
require_version() {
    [[ ${VER} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--version must be X.Y.Z"
    [[ ${SHA12} =~ ^[0-9a-f]{12}$ ]] || die "--sha12 must be 12 hex characters"
}
version_key() {
    local major minor patch
    IFS=. read -r major minor patch <<<"$1"
    # Число без ведущих нулей: call sites сравнивают его арифметически, а ведущий
    # ноль там был бы восьмеричной записью.
    printf '%d' "$((10#${major} * 1000000000000 + 10#${minor} * 1000000 + 10#${patch}))"
}

require_sha256() {
    [[ ${!1:-} =~ ^[0-9a-f]{64}$ ]] || die "$2 must be 64 lowercase hex characters"
}
file_sha() { sha256sum "$1" 2>/dev/null | cut -d' ' -f1; }
file_fact() { sed -n "s/^$2=//p" "$1" 2>/dev/null | sed -n 1p; }

# Файл состояния пишется один раз: повтор с другим содержимым — отказ, а не
# перезапись закреплённых доказательств.
install_file_immutable() {
    local new="$1" target="$2" label="$3"
    if [[ -f ${target} ]]; then
        cmp -s "${new}" "${target}" \
            || die "${label} changed since it was pinned; refusing to replace it"
        rm -f -- "${new}"
    else
        mv -fT -- "${new}" "${target}" || die "cannot write ${label}"
    fi
}

session_compat_bin() { printf '%s/spec-compat.bin' "${SESSION}"; }
session_compat_facts() { printf '%s/spec-compat.facts' "${SESSION}"; }
session_stable_facts() { printf '%s/stable.facts' "${SESSION}"; }

# Закреплённые доказательства — обычные файлы в приватном каталоге, без
# символьных ссылок и доступа группы/остальных.
require_private_regular_file() {
    local path="$1" label="$2" mode
    [[ -f ${path} && ! -L ${path} ]] || die "${label} must be a regular non-symlink file"
    [[ -r ${path} ]] || die "${label} is not readable"
    mode="$(stat -c %a "${path}" 2>/dev/null)" || die "cannot read the mode of ${label}"
    [[ ${mode} =~ ^[0-7]{3,4}$ ]] || die "the mode of ${label} is unreadable: ${mode:-none}"
    if ((8#${mode} & 077 || 8#${mode} & 07000)); then
        die "${label} is accessible to group or others or has special bits (mode ${mode})"
    fi
    return 0
}

# Закреплённый исполняемый тест: факты, бинарь и ожидаемый хеш от №80.
compat_verify_pinned() {
    local expected="$1" facts bin sha test source actual
    [[ ${expected} =~ ^[0-9a-f]{64}$ ]] || die "--compat-sha256 must be 64 lowercase hex characters"
    facts="$(session_compat_facts)"
    bin="$(session_compat_bin)"
    [[ -f ${facts} ]] || die "no pinned spec_compat facts in ${SESSION}; run compat-build first"
    [[ -f ${bin} ]] || die "the pinned spec_compat binary is missing from ${SESSION}; it is never rebuilt in the window"
    require_private_regular_file "${facts}" "the pinned spec_compat facts"
    require_private_regular_file "${bin}" "the pinned spec_compat binary"
    [[ "$(file_fact "${facts}" format)" == "1" ]] || die "the pinned spec_compat facts have an unsupported format"
    [[ "$(file_fact "${facts}" sha12)" == "${SHA12}" ]] \
        || die "the pinned spec_compat belongs to commit $(file_fact "${facts}" sha12), not ${SHA12}"
    [[ "$(file_fact "${facts}" version)" == "${VER}" ]] \
        || die "the pinned spec_compat belongs to version $(file_fact "${facts}" version), not ${VER}"
    test="$(file_fact "${facts}" test_name)"
    [[ ${test} == "${COMPAT_TEST_NAME}" ]] \
        || die "the pinned spec_compat test is ${test:-missing}, not ${COMPAT_TEST_NAME}"
    [[ -x ${bin} ]] || die "the pinned spec_compat binary is not executable"
    sha="$(file_sha "${bin}")" || die "cannot hash the pinned spec_compat binary"
    [[ ${sha} == "${expected}" ]] \
        || die "the pinned spec_compat binary has sha256 ${sha}, not ${expected}"
    [[ "$(file_fact "${facts}" compat_sha256)" == "${sha}" ]] \
        || die "spec-compat.facts does not match its binary"
    source="$(file_fact "${facts}" source_sha)"
    [[ ${source} =~ ^[0-9a-f]{40}$ ]] || die "the pinned spec_compat records no full source commit"
    actual="$(git -C "${REPO_ROOT}" rev-parse --verify HEAD 2>/dev/null)" \
        || die "cannot read the current HEAD of ${REPO_ROOT}"
    [[ ${actual} =~ ^[0-9a-f]{40}$ ]] || die "the current HEAD ${actual} is not a full commit id"
    [[ ${actual} == "${source}" ]] \
        || die "the pinned spec_compat was built from ${source}, not the current HEAD ${actual}"
    [[ ${actual} == "${SHA12}"* ]] \
        || die "the current HEAD ${actual} does not match --sha12 ${SHA12}"
    COMPAT_BIN="${bin}"
    COMPAT_TEST="${test}"
}

stable_verify_pinned() {
    local expected="$1" facts
    [[ ${expected} =~ ^[0-9a-f]{64}$ ]] || die "--stable-sha256 must be 64 lowercase hex characters"
    facts="$(session_stable_facts)"
    [[ -f ${facts} ]] || die "no stable snapshot in ${SESSION}; run stable first"
    [[ "$(file_sha "${facts}")" == "${expected}" ]] \
        || die "the stable snapshot does not match --stable-sha256 ${expected}"
}

# Один настоящий запуск закреплённого теста против одного бинаря. Пропуск,
# игнорирование и нулевой набор тестов — отказ, а не успех.
compat_run_one() {
    local exe="$1" out rc=0
    [[ -x ${exe} ]] || die "the supervisor binary ${exe} is missing or not executable"
    log "spec_compat against ${exe}"
    out="$(TMPDIR=/tmp CANTERLOT_OLD_RELEASE_BIN="${exe}" timeout "${COMPAT_TIMEOUT}" \
        "${COMPAT_BIN}" --exact "${COMPAT_TEST}" 2>&1)" || rc=$?
    if ((rc != 0)); then
        die "spec_compat failed against ${exe}: $(printf '%s\n' "${out}" | tail -3 | tr '\n' ' ')"
    fi
    grep -Fqx "running 1 test" <<<"${out}" \
        || die "spec_compat against ${exe} did not run exactly one test: $(printf '%s\n' "${out}" | tail -3 | tr '\n' ' ')"
    grep -Fqx "test ${COMPAT_TEST} ... ok" <<<"${out}" \
        || die "spec_compat against ${exe} did not pass ${COMPAT_TEST}"
    grep -Fq "test result: ok. 1 passed;" <<<"${out}" \
        || die "spec_compat against ${exe} reported no passing test"
}

# Текущий бинарь управляющего воркера входит всегда: даже без живых исполнений
# цель обязана говорить с нынешним сопровождением. Живые — по каждому
# различному пути supervisor_exe.
collect_supervisor_bins() {
    local facts="$1" current="$2" exe canon
    {
        printf '%s\n' "${current}"
        sed -n 's/^worker_supervisor_exes=//p' "${facts}" | tr ',' '\n'
    } >"${TMP}/supervisors.raw"
    : >"${TMP}/supervisors.list"
    while IFS= read -r exe; do
        [[ -n ${exe} ]] || continue
        [[ -x ${exe} ]] || die "the supervisor binary ${exe} is missing or not executable"
        canon="$(readlink -f "${exe}" 2>/dev/null || true)"
        [[ -n ${canon} ]] || canon="${exe}"
        printf '%s\n' "${canon}" >>"${TMP}/supervisors.list"
    done <"${TMP}/supervisors.raw"
    LC_ALL=C sort -u "${TMP}/supervisors.list" -o "${TMP}/supervisors.list"
    [[ -s ${TMP}/supervisors.list ]] || die "no current supervisor binary to check"
}

compat_check_supervisors() {
    local exe
    collect_supervisor_bins "$1" "$2"
    while IFS= read -r exe; do
        [[ -n ${exe} ]] || continue
        compat_run_one "${exe}"
    done <"${TMP}/supervisors.list"
}

# Полный HEAD, на котором собран тест. Рабочее дерево обязано совпадать с ним:
# иначе закреплённый бинарь не доказывает совместимость выпускаемого коммита.
compat_source_head() {
    local full dirty
    full="$(git -C "${REPO_ROOT}" rev-parse --verify HEAD 2>/dev/null)" \
        || die "cannot read HEAD of ${REPO_ROOT} for compat-build"
    [[ ${full} =~ ^[0-9a-f]{40}$ ]] || die "HEAD ${full} is not a full commit id"
    [[ ${full} == "${SHA12}"* ]] || die "HEAD ${full} is not the commit ${SHA12} named by --sha12"
    dirty="$(git -C "${REPO_ROOT}" status --porcelain --untracked-files=all)" \
        || die "cannot read the worktree status for compat-build"
    [[ -z ${dirty} ]] || die "the worktree differs from HEAD (including untracked files); compat-build needs the exact commit"
    printf '%s' "${full}"
}

cmd_compat_build() {
    local full facts bin sha source out err exe
    require_version
    need_value SESSION "--session"
    need_value ORIGIN "SITE_ORIGIN"
    mkdir -p "${SESSION}"
    chmod 700 "${SESSION}"
    full="$(compat_source_head)"
    facts="$(session_compat_facts)"
    bin="$(session_compat_bin)"
    if [[ -f ${facts} ]]; then
        [[ "$(file_fact "${facts}" version)" == "${VER}" ]] \
            || die "the pinned spec_compat belongs to version $(file_fact "${facts}" version), not ${VER}"
        [[ "$(file_fact "${facts}" sha12)" == "${SHA12}" ]] \
            || die "the pinned spec_compat belongs to commit $(file_fact "${facts}" sha12), not ${SHA12}"
        sha="$(file_fact "${facts}" compat_sha256)"
        compat_verify_pinned "${sha}"
        source="$(file_fact "${facts}" source_sha)"
        [[ ${source} == "${full}" ]] \
            || die "the pinned spec_compat was built from ${source}, not the current HEAD ${full}"
        printf 'compat_sha256=%s\ncompat_bin=%s\ncompat_test=%s\nsource_sha=%s\n' \
            "${sha}" "${COMPAT_BIN}" "${COMPAT_TEST}" "${source}"
        return 0
    fi
    [[ ! -e ${bin} ]] \
        || die "an unpinned spec_compat binary exists in ${SESSION}; it is never trusted"
    out="${TMP}/cargo-artifacts.json"
    err="${TMP}/cargo-build.err"
    if ! (
        cd "${REPO_ROOT}" || exit 2
        if ! command -v cargo >/dev/null 2>&1; then
            # shellcheck disable=SC1090,SC1091 # cargo env появляется установщиком rust на машине
            { source "${HOME}/.cargo/env" 2>/dev/null || true; }
        fi
        command -v cargo >/dev/null 2>&1 || { echo "cargo is not installed" >&2; exit 2; }
        TMPDIR=/tmp cargo test --locked -p canterlot-worker --all-features --test it --no-run \
            --message-format json
    ) >"${out}" 2>"${err}"; then
        die "cargo test --no-run failed: $(tail -3 "${err}" | tr '\n' ' ')"
    fi
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" cargo-artifact --file "${out}" --target it \
        >"${TMP}/cargo-artifact.facts" || exit 2
    exe="$(file_fact "${TMP}/cargo-artifact.facts" compat_executable)"
    [[ -n ${exe} ]] || die "cargo JSON names no test executable"
    install -m 0700 "${exe}" "${TMP}/spec-compat.bin" || die "cannot copy the pinned test executable"
    "${TMP}/spec-compat.bin" --list >"${TMP}/spec-compat.list" 2>&1 \
        || die "the pinned test executable cannot list its tests"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" test-list --file "${TMP}/spec-compat.list" \
        --name "${COMPAT_TEST_NAME}" >"${TMP}/spec-compat-test.facts" || exit 2
    sha="$(file_sha "${TMP}/spec-compat.bin")"
    [[ ${sha} =~ ^[0-9a-f]{64}$ ]] || die "cannot hash the pinned test executable"
    mv -fT "${TMP}/spec-compat.bin" "${bin}" || die "cannot install the pinned test executable"
    cat >"${TMP}/spec-compat.facts" <<EOF
format=1
source_sha=${full}
sha12=${SHA12}
version=${VER}
test_name=${COMPAT_TEST_NAME}
compat_sha256=${sha}
EOF
    chmod 600 "${TMP}/spec-compat.facts"
    mv -fT "${TMP}/spec-compat.facts" "${facts}" || die "cannot install the pinned spec_compat facts"
    compat_verify_pinned "${sha}"
    printf 'compat_sha256=%s\ncompat_bin=%s\ncompat_test=%s\nsource_sha=%s\n' \
        "${sha}" "${COMPAT_BIN}" "${COMPAT_TEST}" "${full}"
}

# Живая база установщика против идентичности из записей операций. Только чтение.
stable_db_identity() {
    local sql out key want got
    sql="select (select system_identifier::text from pg_control_system()) || '|' || (select oid::text from pg_database where datname = current_database()) || '|' || installation_id || '|' || restore_generation || '|' || owner_id from installation"
    out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T postgres psql -U postgres -d canterlot -tAc $(shq "${sql}")")" \
        || die "cannot read the database identity from the installer stack"
    out="${out//[[:space:]]/}"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" db-identity --row "${out}" \
        >"${TMP}/db-identity.facts" || exit 2
    for key in system_identifier database_oid installation_id restore_generation owner_id; do
        want="$(file_fact "${TMP}/hub-baseline.facts" "ops_${key}")"
        got="$(file_fact "${TMP}/db-identity.facts" "db_${key}")"
        [[ -n ${want} ]] || die "the hub operation baseline names no ${key}"
        [[ ${want} == "${got}" ]] \
            || die "the live database identity differs from the operation records (${key})"
    done
    printf 'db_identity=ok\n'
}

# Стабильный снимок: хост, установленные файлы, БД и записи операций. Живые
# исполнения сюда не входят — окно снимет их отдельно. Активные задачи не
# запрещаются: этот шаг выполняется до тега.
stable_snapshot_facts() {
    local out="$1" current config web_version_file web_version_sha
    check_hub_root
    fetch_install_toml
    install_facts >"${TMP}/install.facts" || return 2
    local grpc manifest
    grpc="$(fact_get grpc_endpoint)"
    [[ ${grpc##*:} == "${GRPC_PORT}" ]] \
        || die "grpc_endpoint ${grpc} does not use the expected port ${GRPC_PORT}"
    manifest="$(fact_get manifest_dir)"
    [[ ${manifest} == "$(host_path /etc/canterlot/manifest)" ]] \
        || die "manifest_dir ${manifest} is not the mount documented for this stack"
    check_manifest_mount
    fetch_manifest
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" manifest --file "${TMP}/installation.toml" \
        >"${TMP}/manifest.facts"
    check_cli
    check_hub_versions
    destinations
    worker_destinations
    check_disk
    fetch_ops "$(host_path "${HUB_OPS}")" "${TMP}/hub-ops"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/hub-ops" \
        --role hub --out "${TMP}/hub-baseline-new.json" >"${TMP}/hub-baseline.facts"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" identity --dir "${TMP}/hub-ops" \
        --manifest "${TMP}/installation.toml" >"${TMP}/identity.facts"
    stable_db_identity >"${TMP}/db-identity.ok"
    web_version_file="$(host_path /opt/canterlot/web/build/_app/version.json)"
    web_version_sha="$(remote_sha "${web_version_file}")" \
        || die "cannot read the installed PWA version ${web_version_file}"
    [[ -n ${WORKER_HOME} ]] || die "INSTALLER_WORKER_HOME is empty"
    [[ ${EUID} -ne 0 ]] || die "the worker update runs as the ordinary worker user, not root"
    current="$(worker_path /.local/opt/canterlot/current)"
    config="$(worker_path /.config/canterlot/worker.toml)"
    [[ -e ${current} || -L ${current} ]] || die "no worker current at ${current}"
    [[ -f ${config} ]] || die "no worker config at ${config}"
    "${current}/bin/canterlot-worker" status --json --config "${config}" >"${TMP}/worker-status.json" \
        || die "cannot read the worker status"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" worker-snapshot --file "${TMP}/worker-status.json" \
        --out "${TMP}/worker-executions-stable.json" --version "${HUB_PREVIOUS}" \
        --hub-version "${HUB_PREVIOUS}" >"${TMP}/worker-status.facts" || exit 2
    check_worker_versions
    copy_worker_ops "${TMP}/worker-ops"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/worker-ops" \
        --role worker --prefix worker_ops_ --out "${TMP}/worker-baseline-new.json" \
        >"${TMP}/worker-baseline.facts"
    {
        printf 'format=1\n'
        printf 'version=%s\nsha12=%s\norigin=%s\nbackend=installer\n' "${VER}" "${SHA12}" "${ORIGIN}"
        printf 'install_toml=%s\ninstall_toml_sha256=%s\n' \
            "$(host_path /etc/canterlot/install.toml)" "$(file_sha "${TMP}/install.toml")"
        cat "${TMP}/install.facts"
        printf 'manifest_sha256=%s\n' "$(file_sha "${TMP}/installation.toml")"
        cat "${TMP}/manifest.facts"
        printf 'ctl_path=%s\nctl_target=%s\nctl_sha256=%s\n' \
            "$(host_path "${INSTALLER_CTL_PATH}")" "${CTL_TARGET}" "${CTL_SHA}"
        printf 'hub_previous=%s\nhub_previous_link=%s\nhub_previous_sha256=%s\n' \
            "${HUB_PREVIOUS}" "${HUB_PREVIOUS_LINK}" "${HUB_PREVIOUS_SHA}"
        printf 'web_previous=%s\nweb_previous_link=%s\nweb_version_sha256=%s\n' \
            "${WEB_PREVIOUS}" "${WEB_PREVIOUS_LINK}" "${web_version_sha}"
        printf 'worker_previous_link=%s\nworker_previous_sha256=%s\nworker_previous=%s\n' \
            "${WORKER_PREVIOUS_LINK}" "${WORKER_PREVIOUS_SHA}" "${WORKER_PREVIOUS_VERSION}"
        cat "${TMP}/hub-baseline.facts"
        cat "${TMP}/identity.facts"
        cat "${TMP}/worker-baseline.facts"
        cat "${TMP}/db-identity.facts"
        cat "${TMP}/db-identity.ok"
        printf 'destinations=clear\n'
    } >"${out}"
}

cmd_stable() {
    local stable new
    require_version
    need_value SESSION "--session"
    need_value ORIGIN "SITE_ORIGIN"
    require_sha256 COMPAT_SHA256 "--compat-sha256"
    mkdir -p "${SESSION}"
    chmod 700 "${SESSION}"
    compat_verify_pinned "${COMPAT_SHA256}"
    new="${TMP}/stable-new.facts"
    stable_snapshot_facts "${new}"
    compat_check_supervisors "${TMP}/worker-status.facts" \
        "$(worker_path /.local/opt/canterlot/current)/bin/canterlot-worker"
    install_file_immutable "${new}" "$(session_stable_facts)" "the stable snapshot"
    stable="$(file_sha "$(session_stable_facts)")"
    [[ ${stable} =~ ^[0-9a-f]{64}$ ]] || die "cannot hash the stable snapshot"
    printf 'stable_sha256=%s\nstable_facts=%s\ncompat_sha256=%s\n' \
        "${stable}" "$(session_stable_facts)" "${COMPAT_SHA256}"
}

# Закреплённый payload и постоянные preflight.facts. Список живых исполнений
# сюда не попадает: его снимет окно.
cmd_stable_payload() {
    local new preflight
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    need_value ORIGIN "SITE_ORIGIN"
    require_sha256 COMPAT_SHA256 "--compat-sha256"
    require_sha256 STABLE_SHA256 "--stable-sha256"
    mkdir -p "${SESSION}"
    chmod 700 "${SESSION}"
    compat_verify_pinned "${COMPAT_SHA256}"
    stable_verify_pinned "${STABLE_SHA256}"
    new="${TMP}/stable-now.facts"
    stable_snapshot_facts "${new}"
    cmp -s "${new}" "$(session_stable_facts)" \
        || die "the stable snapshot changed since it was pinned; nothing is newly pinned"
    rm -f -- "${new}"
    payload_pin >"${TMP}/payload.facts" || exit 2
    payload_verify >/dev/null || exit 2
    preflight="${TMP}/preflight-new.facts"
    {
        cat "$(session_stable_facts)"
        printf 'stable_sha256=%s\ncompat_sha256=%s\n' "${STABLE_SHA256}" "${COMPAT_SHA256}"
        cat "${TMP}/payload.facts"
        printf 'stage_dir=%s\n' "$(stage_path)"
    } >"${preflight}"
    install_file_immutable "${preflight}" "${SESSION}/preflight.facts" "the preflight facts"
    preflight="$(file_sha "${SESSION}/preflight.facts")"
    [[ ${preflight} =~ ^[0-9a-f]{64}$ ]] || die "cannot hash the preflight facts"
    printf 'preflight_sha256=%s\npreflight_facts=%s\nstable_sha256=%s\ncompat_sha256=%s\n' \
        "${preflight}" "${SESSION}/preflight.facts" "${STABLE_SHA256}" "${COMPAT_SHA256}"
    cat "${TMP}/payload.facts"
    printf 'stage_dir=%s\n' "$(stage_path)"
}

# Манифест набора базовых доказательств окна: потеря или подмена любого файла
# между повторами — отказ. Сам window.facts в набор не входит (он его описывает).
window_baseline_files() {
    printf '%s\n' stable.facts preflight.facts spec-compat.facts \
        identity.facts hub-baseline.json worker-baseline.json worker-executions.json
}

write_window_manifest() {
    local out="$1" name hash
    : >"${out}"
    while IFS= read -r name; do
        [[ -f ${SESSION}/${name} ]] || die "the window baseline file ${name} is missing"
        hash="$(file_sha "${SESSION}/${name}")"
        [[ ${hash} =~ ^[0-9a-f]{64}$ ]] || die "cannot hash the window baseline file ${name}"
        printf '%s  %s\n' "${hash}" "${name}" >>"${out}"
    done < <(window_baseline_files)
    LC_ALL=C sort -k2 -o "${out}" "${out}"
}

verify_window_manifest_if_present() {
    local manifest="${SESSION}/window.manifest" facts="${SESSION}/window.facts" line sum name actual
    if [[ -n $WINDOW_SHA256 ]]; then
        [[ -f $facts && ! -L $facts && $(file_sha "$facts") == "$WINDOW_SHA256" ]] \
            || die "the dispatch window no longer matches its pinned hash"
    fi
    if [[ ! -f ${manifest} ]]; then
        [[ ! -f ${facts} ]] || die "window.facts exists without window.manifest; the baseline set is not trustworthy"
        return 0
    fi
    [[ -f ${facts} ]] || die "window.manifest exists without window.facts"
    while IFS= read -r line; do
        [[ -n ${line} ]] || continue
        sum="${line%%  *}"
        name="${line#*  }"
        [[ ${sum} =~ ^[0-9a-f]{64}$ && -n ${name} ]] || die "the window baseline manifest is malformed"
        case "${name}" in
            */* | .* | "") die "the window baseline manifest names an unsafe path ${name}" ;;
        esac
        [[ -f ${SESSION}/${name} ]] || die "the window baseline file ${name} is missing"
        actual="$(file_sha "${SESSION}/${name}")"
        [[ ${actual} == "${sum}" ]] || die "the window baseline file ${name} changed since it was pinned"
    done <"${manifest}"
    [[ "$(file_fact "${facts}" baseline_sha256)" == "$(file_sha "${manifest}")" ]] \
        || die "window.facts does not describe the current window manifest"
    write_window_manifest "${TMP}/window.manifest.expected"
    cmp -s "${TMP}/window.manifest.expected" "${manifest}" \
        || die "the window baseline manifest does not list the expected baseline set"
    rm -f -- "${TMP}/window.manifest.expected"
}

# Новая ветка проверяет живую установку только с полным набором окна: потерянные
# доказательства — отказ, а не молчаливый возврат к традиционному набору.
require_split_window_evidence() {
    [[ "$(session_fact stable_sha256)" =~ ^[0-9a-f]{64}$ ]] || return 0
    [[ -f ${SESSION}/window.manifest && -f ${SESSION}/window.facts ]] \
        || die "the new branch has no window baseline evidence; refusing to verify the host"
}

# Окно: перечитать стабильный снимок, проверить staging и только теперь снять
# неизменную базу текущих исполнений и прогнать закреплённый тест. Cargo здесь
# не вызывается.
window_checks() {
    local stage new_worker current config prior
    local -a names=()
    compat_verify_pinned "${COMPAT_SHA256}"
    stable_verify_pinned "${STABLE_SHA256}"
    verify_window_manifest_if_present
    new_worker="${TMP}/stable-window.facts"
    stable_snapshot_facts "${new_worker}"
    cmp -s "${new_worker}" "$(session_stable_facts)" \
        || die "the stable snapshot changed since it was pinned; the window is not opened"
    rm -f -- "${new_worker}"
    [[ -f ${SESSION}/preflight.facts ]] \
        || die "no preflight facts in ${SESSION}; run stable-payload first"
    [[ "$(file_fact "${SESSION}/preflight.facts" stable_sha256)" == "${STABLE_SHA256}" ]] \
        || die "preflight.facts does not name the expected stable snapshot"
    [[ "$(file_fact "${SESSION}/preflight.facts" compat_sha256)" == "${COMPAT_SHA256}" ]] \
        || die "preflight.facts does not name the expected spec_compat"
    payload_verify_pinned || exit 2
    stage="$(stage_path)"
    remote_test "${stage}" || die "the staged payload ${stage} is missing"
    mapfile -t names < <(stage_files)
    verify_remote_tree "${stage}" "${names[@]}"
    current="$(worker_path /.local/opt/canterlot/current)"
    config="$(worker_path /.config/canterlot/worker.toml)"
    "${current}/bin/canterlot-worker" status --json --config "${config}" >"${TMP}/window-status.json" \
        || die "cannot read the worker status for the window"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" worker-snapshot --file "${TMP}/window-status.json" \
        --out "${TMP}/window-executions.json" --version "${HUB_PREVIOUS}" \
        --hub-version "${HUB_PREVIOUS}" >"${TMP}/window-status.facts" || exit 2
    if [[ -f ${SESSION}/worker-executions.json ]]; then
        python3 -I "${SCRIPT_DIR}/installer-evidence.py" worker-same \
            --a "${TMP}/window-executions.json" --b "${SESSION}/worker-executions.json" >/dev/null \
            || die "the current executions changed since the window baseline; the snapshot is not replaced"
    elif [[ ${pinned} == yes ]]; then
        die "the window baseline names no execution snapshot"
    fi
    if [[ -f ${SESSION}/identity.facts && ! -f ${SESSION}/worker-executions.json ]]; then
        die "identity facts exist without a pinned execution snapshot"
    fi
    for prior in "${PREVIOUS_WINDOW:+$PREVIOUS_WINDOW/worker-executions.json}" "${1:-}"; do
        [[ -n $prior ]] || continue
        python3 -I "${SCRIPT_DIR}/installer-evidence.py" worker-retained \
            --a "$prior" --b "${TMP}/window-executions.json" >/dev/null \
            || die "a retained execution changed its supervisor since the previous check"
    done
    # Живые проверки до любой постоянной фиксации: занятость не оставляет
    # полузакреплённое окно, а повтор после её снятия начинает с чистого места.
    check_worker_pid current
    check_caller_context "${TMP}/window-executions.json"
    check_worker_live 0 ""
    if [[ ${ALLOW_MANAGED_ACTIVITY:-no} != yes ]]; then
        reject_activity "${TMP}/window-executions.json"
    fi
    compat_check_supervisors "${TMP}/window-status.facts" "${current}/bin/canterlot-worker"
    fetch_ops "$(host_path "${HUB_OPS}")" "${TMP}/window-hub-ops"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/window-hub-ops" \
        --role hub --out "${TMP}/window-hub-baseline.json" >"${TMP}/window-hub-baseline.facts"
    hub_digest="$(file_fact "${TMP}/window-hub-baseline.facts" ops_digest)"
    [[ -n ${hub_digest} && ${hub_digest} == "$(file_fact "$(session_stable_facts)" ops_digest)" ]] \
        || die "the hub operation records changed since the stable snapshot"
    copy_worker_ops "${TMP}/window-worker-ops"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/window-worker-ops" \
        --role worker --prefix worker_ops_ --out "${TMP}/window-worker-baseline.json" \
        >"${TMP}/window-worker-baseline.facts"
    worker_digest="$(file_fact "${TMP}/window-worker-baseline.facts" worker_ops_digest)"
    [[ -n ${worker_digest} && ${worker_digest} == "$(file_fact "$(session_stable_facts)" worker_ops_digest)" ]] \
        || die "the worker operation records changed since the stable snapshot"
}

maintenance_session_dir() {
    if [[ -n ${MAINTENANCE_DIR} ]]; then
        printf '%s' "${MAINTENANCE_DIR}"
    else
        printf '%s' "${SESSION}"
    fi
}

maintenance_version_managed() {
    local version="$1"
    [[ ${version} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || return 1
    (( $(version_key "${version}") >= $(version_key "${MAINTENANCE_MIN_VERSION}") ))
}

maintenance_managed_mode() {
    local stable preflight prev preflight_prev stable_sha compat_sha
    stable="$(session_stable_facts)"
    preflight="${SESSION}/preflight.facts"
    [[ -f ${stable} && ! -L ${stable} ]] \
        || die "no pinned stable snapshot for the maintenance mode decision"
    [[ -f ${preflight} && ! -L ${preflight} ]] \
        || die "no pinned preflight facts for the maintenance mode decision"
    prev="$(file_fact "${stable}" hub_previous)"
    preflight_prev="$(file_fact "${preflight}" hub_previous)"
    [[ ${prev} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
        || die "the pinned stable snapshot names no installed version for maintenance"
    [[ ${preflight_prev} == "${prev}" ]] \
        || die "the pinned stable and preflight facts name different installed versions"
    stable_sha="$(file_fact "${preflight}" stable_sha256)"
    compat_sha="$(file_fact "${preflight}" compat_sha256)"
    if [[ -n ${stable_sha} ]]; then
        [[ ${stable_sha} =~ ^[0-9a-f]{64}$ && "$(file_sha "${stable}")" == "${stable_sha}" ]] \
            || die "the pinned preflight names another stable snapshot"
    fi
    if [[ -n ${compat_sha} ]]; then
        [[ ${compat_sha} =~ ^[0-9a-f]{64}$ ]] \
            || die "the pinned preflight names an invalid compatibility pin"
    fi
    if maintenance_version_managed "${prev}"; then
        [[ ${stable_sha} =~ ^[0-9a-f]{64}$ && ${compat_sha} =~ ^[0-9a-f]{64}$ ]] \
            || die "the managed window has incomplete pinned evidence"
        return 0
    fi
    return 1
}

maintenance_build_identity() {
    local facts source
    facts="$(session_compat_facts)"
    [[ -f ${facts} && ! -L ${facts} ]] \
        || die "no pinned spec-compat facts for the maintenance build identity"
    source="$(file_fact "${facts}" source_sha)"
    [[ ${source} =~ ^[0-9a-f]{40}$ && ${source:0:12} == "${SHA12}" ]] \
        || die "the pinned build identity does not match --sha12 ${SHA12}"
    printf '%s' "${source}"
}

maintenance_session_dir_safe() {
    local session_dir="$1" owner mode
    if [[ -e ${session_dir} || -L ${session_dir} ]]; then
        [[ -d ${session_dir} && ! -L ${session_dir} ]] \
            || die "the maintenance session path is not a safe directory"
    else
        mkdir -m 700 -- "${session_dir}" \
            || die "cannot create the maintenance session directory"
    fi
    owner="$(stat -c %u -- "${session_dir}" 2>/dev/null)" \
        || die "cannot read the maintenance session directory owner"
    mode="$(stat -c %a -- "${session_dir}" 2>/dev/null)" \
        || die "cannot read the maintenance session directory mode"
    [[ ${owner} == "$(id -u)" && ${mode} == 700 ]] \
        || die "the maintenance session directory must be an owner-only 0700 directory"
}

maintenance_run() {
    local out="$1" cmd="$2" session_dir="$3" stable install restore carrier build rc=0
    shift 3
    local -a extra=("$@")
    maintenance_session_dir_safe "${session_dir}"
    stable="$(session_stable_facts)"
    [[ -f ${stable} && ! -L ${stable} ]] || die "no pinned stable snapshot for the maintenance operation"
    install="$(file_fact "${stable}" ops_installation_id)"
    restore="$(file_fact "${stable}" ops_restore_generation)"
    local uuid_re='^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
    [[ ${install} =~ ${uuid_re} ]] || die "the pinned installation id for maintenance is invalid"
    [[ ${restore} =~ ${uuid_re} ]] || die "the pinned restore generation for maintenance is invalid"
    carrier="$(worker_machine_id)"
    [[ ${carrier} =~ ${uuid_re} ]] || die "cannot read the carrier machine_id for maintenance"
    build="$(maintenance_build_identity)"
    python3 -I "${SCRIPT_DIR}/installer-maintenance.py" "${cmd}" \
        ${extra[@]+"${extra[@]}"} \
        --hub-ssh "${HUB_SSH}" \
        --compose "$(host_path "${HUB_COMPOSE}")" \
        --config "${HUB_CONFIG}" \
        --session-dir "${session_dir}" \
        --installation-id "${install}" \
        --restore-generation "${restore}" \
        --carrier-id "${carrier}" \
        --version "${VER}" \
        --build-identity "${build}" \
        --proxmox-ssh "${PROXMOX_SSH}" \
        --proxmox-node "${PROXMOX_NODE}" \
        --ct-id "${HUB_CTID}" \
        --pbs-storage "${PBS_STORAGE}" \
        --max-age-hours "${MAX_AGE}" \
        --snapshot-wait-seconds "${SNAPSHOT_WAIT}" \
        --snapshot-poll-seconds "${SNAPSHOT_POLL}" \
        >"${out}" 2>"${out}.err" || rc=$?
    return "${rc}"
}

maintenance_state_stage() {
    local file="$1"
    [[ -f ${file} && ! -L ${file} ]] || return 1
    python3 -I -c 'import json,sys; v=json.load(open(sys.argv[1],encoding="utf-8")); print(v.get("stage",""))' "${file}" 2>/dev/null
}

managed_window_snapshot() {
    local guard_snapshot="${1:-}" maint out rc=0 stage cmd="snapshot-prepare" wait_count=0 code volid deadline
    maint="$(maintenance_session_dir)"
    deadline=$(( $(date -u +%s) + SNAPSHOT_WAIT ))
    if [[ "$maint" != "$SESSION" && ( -e "${SESSION}/snapshot.json" || -L "${SESSION}/snapshot.json" ) ]]; then
        if [[ ! -f "${maint}/snapshot.json" || -L "${maint}/snapshot.json" ]]; then
            die "the window has an inherited snapshot record without managed carrier evidence"
        fi
        cmp -s "${SESSION}/snapshot.json" "${maint}/snapshot.json" \
            || die "the window snapshot record differs from the managed carrier record"
    fi
    if [[ -e "${maint}/maintenance-prepare.json" || -L "${maint}/maintenance-prepare.json" ]]; then
        [[ -f "${maint}/maintenance-prepare.json" && ! -L "${maint}/maintenance-prepare.json" ]] \
            || die "the managed maintenance state is not a safe regular file"
        stage="$(maintenance_state_stage "${maint}/maintenance-prepare.json")" \
            || die "cannot read the managed maintenance state stage"
        case "${stage}" in
            snapshot_pinned) cmd="verify" ;;
            dispatch_intent | handoff_dispatched)
                die "the managed maintenance operation already has a handoff intent; the window never consumes or repeats it" ;;
            snapshot_prepared) cmd="snapshot-capture" ;;
            snapshot_captured) cmd="snapshot" ;;
            *) cmd="snapshot-prepare" ;;
        esac
    fi
    while :; do
        if [[ ${cmd} == snapshot-capture ]]; then
            reject_activity "${guard_snapshot:-}"
        fi
        out="${TMP}/maintenance.$$.out"
        rc=0
        maintenance_run "${out}" "${cmd}" "${maint}" || rc=$?
        if ((rc == 0)); then
            if [[ ${cmd} == snapshot-prepare ]]; then
                grep -qx 'outcome=prepared' "${out}" \
                    || die "the managed maintenance preparation returned an unexpected success outcome"
                [[ -f "${maint}/maintenance-prepare.json" && ! -L "${maint}/maintenance-prepare.json" ]] \
                    || die "the managed maintenance state is missing after preparation"
                stage="$(maintenance_state_stage "${maint}/maintenance-prepare.json")" \
                    || die "cannot read the prepared maintenance state stage"
                [[ ${stage} == snapshot_prepared ]] \
                    || die "the managed maintenance preparation did not reach the guarded capture stage"
                cmd="snapshot-capture"
                continue
            fi
            grep -qx 'outcome=verified' "${out}" \
                || die "the managed maintenance helper returned an unexpected success outcome"
            break
        fi
        if ((rc == 3)) && grep -qx 'outcome=waiting' "${out}"; then
            [[ ${cmd} == snapshot-prepare ]] \
                || die "the managed maintenance helper returned an unexpected waiting state"
            wait_count=$((wait_count + 1))
            (( $(date -u +%s) < deadline )) \
                || die "the managed maintenance preparation is still waiting after ${SNAPSHOT_WAIT} s"
            if ((wait_count >= 4)) && [[ ${SNAPSHOT_POLL} =~ ^[0-9]+$ ]] && ((SNAPSHOT_POLL > 0)); then
                sleep "${SNAPSHOT_POLL}"
            fi
            continue
        fi
        if ((rc == 3)) && grep -qx 'outcome=pending' "${out}"; then
            die "the managed maintenance or PBS snapshot verification is pending; retry the window to continue"
        fi
        if ((rc == 1 || rc == 2)); then
            code="$(sed -n 's/^code=//p' "${out}" | head -1)"
            [[ -n ${code} ]] || code="$(sed -n 's/^error: //p' "${out}.err" | head -1)"
            die "the managed maintenance operation refused before backup${code:+ (${code})}"
        fi
        code="$(sed -n 's/^code=//p' "${out}" | head -1)"
        log "the managed maintenance outcome is uncertain; manual reconciliation is required${code:+ (${code})}"
        exit 3
    done
    if [[ "$maint" != "$SESSION" ]]; then
        [[ -f "${maint}/snapshot.json" && ! -L "${maint}/snapshot.json" ]] \
            || die "the managed carrier snapshot record is missing"
        cp -- "${maint}/snapshot.json" "${TMP}/managed-snapshot.json" \
            || die "cannot copy the managed snapshot record into the window"
        chmod 600 "${TMP}/managed-snapshot.json"
        install_file_immutable "${TMP}/managed-snapshot.json" "${SESSION}/snapshot.json" \
            "the managed PBS snapshot record"
    fi
    volid="$(sed -n 's/^snapshot=//p' "${out}" | head -1)"
    [[ -n ${volid} ]] || volid="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1],encoding="utf-8")).get("volid",""))' "${maint}/snapshot.json")"
    [[ -n ${volid} ]] || die "the managed maintenance reported no snapshot identity"
    printf 'snapshot=%s\n' "${volid}"
    rm -f -- "${out}" "${out}.err"
}

cmd_window() {
    local hub_digest worker_digest snapshot_sha baseline pinned=no before="" pbs_hash=""
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    need_value ORIGIN "SITE_ORIGIN"
    require_sha256 COMPAT_SHA256 "--compat-sha256"
    require_sha256 STABLE_SHA256 "--stable-sha256"
    mkdir -p "${SESSION}"
    chmod 700 "${SESSION}"
    [[ -f ${SESSION}/window.manifest ]] && pinned=yes
    if [[ $WITH_BACKUP == yes ]]; then
        # До PBS проверяем и занятость, и совместимость, но этот набор ещё
        # не разрешает отправку. После PBS перечитываем всё в чистый каталог.
        before=$(fresh_dir before-pbs)
        stable_verify_pinned "${STABLE_SHA256}"
        if maintenance_managed_mode; then
            ALLOW_MANAGED_ACTIVITY=yes
            (TMP=$before window_checks)
            ALLOW_MANAGED_ACTIVITY=no
            managed_window_snapshot "${before}/window-executions.json"
        else
            (TMP=$before window_checks)
            snapshot_ensure
        fi
        pbs_hash=$(file_sha "$SESSION/snapshot.json")
    fi
    window_checks "${before:+$before/window-executions.json}"
    if [[ ${pinned} == yes ]]; then
        cmp -s "${TMP}/window-hub-baseline.json" "${SESSION}/hub-baseline.json" \
            || die "the hub operation baseline changed since the window; it is not rebaselined"
        cmp -s "${TMP}/window-worker-baseline.json" "${SESSION}/worker-baseline.json" \
            || die "the worker operation baseline changed since the window; it is not rebaselined"
        rm -f -- "${TMP}/window-executions.json" "${TMP}/window-hub-baseline.json" \
            "${TMP}/window-worker-baseline.json"
    else
        if [[ -f ${SESSION}/worker-executions.json ]]; then
            rm -f -- "${TMP}/window-executions.json"
        else
            install_file_immutable "${TMP}/window-executions.json" "${SESSION}/worker-executions.json" \
                "the pinned worker execution snapshot"
        fi
        install_file_immutable "${TMP}/window-hub-baseline.json" "${SESSION}/hub-baseline.json" \
            "the hub operation baseline"
        install_file_immutable "${TMP}/window-worker-baseline.json" "${SESSION}/worker-baseline.json" \
            "the worker operation baseline"
        if [[ ! -f ${SESSION}/identity.facts ]]; then
            {
                printf 'backend=installer\n'
                printf 'install_toml=%s\n' "$(file_fact "$(session_stable_facts)" install_toml)"
                printf 'ctl_path=%s\nctl_target=%s\nctl_sha256=%s\n' \
                    "$(file_fact "$(session_stable_facts)" ctl_path)" \
                    "$(file_fact "$(session_stable_facts)" ctl_target)" \
                    "$(file_fact "$(session_stable_facts)" ctl_sha256)"
                printf 'hub_previous=%s\nhub_previous_link=%s\nhub_previous_sha256=%s\nweb_previous=%s\nweb_previous_link=%s\n' \
                    "${HUB_PREVIOUS}" "${HUB_PREVIOUS_LINK}" "${HUB_PREVIOUS_SHA}" \
                    "${WEB_PREVIOUS}" "${WEB_PREVIOUS_LINK}"
                printf 'worker_previous_link=%s\nworker_previous_sha256=%s\nworker_previous=%s\n' \
                    "${WORKER_PREVIOUS_LINK}" "${WORKER_PREVIOUS_SHA}" "${WORKER_PREVIOUS_VERSION}"
                cat "${TMP}/window-hub-baseline.facts"
                cat "${TMP}/identity.facts"
                cat "${TMP}/window-status.facts"
                cat "${TMP}/window-worker-baseline.facts"
            } >"${TMP}/identity-new.facts"
            install_file_immutable "${TMP}/identity-new.facts" "${SESSION}/identity.facts" "the identity facts"
        fi
        write_window_manifest "${TMP}/window.manifest"
        install_file_immutable "${TMP}/window.manifest" "${SESSION}/window.manifest" "the window baseline manifest"
        baseline="$(file_sha "${SESSION}/window.manifest")"
        snapshot_sha="$(file_sha "${SESSION}/worker-executions.json")"
        {
            printf 'format=1\n'
            printf 'version=%s\nsha12=%s\norigin=%s\n' "${VER}" "${SHA12}" "${ORIGIN}"
            printf 'compat_sha256=%s\nstable_sha256=%s\n' "${COMPAT_SHA256}" "${STABLE_SHA256}"
            printf 'preflight_sha256=%s\n' "$(file_sha "${SESSION}/preflight.facts")"
            printf 'baseline_sha256=%s\nbaseline_files=7\n' "${baseline}"
            printf 'snapshot_sha256=%s\n' "${snapshot_sha}"
            if [[ -n $pbs_hash ]]; then printf 'pbs_sha256=%s\n' "$pbs_hash"; fi
            printf 'hub_ops_digest=%s\nworker_ops_digest=%s\n' "${hub_digest}" "${worker_digest}"
            printf 'worker_executions=%s\n' "$(file_fact "${TMP}/window-status.facts" worker_executions)"
            printf 'identity_sha256=%s\n' "$(file_sha "${SESSION}/identity.facts")"
        } >"${TMP}/window-new.facts"
        install_file_immutable "${TMP}/window-new.facts" "${SESSION}/window.facts" "the window evidence"
    fi
    baseline="$(file_sha "${SESSION}/window.manifest")"
    snapshot_sha="$(file_sha "${SESSION}/worker-executions.json")"
    printf 'window_sha256=%s\nwindow_facts=%s\nbaseline_sha256=%s\nwindow_manifest=%s\n' \
        "$(file_sha "${SESSION}/window.facts")" "${SESSION}/window.facts" "${baseline}" \
        "${SESSION}/window.manifest"
    printf 'compat_sha256=%s\nstable_sha256=%s\npreflight_sha256=%s\nsnapshot_sha256=%s\n' \
        "${COMPAT_SHA256}" "${STABLE_SHA256}" "$(file_sha "${SESSION}/preflight.facts")" "${snapshot_sha}"
    printf 'hub_ops_digest=%s\nworker_ops_digest=%s\nworker_executions=%s\n' \
        "$(file_fact "${SESSION}/window.facts" hub_ops_digest)" \
        "$(file_fact "${SESSION}/window.facts" worker_ops_digest)" \
        "$(file_fact "${TMP}/window-status.facts" worker_executions)"
    printf 'identity_facts=%s\nworker_snapshot=%s\nhub_baseline=%s\nworker_baseline=%s\n' \
        "${SESSION}/identity.facts" "${SESSION}/worker-executions.json" \
        "${SESSION}/hub-baseline.json" "${SESSION}/worker-baseline.json"
}


cmd_detect() {
    local target out rc=0
    target="$(host_path /etc/canterlot/install.toml)"
    out="$(remote "if [ -e $(shq "${target}") ] || [ -L $(shq "${target}") ]; then echo installer; \
        elif [ -e $(shq "$(host_path /opt/canterlot/ctl)") ] || [ -L $(shq "$(host_path /opt/canterlot/ctl)") ] \
            || [ -e $(shq "$(host_path /etc/canterlot/compose/compose.yaml)") ] \
            || [ -e $(shq "$(host_path /var/lib/canterlot/ops)") ]; then echo markers; \
        else echo none; fi")" || rc=$?
    if ((rc != 0)); then
        printf 'error: cannot determine the deployment backend on %s (ssh exited %s); an unclear host is not a native host\n' "${HUB_SSH}" "${rc}" >&2
        exit 3
    fi
    case "${out}:${CANTERLOT_DEPLOY_BACKEND:-auto}" in
        installer:*) printf 'backend=installer\ninstall_toml=%s\n' "${target}" ; return 0 ;;
        none:native) printf 'backend=native\ninstall_toml=%s\n' "${target}" ; return 0 ;;
        markers:native)
            printf 'error: installer markers exist without install.toml; native mode is refused\n' >&2
            exit 3 ;;
        none:auto | markers:auto)
            printf 'error: no install.toml alone is not native proof; set CANTERLOT_DEPLOY_BACKEND=native explicitly to use the legacy path\n' >&2
            exit 3 ;;
        *:installer)
            printf 'error: CANTERLOT_DEPLOY_BACKEND=installer but install.toml is missing\n' >&2
            exit 3 ;;
        *) printf 'error: cannot determine the deployment backend: %s\n' "${out}" >&2; exit 3 ;;
    esac
}

payload_pin() {
    python3 -I "${SCRIPT_DIR}/installer-payload.py" pin --dist "${DIST}" --version "${VER}" \
        --sha12 "${SHA12}" --session "${SESSION}"
}
payload_verify() {
    python3 -I "${SCRIPT_DIR}/installer-payload.py" verify --dist "${DIST}" --version "${VER}" \
        --sha12 "${SHA12}" --session "${SESSION}"
}

# --- состояние хоста хаба -------------------------------------------------------------

fetch_install_toml() {
    local target rc=0
    target="$(host_path /etc/canterlot/install.toml)"
    remote_test "${target}" || rc=$?
    case "${rc}" in
        0) ;;
        1) die "no install.toml at ${target}: this is not an adopted installer host" ;;
        *) die "cannot determine whether ${target} exists on ${HUB_SSH}" ;;
    esac
    remote "cat $(shq "${target}")" >"${TMP}/install.toml" || die "cannot read ${target}"
}

install_facts() {
    # install.toml проверяется целиком: hub-only, external TLS, свой origin и точка gRPC.
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" install --file "${TMP}/install.toml" \
        --origin "${ORIGIN}"
}
fact_get() { sed -n "s/^$1=//p" "${TMP}/install.facts" | sed -n 1p; }

fetch_manifest() {
    local dir file
    dir="$(fact_get manifest_dir)"
    [[ -n ${dir} ]] || die "install.toml names no manifest_dir"
    file="$(host_path "${dir}/installation.toml")"
    remote "cat $(shq "${file}")" >"${TMP}/installation.toml" \
        || die "cannot read the installation manifest ${file}"
}

fresh_dir() {
    local label="$1" into
    into="$(mktemp -d "${TMP}/${label}.XXXXXX")" \
        || die "cannot create a private directory for ${label}"
    printf '%s' "${into}"
}

# Каталог для чтения записей операций обязан быть свежим: повторное чтение в тот же
# каталог наложило бы старые файлы поверх новых и скрыло удалённую запись.
require_fresh_dir() {
    local into="$1" label="$2"
    if [[ -e ${into} || -L ${into} ]]; then
        [[ -d ${into} && ! -L ${into} ]] \
            || die "the ${label} path ${into} is not a directory"
        [[ -z "$(find "${into}" -mindepth 1 -print -quit)" ]] \
            || die "the ${label} directory ${into} is not fresh; records are never overlaid"
    else
        mkdir -m 700 "${into}" || die "cannot create the ${label} directory ${into}"
    fi
}

fetch_ops() {
    local dir="$1" into="$2"
    require_fresh_dir "${into}" "operation record"
    remote_pipe "tar -C $(shq "${dir}") -cf - ." | tar -x -C "${into}" -f - \
        || die "cannot read the operation records in ${dir}"
    # tar мог оставить только каталоги; записи должны быть настоящими JSON.
    if ! compgen -G "${into}/*.json" >/dev/null; then
        die "no operation records in ${dir}"
    fi
}

copy_worker_ops() {
    local into="$1" source
    source="$(worker_path /.local/state/canterlot-ctl/ops)"
    if [[ -e ${source} || -L ${source} ]]; then
        [[ -d ${source} ]] || die "the worker operation records path is not a directory"
    fi
    require_fresh_dir "${into}" "worker operation record"
    if [[ -d ${source} ]]; then
        cp -a "${source}/." "${into}/" || die "cannot read the worker operation records"
    fi
}

check_hub_root() {
    local uid
    uid="$(remote "id -u")" || die "cannot read the uid on ${HUB_SSH}"
    [[ ${uid} == "0" ]] || die "the installer host commands must run as root on ${HUB_SSH} (got uid ${uid})"
}

hub_baseline() {
    check_hub_root
    fetch_install_toml
    install_facts >"${TMP}/install.facts" || exit 2
    local grpc manifest
    grpc="$(fact_get grpc_endpoint)"
    [[ ${grpc##*:} == "${GRPC_PORT}" ]] \
        || die "grpc_endpoint ${grpc} does not use the expected port ${GRPC_PORT}"
    manifest="$(fact_get manifest_dir)"
    [[ ${manifest} == "$(host_path /etc/canterlot/manifest)" ]] \
        || die "manifest_dir ${manifest} is not the mount documented for this stack"
    check_manifest_mount
    fetch_manifest
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" manifest --file "${TMP}/installation.toml" \
        >"${TMP}/manifest.facts"
    fetch_ops "$(host_path "${HUB_OPS}")" "${TMP}/hub-ops"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/hub-ops" \
        --role hub --out "${TMP}/hub-baseline-new.json" >"${TMP}/hub-baseline.facts"
    if [[ -f ${SESSION}/hub-baseline.json ]]; then
        python3 -I -c 'import json,sys
a=json.load(open(sys.argv[1])); b=json.load(open(sys.argv[2]))
if a.get("digest") != b.get("digest") or a.get("hashes") != b.get("hashes"):
    sys.exit("the hub operation baseline changed since the preflight")' \
            "${SESSION}/hub-baseline.json" "${TMP}/hub-baseline-new.json" \
            || die "the hub operation history changed since the pinned baseline"
    else
        mv "${TMP}/hub-baseline-new.json" "${SESSION}/hub-baseline.json"
    fi
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" identity --dir "${TMP}/hub-ops" \
        --manifest "${TMP}/installation.toml" >"${TMP}/identity.facts"
}

worker_baseline() {
    local status="${TMP}/worker-status.json" current config exe spec_log="${TMP}/spec-compat.log"
    [[ -n ${WORKER_HOME} ]] || die "INSTALLER_WORKER_HOME is empty"
    [[ ${EUID} -ne 0 ]] || die "the worker update runs as the ordinary worker user, not root"
    current="$(worker_path /.local/opt/canterlot/current)"
    config="$(worker_path /.config/canterlot/worker.toml)"
    [[ -e ${current} || -L ${current} ]] || die "no worker current at ${current}"
    [[ -f ${config} ]] || die "no worker config at ${config}"
    "${current}/bin/canterlot-worker" status --json --config "${config}" >"${status}" \
        || die "cannot read the worker status"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" worker-snapshot --file "${status}" \
        --out "${TMP}/worker-executions-new.json" --version "$1" --hub-version "$2" \
        >"${TMP}/worker-status.facts" || exit 2
    if [[ -f ${SESSION}/worker-executions.json ]]; then
        python3 -I -c 'import json,sys
a=json.load(open(sys.argv[1])); b=json.load(open(sys.argv[2]))
if a.get("executions") != b.get("executions"):
    sys.exit("the pinned worker execution snapshot changed")' \
            "${SESSION}/worker-executions.json" "${TMP}/worker-executions-new.json" \
            || die "the worker execution snapshot changed since it was pinned"
    else
        mv "${TMP}/worker-executions-new.json" "${SESSION}/worker-executions.json"
    fi
    "${current}/bin/canterlot-worker" capabilities >"${TMP}/worker-capabilities" 2>&1 \
        || die "the worker does not report its capabilities"
    check_worker_pid current
    check_caller_context
    check_worker_live 0 ""
    copy_worker_ops "${TMP}/worker-ops"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/worker-ops" \
        --role worker --prefix worker_ops_ --out "${TMP}/worker-baseline-new.json" >"${TMP}/worker-baseline.facts"
    if [[ -f ${SESSION}/worker-baseline.json ]]; then
        python3 -I -c 'import json,sys
a=json.load(open(sys.argv[1])); b=json.load(open(sys.argv[2]))
if a.get("digest") != b.get("digest") or a.get("hashes") != b.get("hashes"):
    sys.exit("the worker operation baseline changed since the preflight")' \
            "${SESSION}/worker-baseline.json" "${TMP}/worker-baseline-new.json" \
            || die "the worker operation history changed since the pinned baseline"
    else
        mv "${TMP}/worker-baseline-new.json" "${SESSION}/worker-baseline.json"
    fi
    # Совместимость живых сопровождений с целевым кодом: тот же spec_compat, что
    # у нативной предпроверки, по каждому различному бинарю. В репозитории, не в проде.
    while IFS= read -r exe; do
        [[ -n ${exe} ]] || continue
        log "spec_compat against the live supervisor ${exe}"
        # shellcheck disable=SC1090 # cargo env появляется установщиком rust на машине
        if ! (cd "${REPO_ROOT}" && { source ~/.cargo/env 2>/dev/null || true; }
            CANTERLOT_OLD_RELEASE_BIN="${exe}" TMPDIR=/tmp \
                cargo test --locked -p canterlot-worker --all-features --test it spec_compat:: >"${spec_log}" 2>&1); then
            die "the live supervisor ${exe} is not compatible with the target: $(tail -1 "${spec_log}")"
        fi
    done < <(tr ',' '\n' < <(sed -n 's/^worker_supervisor_exes=//p' "${TMP}/worker-status.facts"))
}

snapshot_ids() {
    local file="${1:-${SESSION}/worker-executions.json}"
    python3 -I -c 'import json,sys; print("\n".join(item["id"] for item in json.load(open(sys.argv[1]))["executions"]))' \
        "${file}" 2>/dev/null || true
}

# Управляющая служба воркера: точный юнит, KillMode=process, живой PID, его
# executable из выбранного релиза и совпадение хеша. Один status --json этого не доказывает.
check_worker_pid() {
    local expected_rel="$1" expected_sha="${2:-}" pid exe want killmode
    case "${WORKER_UNIT}" in
        canterlot-worker | canterlot-worker.service) ;;
        *) die "WORKER_UNIT must be canterlot-worker[.service], not ${WORKER_UNIT}: the CLI restarts exactly that unit" ;;
    esac
    killmode="$(systemctl --user show "${WORKER_UNIT}" -p KillMode --value 2>/dev/null || true)"
    [[ ${killmode} == "process" ]] \
        || die "the worker unit ${WORKER_UNIT} has KillMode ${killmode:-unknown}, not process"
    pid="$(systemctl --user show "${WORKER_UNIT}" -p MainPID --value 2>/dev/null || true)"
    if ! [[ ${pid} =~ ^[0-9]+$ ]] || ((pid <= 0)); then
        die "the worker service ${WORKER_UNIT} has no live MainPID"
    fi
    exe="$(readlink -f "/proc/${pid}/exe" 2>/dev/null || true)"
    want="$(readlink -f "$(worker_path "/.local/opt/canterlot/${expected_rel}/bin/canterlot-worker")" 2>/dev/null || true)"
    [[ -n ${want} ]] || die "the selected worker release ${expected_rel} has no executable"
    [[ ${exe} == "${want}" ]] \
        || die "worker PID ${pid} runs ${exe:-unknown}, not the selected ${want}"
    WORKER_PID_SHA="$(sha256sum "${exe}" 2>/dev/null | cut -d' ' -f1 || true)"
    [[ ${WORKER_PID_SHA} =~ ^[0-9a-f]{64}$ ]] || die "cannot hash the worker executable ${exe}"
    if [[ -n ${expected_sha} ]]; then
        [[ ${WORKER_PID_SHA} == "${expected_sha}" ]] \
            || die "the worker executable ${exe} does not match the selected release"
    fi
}

# Вызывающий не должен быть убит перезапуском юнита и не должен висеть под job-shim.
# Разрешён привязанный supervisor этой машины или standalone вне cgroup юнита.
check_caller_context() {
    local snapshot="${1:-${SESSION}/worker-executions.json}" ctx rc=0 cgroup self
    case "${WORKER_UNIT}" in
        canterlot-worker | canterlot-worker.service) ;;
        *) die "WORKER_UNIT must be canterlot-worker[.service], not ${WORKER_UNIT}" ;;
    esac
    [[ -f "${REPO_ROOT}/scripts/deploy/lib.sh" ]] || die "the caller scanner lib.sh is missing"
    ctx="$(bash -c 'source "$1/lib.sh"; worker_caller_context "$2" "$3"' _ "${REPO_ROOT}/scripts/deploy" \
        "${WORKER_HOME}" "$(snapshot_ids "${snapshot}")")" || rc=$?
    ((rc == 0)) || die "cannot establish the caller context"
    case "${ctx}" in
        supervisor\ * | standalone) ;;
        job-shim\ *) die "the release runs under a job-shim (${ctx}); it must not be interrupted by the worker restart" ;;
        foreign\ *) die "the release runs under a supervisor that is not attached to this machine (${ctx})" ;;
        *) die "unexpected caller context: ${ctx}" ;;
    esac
    cgroup="$(systemctl --user show "${WORKER_UNIT}" -p ControlGroup --value 2>/dev/null || true)"
    [[ -n ${cgroup} ]] || die "cannot read the cgroup of ${WORKER_UNIT}; the caller context is not proven"
    self="$(sed 's/^0:://' /proc/self/cgroup 2>/dev/null || true)"
    case "${ctx}" in
        supervisor\ *)
            # Привязанное сопровождение в cgroup юнита переживает рестарт благодаря
            # KillMode=process; именно так работает оркестратор.
            ;;
        standalone)
            case "${self}" in
                "${cgroup}" | "${cgroup}"/*)
                    die "a standalone caller runs inside the worker unit cgroup ${cgroup}; a restart would kill it" ;;
            esac ;;
    esac
}

worker_machine_id() {
    sed -n 's/^machine_id[ ]*=[ ]*"\([0-9a-fA-F-]*\)".*/\1/p' "$(worker_path /.config/canterlot/worker.toml)" 2>/dev/null | sed -n 1p
}

# Реальная доступность машины: журнал текущего запуска юнита заканчивается live,
# строка machines в базе установщика available и reported_at не старше запуска,
# каталог возможностей/харнессов совпадает с EXPECT цели.
check_worker_live() {
    local wait_s="${1:-0}" expect_file="${2:-}" waited=0 since since_epoch uptime wlog last_state mid row avail age
    local caps harnesses exp_caps exp_harness cap h problem expect_out
    since="$(systemctl --user show "${WORKER_UNIT}" -p ActiveEnterTimestamp --value 2>/dev/null || true)"
    [[ -n ${since} ]] || die "cannot read the start time of ${WORKER_UNIT}"
    since_epoch="$(date -d "${since}" +%s 2>/dev/null)" || die "cannot parse the start time '${since}'"
    mid="$(worker_machine_id)"
    [[ ${mid} =~ ^[0-9a-fA-F-]{36}$ ]] || die "cannot read machine_id from the worker config"
    exp_caps=""
    exp_harness=""
    if [[ -n ${expect_file} ]]; then
        [[ -f ${expect_file} ]] || die "the target EXPECT ${expect_file} is missing"
        expect_out="$(python3 -I "${SCRIPT_DIR}/expectations.py" --expect "${expect_file}" \
            --config "$(worker_path /.config/canterlot/worker.toml)")" \
            || die "cannot derive the target capabilities and harnesses from ${expect_file}"
        exp_caps="$(printf '%s\n' "${expect_out}" | sed -n 's/^capabilities=//p')"
        exp_harness="$(printf '%s\n' "${expect_out}" | sed -n 's/^harnesses=//p')"
    fi
    while :; do
        problem=""
        uptime=$(( $(date +%s) - since_epoch ))
        if ! wlog="$(journalctl --user -u "${WORKER_UNIT}" --since "${since}" --no-pager)"; then
            problem="cannot read the worker journal since ${since}"
        else
            last_state="$(printf '%s\n' "${wlog}" | grep -E 'session state state="' | tail -1 | sed -n 's/.*state="\([a-z_]*\)".*/\1/p')" || last_state=""
            [[ ${last_state} == "live" ]] || problem="the worker journal shows no live session (last: ${last_state:-none})"
        fi
        if [[ -z ${problem} ]]; then
            row="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T postgres psql -U postgres -d canterlot -tAc $(shq "select availability || ':' || coalesce(floor(extract(epoch from (now() - reported_at)))::bigint::text, 'never') from machines where id = '${mid}'")")" \
                || die "cannot read the machine row from the installer database"
            row="${row//[[:space:]]/}"
            avail="${row%%:*}"
            age="${row##*:}"
            if [[ ${avail} != "available" ]]; then
                problem="the hub does not see the worker: availability '${avail:-missing}'"
            elif ! [[ ${age} =~ ^[0-9]+$ ]] || ((age > uptime + 5)); then
                problem="the hub does not see the worker: reported_at ${age} s old, worker started ${uptime} s ago"
            fi
        fi
        if [[ -z ${problem} ]]; then
            caps="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T postgres psql -U postgres -d canterlot -tAc $(shq "select array_to_string(capabilities, ',') from machines where id = '${mid}'")")" \
                || die "cannot read machines.capabilities"
            harnesses="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T postgres psql -U postgres -d canterlot -tAc $(shq "select string_agg(harness, ',' order by harness) from machine_harnesses where machine_id = '${mid}'")")" \
                || die "cannot read machine_harnesses"
            for cap in ${exp_caps}; do
                case ",${caps}," in *",${cap},"*) ;; *) problem="machine lacks capability ${cap}"; break ;; esac
            done
            for h in ${exp_harness}; do
                case ",${harnesses}," in *",${h},"*) ;; *) problem="machine lacks harness ${h}"; break ;; esac
            done
        fi
        [[ -z ${problem} ]] && return 0
        ((waited < wait_s)) || die "the worker is not live: ${problem}"
        sleep 1
        waited=$((waited + 1))
    done
}

# Живые исполнения и оболочки задач: скан /proc по exe и argv, без pgrep -f
# (он ловит сам себя). Наследники job-shim тоже считаются занятостью.
# Скан /proc живёт в lib.sh (правило guardrails): здесь только вызов в подоболочке,
# чтобы set -e и ловушки библиотеки не попали в драйвер.
worker_activity() {
    local file="${1:-${SESSION}/worker-executions.json}"
    [[ -f "${REPO_ROOT}/scripts/deploy/lib.sh" ]] || { printf 'the activity scanner lib.sh is missing' >&2; return 2; }
    bash -c 'source "$1/lib.sh"; worker_activity_under "$2" "$3"' _ "${REPO_ROOT}/scripts/deploy" "${WORKER_HOME}" "$(snapshot_ids "${file}")"
}

reject_activity() {
    local file="${1:-${SESSION}/worker-executions.json}" found rc=0
    found="$(worker_activity "${file}")" || rc=$?
    case "${rc}" in
        0) die "active work on the worker: ${found}; finish or stop it first" ;;
        1) return 0 ;;
        *) die "cannot scan the worker for active work: the activity scanner failed" ;;
    esac
}

# Перед любой мутацией: тот же юнит, живой PID из выбранного релиза, вызывающий,
# журнал/machine и неизменный снимок исполнений. $1 — ожидаемая версия хаба.
pre_mutation_worker_check() {
    local hub_version="$1" current config
    current="$(worker_path /.local/opt/canterlot/current)"
    config="$(worker_path /.config/canterlot/worker.toml)"
    check_worker_pid current "$(session_fact worker_previous_sha256)"
    check_caller_context
    check_worker_live 0 ""
    if [[ -n $WINDOW_SHA256 ]]; then
        verify_window_manifest_if_present
        reject_activity
    fi
    "${current}/bin/canterlot-worker" status --json --config "${config}" >"${TMP}/worker-status-before-mutation.json" \
        || die "cannot read the worker status before the mutation"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" worker-after \
        --file "${TMP}/worker-status-before-mutation.json" \
        --snapshot "${SESSION}/worker-executions.json" \
        --version "$(session_fact worker_previous)" --hub-version "${hub_version}" >/dev/null \
        || die "the worker status no longer matches the pinned execution snapshot before the mutation"
}

# Занятое место под vzdump: блокировка CT backup или уже идущий vzdump.
check_snapshot_slot() {
    local out lock
    out="$(ssh -n -o BatchMode=yes -o ConnectTimeout=10 "${PROXMOX_SSH}" \
        "pvesh get /nodes/${PROXMOX_NODE}/lxc/${HUB_CTID}/status/current --output-format json" </dev/null)" \
        || die "cannot read the CT ${HUB_CTID} lock state"
    lock="$(printf '%s' "${out}" | python3 -I -c '
import json, sys
try:
    value = json.load(sys.stdin).get("lock") or ""
except Exception as err:
    sys.exit(f"CT status is not JSON: {err}")
print(value)
')" || die "cannot parse the CT ${HUB_CTID} status"
    [[ -z ${lock} ]] || die "the snapshot slot is occupied (CT ${HUB_CTID} lock: ${lock})"
}

# Свежий снимок именно этого прогона: vzdump, затем ожидание проверки PBS по
# записанному имени/времени. Повтор после таймаута ждёт тот же снимок, а не снимает второй.
snapshot_ensure() {
    local file="${SESSION}/snapshot.json" volid notes started now pinned_pbs=""
    if [[ -f $SESSION/window.facts ]]; then
        pinned_pbs=$(file_fact "$SESSION/window.facts" pbs_sha256)
        if [[ -n $pinned_pbs ]]; then
            [[ -f $file && ! -L $file && $(file_sha "$file") == "$pinned_pbs" ]] \
                || die "the PBS snapshot record changed after the window"
        fi
    fi
    if [[ -f ${file} ]]; then
        volid="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1])).get("volid") or "")' "${file}")" || die "the saved snapshot record is unreadable"
        notes="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1])).get("notes") or "")' "${file}")"
        started="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1])).get("started") or 0)' "${file}")"
        now="$(date -u +%s)"
        if [[ $WITH_BACKUP == yes || -n $pinned_pbs ]]; then
            [[ -n $volid && $notes == pre-"$SHA12"-* && $started =~ ^[1-9][0-9]{0,10}$ && $started -le $now ]] \
                || die "invalid PBS snapshot record for this window"
        fi
        if [[ ${started} =~ ^[0-9]+$ ]] && ((now - started <= MAX_AGE * 3600)); then
            log "waiting for the recorded PBS snapshot ${volid:-${notes}}"
            snapshot_wait "${volid}" "${notes}" "${started}"
            return 0
        fi
        [[ -z $pinned_pbs ]] || die "the verified PBS snapshot expired after the window; open another window"
        log "the saved snapshot is stale; taking a fresh one"
        rm -f "${file}"
    fi
    check_snapshot_slot
    started="$(date -u +%s)"
    notes="pre-${SHA12}-$(date -u +%Y%m%dT%H%M%SZ)"
    local out rc=0
    log "fresh vzdump of CT ${HUB_CTID} (notes ${notes})"
    out="$(ssh -n -o BatchMode=yes -o ConnectTimeout=10 "${PROXMOX_SSH}" \
        "vzdump ${HUB_CTID} --mode snapshot --storage ${PBS_STORAGE} --notes-template '${notes}' 2>&1" </dev/null)" || rc=$?
    if ((rc != 0)); then
        printf '%s\n' "${out}" | tail -3 >&2
        die "vzdump failed (exit ${rc})"
    fi
    case "${out}" in
        *"Backup job finished successfully"*) ;;
        *) printf '%s\n' "${out}" | tail -3 >&2; die "vzdump did not report success" ;;
    esac
    volid="$(printf '%s\n' "${out}" | grep -oE "creating (vzdump archive|Proxmox Backup Server archive) '[^']+'" | sed "s/.*'\(.*\)'/\1/" | tail -1 || true)"
    [[ -n ${volid} ]] || volid="$(printf '%s\n' "${out}" | grep -oE "ct/${HUB_CTID}/[0-9T:.-]+Z" | tail -1 || true)"
    [[ -n ${volid} ]] || die "vzdump succeeded but named no archive"
    python3 -I - "${file}" "${volid}" "${notes}" "${started}" <<'PY' || die "cannot record the snapshot identity"
import json, os, sys
path, volid, notes, started = sys.argv[1:5]
data = {"volid": volid, "notes": notes, "started": int(started)}
tmp = path + ".tmp"
with open(tmp, "w", encoding="utf-8") as file:
    json.dump(data, file)
    file.write("\n")
    file.flush()
    os.fsync(file.fileno())
os.replace(tmp, path)
PY
    snapshot_wait "${volid}" "${notes}" "${started}"
}

# Проверка PBS асинхронна: ждём ограниченное время именно этот снимок; failed и
# нечитаемый ответ — отказ, а не «ещё не проверен».
snapshot_wait() {
    local volid="$1" notes="$2" started="$3" deadline out state
    deadline=$(( $(date -u +%s) + SNAPSHOT_WAIT ))
    while :; do
        out="$(ssh -n -o BatchMode=yes -o ConnectTimeout=10 "${PROXMOX_SSH}" \
            "pvesh get /nodes/${PROXMOX_NODE}/storage/${PBS_STORAGE}/content --output-format json" </dev/null)" \
            || die "cannot read the PBS content list"
        printf '%s' "${out}" >"${TMP}/pbs-content.json"
        python3 -I "${SCRIPT_DIR}/installer-evidence.py" pbs-state --file "${TMP}/pbs-content.json" \
            --volid "${volid}" --notes "${notes}" --started "${started}" --vmid "${HUB_CTID}" \
            --storage "${PBS_STORAGE}" >"${TMP}/pbs-state.facts" \
            || die "cannot parse the PBS content list"
        state="$(file_fact "${TMP}/pbs-state.facts" pbs_state)"
        case "${state}" in
            ok)
                log "the PBS snapshot ${volid:-${notes}} is verified"
                printf 'snapshot=%s\n' "${volid:-${notes}}"
                return 0 ;;
            failed) die "PBS verification failed for ${volid:-${notes}}" ;;
            pending | missing) ;;
            *) die "unexpected PBS verification state: ${state}" ;;
        esac
        (( $(date -u +%s) < deadline )) || die "no verified PBS snapshot for ${volid:-${notes}} after ${SNAPSHOT_WAIT} s"
        sleep "${SNAPSHOT_POLL}"
    done
}

# Свободное место на всех местах записи релиза: дамп и база хаба, а также
# раскладка и состояние воркера этой машины. Повтор после успеха хаба обязан
# снова увидеть место под воркер, а не только под базу.
existing_ancestor() {
    local path="$1"
    while [[ ! -e ${path} && ${path} != "/" && ${path} != "." ]]; do
        path="$(dirname "${path}")"
    done
    printf '%s' "${path}"
}

check_disk() {
    local out
    local -a values=()
    out="$(remote "df -Pk $(shq "$(host_path /var/lib/canterlot/backups)") $(shq "$(host_path /var/lib/canterlot/postgres)") | awk 'NR > 1 {print \$4}'")" \
        || die "cannot read free space on the hub"
    mapfile -t values <<<"${out}"
    [[ ${#values[@]} == 2 ]] || die "the free-space answer for the hub is malformed: expected two values"
    local kb
    for kb in "${values[@]}"; do
        [[ ${kb} =~ ^[0-9]+$ ]] || die "the free-space answer for the hub is malformed: ${out}"
        ((kb / 1024 >= MIN_FREE_MB)) || die "only $((kb / 1024)) MB free on the hub (need ${MIN_FREE_MB})"
    done
    local -a worker_paths=(
        "$(existing_ancestor "$(worker_path "/.local/opt/canterlot/releases/${VER}")")"
        "$(existing_ancestor "$(worker_path /.local/state/canterlot-ctl/ops)")"
    )
    out="$(df -Pk "${worker_paths[@]}" | awk 'NR > 1 {print $4}')" \
        || die "cannot read free space on the worker"
    values=()
    mapfile -t values <<<"${out}"
    [[ ${#values[@]} == 2 ]] || die "the free-space answer for the worker is malformed: expected two values"
    for kb in "${values[@]}"; do
        [[ ${kb} =~ ^[0-9]+$ ]] || die "the free-space answer for the worker is malformed: ${out}"
        ((kb / 1024 >= MIN_FREE_MB)) || die "only $((kb / 1024)) MB free on the worker (need ${MIN_FREE_MB})"
    done
}

check_cli() {
    local link target sha
    [[ ${INSTALLER_CTL_SHA256} =~ ^[0-9a-f]{64}$ ]] \
        || die "INSTALLER_CTL_SHA256 must be the operator-supplied 64-hex sha256 of the installed CLI"
    link="$(host_path "${INSTALLER_CTL_PATH}")"
    target="$(remote_readlink "${link}")" || die "cannot resolve the installed CLI ${link}"
    sha="$(remote_sha "${target}")" || die "cannot read the installed CLI ${target}"
    [[ ${sha} == "${INSTALLER_CTL_SHA256}" ]] \
        || die "the installed CLI ${target} has sha256 ${sha}, not the trusted ${INSTALLER_CTL_SHA256}; update site.env only after reviewing that build"
    CTL_TARGET="${target}"
    CTL_SHA="${sha}"
}

# Манифест должен быть отдельной точкой монтирования на хабе, а не просто строкой
# в install.toml и bind-записью compose.
check_manifest_mount() {
    local manifest out source target
    manifest="$(fact_get manifest_dir)"
    [[ -n ${manifest} ]] || die "install.toml names no manifest_dir"
    out="$(remote "findmnt -n -o SOURCE,TARGET -T $(shq "${manifest}")")" \
        || die "cannot inspect the mount of ${manifest} with findmnt"
    read -r source target <<<"${out}"
    [[ ${target} == "${manifest}" ]] \
        || die "${manifest} is not its own mount (findmnt target ${target:-none}, source ${source:-none})"
}

check_hub_versions() {
    local current link
    link="$(host_path /opt/canterlot/hub/current)"
    current="$(remote "readlink $(shq "${link}")")" || die "cannot read ${link}"
    HUB_PREVIOUS_LINK="${current}"
    HUB_PREVIOUS="${current##*/}"
    [[ ${HUB_PREVIOUS} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "hub current ${current:-missing} names no version"
    remote_test "$(host_path "/opt/canterlot/hub/releases/${HUB_PREVIOUS}/bin/canterlot-hub")" \
        || die "the live hub release ${HUB_PREVIOUS} has no executable"
    HUB_PREVIOUS_SHA="$(remote_sha "$(host_path "/opt/canterlot/hub/releases/${HUB_PREVIOUS}/bin/canterlot-hub")")" \
        || die "cannot read the live hub executable"
    local web
    web="$(remote "readlink $(shq "$(host_path /opt/canterlot/web/build)")")" || die "cannot read the web build link"
    WEB_PREVIOUS_LINK="${web}"
    WEB_PREVIOUS="${web##*/}"
    [[ ${WEB_PREVIOUS} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "web build ${web:-missing} names no version"
    (( $(version_key "${VER}") > $(version_key "${HUB_PREVIOUS}") )) \
        || die "target ${VER} is not newer than the live hub ${HUB_PREVIOUS}"
}

check_worker_versions() {
    local current link sha version
    link="$(worker_path /.local/opt/canterlot/current)"
    current="$(readlink "${link}")" || die "cannot read the worker current link"
    WORKER_PREVIOUS_LINK="${current}"
    sha="$(sha256sum "${link}/bin/canterlot-worker" | cut -d' ' -f1)" \
        || die "cannot read the live worker executable"
    WORKER_PREVIOUS_SHA="${sha}"
    version="$(sed -n 's/^worker_version=//p' "${TMP}/worker-status.facts" | head -1)"
    WORKER_PREVIOUS_VERSION="${version}"
    [[ ${version} == "${HUB_PREVIOUS}" ]] \
        || die "the worker runs ${version:-unknown}, not the live hub ${HUB_PREVIOUS}"
    (( $(version_key "${VER}") > $(version_key "${version}") )) \
        || die "target ${VER} is not newer than the live worker ${version}"
}

destinations() {
    local -a paths=(
        "$(host_path "/opt/canterlot/hub/releases/${VER}")"
        "$(host_path "/opt/canterlot/web/releases/${VER}")"
        "$(host_path "/opt/canterlot/ctl/${VER}")"
    )
    local path rc
    for path in "${paths[@]}"; do
        rc=0
        remote_test "${path}" || rc=$?
        case "${rc}" in
            0) die "the hub already has ${path}; an existing tree is never trusted as the new payload" ;;
            1) ;;
            *) die "cannot determine whether ${path} already exists" ;;
        esac
    done
}

worker_destinations() {
    local path
    for path in "$(worker_path "/.local/opt/canterlot/releases/${VER}")" \
        "$(worker_path "/.local/opt/canterlot/ctl/${VER}")"; do
        if [[ -e ${path} || -L ${path} ]]; then
            die "the worker already has ${path}; an existing tree is never trusted as the new payload"
        fi
    done
}

session_fact() { sed -n "s/^$1=//p" "${SESSION}/preflight.facts" | sed -n 1p; }

session_load() {
    [[ -f ${SESSION}/preflight.facts ]] || die "no preflight facts in ${SESSION}"
    HUB_PREVIOUS="$(session_fact hub_previous)"
    WEB_PREVIOUS="$(session_fact web_previous)"
    WORKER_PREVIOUS_LINK="$(session_fact worker_previous_link)"
    WORKER_PREVIOUS_SHA="$(session_fact worker_previous_sha256)"
    [[ -n ${HUB_PREVIOUS} && -n ${WORKER_PREVIOUS_LINK} ]] \
        || die "the preflight facts in ${SESSION} are incomplete"
}

# --- staging ---------------------------------------------------------------------------

stage_files() {
    (cd "${DIST}/publish" && find . -mindepth 1 -maxdepth 1 -type f -printf '%f\n' | LC_ALL=C sort)
}

verify_remote_tree() {
    local stage="$1" remote_list
    remote_list="$(remote "cd $(shq "${stage}") && find . -mindepth 1 -maxdepth 1 -printf '%f %y\n' | LC_ALL=C sort")" \
        || die "cannot list the staged payload"
    local expected
    expected="$(stage_files | while read -r name; do printf '%s f\n' "${name}"; done)"
    [[ ${remote_list} == "${expected}" ]] \
        || die "the staged payload differs from the published inventory"
    (cd "${DIST}/publish" && sha256sum -- "${@:2}") | remote_pipe "cd $(shq "${stage}") && sha256sum --quiet -c -" \
        || die "a staged file differs from the pinned payload"
}

stage_path() { host_path "/var/lib/canterlot/staging/installer-${SHA12}"; }

# Повторная проверка payload сверяет не только файлы с манифестом, но и
# закреплённые в сеансе отпечатки внешнего/внутреннего манифеста и inventory.
payload_verify_pinned() {
    local key want got
    payload_verify >"${TMP}/payload-now.facts" || return 1
    for key in payload_manifest_sha256 payload_outer_sha256 payload_inventory_sha256; do
        want="$(session_fact "${key}")"
        got="$(sed -n "s/^${key}=//p" "${TMP}/payload-now.facts" | head -1)"
        [[ ${want} =~ ^[0-9a-f]{64}$ && ${want} == "${got}" ]] || return 1
    done
    cp "${TMP}/payload-now.facts" "${TMP}/payload.facts"
}

cmd_stage() {
    local stage target tmp
    local -a names=()
    payload_verify_pinned >/dev/null || exit 2
    stage="$(stage_path)"
    mapfile -t names < <(stage_files)
    if remote_test "${stage}"; then
        verify_remote_tree "${stage}" "${names[@]}"
        log "the exact payload is already staged at ${stage}"
        printf 'stage_dir=%s\nstaged=yes\n' "${stage}"
        return 0
    fi
    target="$(host_path "/var/lib/canterlot/staging")"
    remote "if [ -e $(shq "${target}") ] || [ -L $(shq "${target}") ]; then test -d $(shq "${target}") || exit 1; else mkdir -m 700 $(shq "${target}"); fi" \
        || die "cannot create the staging directory ${target}"
    tmp="${stage}.tmp.$$"
    remote "mkdir -m 700 $(shq "${tmp}")" || die "cannot create ${tmp}"
    tar -C "${DIST}/publish" -cf - -- "${names[@]}" | remote_pipe "tar -C $(shq "${tmp}") -xf -" \
        || die "the payload transfer to ${tmp} failed"
    verify_remote_tree "${tmp}" "${names[@]}"
    if remote_test "${stage}"; then
        log "the staging path ${stage} appeared while transferring; it is left untouched, the temp copy stays at ${tmp}"
        die "the staging path ${stage} appeared while transferring; nothing is overwritten"
    fi
    # Без перезаписи: -n отказывает, если имя появилось между проверкой и mv.
    remote "mv -nT $(shq "${tmp}") $(shq "${stage}")" || die "cannot publish the staged payload without clobbering"
    remote_test "${stage}" || die "the staged payload did not appear at ${stage}"
    verify_remote_tree "${stage}" "${names[@]}"
    log "staged $((${#names[@]})) files at ${stage}"
    printf 'stage_dir=%s\nstaged=yes\n' "${stage}"
}

# --- хаб -------------------------------------------------------------------------------

# Непосредственно перед отправкой в hub (и повторно после PBS) новые закреплённые
# факты сверяются с живым хостом. Отсутствие окна на новой ветке — отказ, а не
# молчаливый возврат к традиционному пути.
check_new_branch_pins() {
    local stable web_file web_sha link sha pin_digest now_digest
    stable="$(session_stable_facts)"
    [[ -f ${SESSION}/window.manifest && -f ${SESSION}/window.facts ]] \
        || die "the new branch has no window.manifest and window.facts; refusing to dispatch"
    [[ -f ${stable} ]] || die "the new branch has no stable snapshot; refusing to dispatch"
    [[ "$(file_sha "${TMP}/install.toml")" == "$(file_fact "${stable}" install_toml_sha256)" ]] \
        || die "install.toml changed since the stable snapshot"
    [[ "$(file_sha "${TMP}/installation.toml")" == "$(file_fact "${stable}" manifest_sha256)" ]] \
        || die "the installation manifest changed since the stable snapshot"
    [[ "$(host_path "${INSTALLER_CTL_PATH}")" == "$(file_fact "${stable}" ctl_path)" ]] \
        || die "the installed CLI path changed since the stable snapshot"
    [[ "${CTL_TARGET}" == "$(file_fact "${stable}" ctl_target)" ]] \
        || die "the installed CLI target changed since the stable snapshot"
    [[ "${CTL_SHA}" == "$(file_fact "${stable}" ctl_sha256)" ]] \
        || die "the installed CLI digest changed since the stable snapshot"
    [[ "${HUB_PREVIOUS_LINK}" == "$(file_fact "${stable}" hub_previous_link)" ]] \
        || die "the live hub link changed since the stable snapshot"
    [[ "${HUB_PREVIOUS_SHA}" == "$(file_fact "${stable}" hub_previous_sha256)" ]] \
        || die "the live hub executable changed since the stable snapshot"
    [[ "${WEB_PREVIOUS_LINK}" == "$(file_fact "${stable}" web_previous_link)" ]] \
        || die "the live web link changed since the stable snapshot"
    web_file="$(host_path /opt/canterlot/web/build/_app/version.json)"
    web_sha="$(remote_sha "${web_file}")" || die "cannot read the installed PWA version ${web_file}"
    [[ ${web_sha} == "$(file_fact "${stable}" web_version_sha256)" ]] \
        || die "the installed PWA version changed since the stable snapshot"
    link="$(readlink "$(worker_path /.local/opt/canterlot/current)")" \
        || die "cannot read the worker current link"
    [[ ${link} == "$(file_fact "${stable}" worker_previous_link)" ]] \
        || die "the worker current link changed since the stable snapshot"
    sha="$(sha256sum "$(worker_path /.local/opt/canterlot/current)/bin/canterlot-worker" | cut -d' ' -f1)" \
        || die "cannot read the live worker executable"
    [[ ${sha} == "$(file_fact "${stable}" worker_previous_sha256)" ]] \
        || die "the worker executable changed since the stable snapshot"
    local worker_ops
    worker_ops="$(fresh_dir worker-ops-now)" || exit 2
    copy_worker_ops "${worker_ops}"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${worker_ops}" \
        --role worker --prefix worker_ops_ --out "${TMP}/worker-baseline-now.json" \
        >"${TMP}/worker-baseline-now.facts"
    now_digest="$(file_fact "${TMP}/worker-baseline-now.facts" worker_ops_digest)"
    pin_digest="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' \
        "${SESSION}/worker-baseline.json")" \
        || die "cannot read the pinned worker operation baseline"
    [[ ${now_digest} == "${pin_digest}" ]] \
        || die "the worker operation records changed since the window baseline"
    [[ ${now_digest} == "$(file_fact "${stable}" worker_ops_digest)" ]] \
        || die "the worker operation records changed since the stable snapshot"
    now_digest="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' \
        "${TMP}/hub-baseline-now.json")" \
        || die "cannot read the current hub operation baseline"
    [[ ${now_digest} == "$(file_fact "${stable}" ops_digest)" ]] \
        || die "the hub operation records changed since the stable snapshot"
}

recheck_hub() {
    local new_branch=no
    check_hub_root
    verify_window_manifest_if_present
    check_caller_context
    session_load
    [[ "$(session_fact stable_sha256)" =~ ^[0-9a-f]{64}$ ]] && new_branch=yes
    if [[ ${new_branch} == yes ]]; then
        [[ -f ${SESSION}/window.manifest && -f ${SESSION}/window.facts ]] \
            || die "the new branch has no window baseline evidence; refusing to dispatch"
    fi
    fetch_install_toml
    install_facts >"${TMP}/install.facts" || exit 2
    [[ "$(fact_get manifest_dir)" == "$(host_path /etc/canterlot/manifest)" ]] \
        || die "manifest_dir $(fact_get manifest_dir) is not the mount documented for this stack"
    check_manifest_mount
    check_cli
    check_hub_versions
    [[ ${HUB_PREVIOUS} == "$(session_fact hub_previous)" ]] \
        || die "the live hub moved from $(session_fact hub_previous) to ${HUB_PREVIOUS} since the preflight"
    destinations
    worker_destinations
    check_disk
    fetch_manifest
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" manifest --file "${TMP}/installation.toml" \
        >"${TMP}/manifest.facts"
    local hub_ops
    hub_ops="$(fresh_dir hub-ops-now)" || exit 2
    fetch_ops "$(host_path "${HUB_OPS}")" "${hub_ops}"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${hub_ops}" \
        --role hub --out "${TMP}/hub-baseline-now.json" >/dev/null
    local want have
    want="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "${SESSION}/hub-baseline.json")"
    have="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "${TMP}/hub-baseline-now.json")"
    [[ ${want} == "${have}" ]] \
        || die "the hub operation records changed since the preflight: another operation is in progress"
    if [[ ${new_branch} == yes ]]; then
        check_new_branch_pins
        check_db_identity || die "the live database identity changed since the preflight"
    fi
    reject_activity
    local stage
    stage="$(stage_path)"
    if ! remote_test "${stage}"; then
        die "the staged payload ${stage} is gone"
    fi
    local -a names=()
    mapfile -t names < <(stage_files)
    verify_remote_tree "${stage}" "${names[@]}"
}

# Список sha256 всех файлов каталога на хосте; пустой/пропавший каталог — отказ.
remote_hash_list() {
    local dir="$1" out="$2"
    remote "test -d $(shq "${dir}") && test \"\$(find $(shq "${dir}") -type f | wc -l)\" -gt 0 && \
        cd $(shq "${dir}") && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum" >"${out}" 2>"${out}.err" \
        || { cat "${out}.err" >&2 2>/dev/null || true; return 1; }
    [[ -s ${out} ]] || return 1
}

# Тождество живой базы установщика (не нативной): сверяем все поля с базовой
# записью. Запрос только читает.
check_db_identity() {
    local sql out
    sql="select (select system_identifier::text from pg_control_system()) || '|' || (select oid::text from pg_database where datname = current_database()) || '|' || installation_id || '|' || restore_generation || '|' || owner_id from installation"
    out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T postgres psql -U postgres -d canterlot -tAc $(shq "${sql}")")" \
        || die "cannot read the database identity from the installer stack"
    out="${out//[[:space:]]/}"
    python3 -I - "${out}" "${SESSION}/preflight.facts" <<'PY' || return 1
import sys
row = sys.argv[1].split("|")
if len(row) != 5:
    sys.exit("the database identity query returned an unexpected shape")
system, oid, installation, restore, owner = row
facts = {}
for line in open(sys.argv[2], encoding="utf-8"):
    key, sep, value = line.rstrip("\n").partition("=")
    if sep:
        facts[key] = value
want = {
    "system": facts.get("ops_system_identifier"),
    "oid": facts.get("ops_database_oid"),
    "installation": facts.get("ops_installation_id"),
    "restore": facts.get("ops_restore_generation"),
    "owner": facts.get("ops_owner_id"),
}
got = {"system": system, "oid": oid, "installation": installation, "restore": restore, "owner": owner}
for key, value in want.items():
    if value and value != got[key]:
        sys.exit(f"the live database identity differs ({key})")
print("db_identity=ok")
PY
}

docker_ps_id() {
    local service="$1" out
    out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") ps -q $(shq "${service}")")" \
        || die "docker compose ps failed for ${service}"
    [[ -n ${out} ]] || die "the ${service} container is not running"
    printf '%s' "${out%%$'\n'*}"
}

docker_inspect() {
    local id="$1" format="$2"
    remote "docker inspect --format $(shq "${format}") $(shq "${id}")"
}

verify_hub_live() {
    local expected_record="$1" stage record_id current web version_out split=no
    local -a names=()
    verify_window_manifest_if_present
    # Новая ветка проверяет живую установку только с полным набором окна: потерянные
    # доказательства — отказ, а не молчаливый возврат к традиционному набору.
    [[ "$(session_fact stable_sha256)" =~ ^[0-9a-f]{64}$ ]] && split=yes
    require_split_window_evidence
    # Свежий снимок раскладки: verify_hub_live зовётся и из отдельного процесса --continue.
    fetch_install_toml
    install_facts >"${TMP}/install.facts" || return 1
    check_manifest_mount
    check_disk
    if [[ ${split} == yes && "$(file_sha "${TMP}/install.toml")" != "$(session_fact install_toml_sha256)" ]]; then
        die "install.toml changed since the stable snapshot"
    fi
    fetch_manifest
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" manifest --file "${TMP}/installation.toml" \
        >"${TMP}/manifest.facts" || return 1
    if [[ ${split} == yes && "$(file_sha "${TMP}/installation.toml")" != "$(session_fact manifest_sha256)" ]]; then
        die "the installation manifest changed since the stable snapshot"
    fi
    local grpc
    grpc="$(fact_get grpc_endpoint)"
    [[ ${grpc##*:} == "${GRPC_PORT}" ]] || die "grpc_endpoint ${grpc} does not use the expected port ${GRPC_PORT}"
    mapfile -t names < <(stage_files)
    stage="$(stage_path)"
    verify_remote_tree "${stage}" "${names[@]}"
    fetch_ops "$(host_path "${HUB_OPS}")" "${TMP}/hub-ops-after"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-after --dir "${TMP}/hub-ops-after" \
        --baseline "${SESSION}/hub-baseline.json" --target "${VER}" --role hub \
        --previous "${HUB_PREVIOUS}" ${expected_record:+--expect-id "${expected_record}"} \
        >"${TMP}/hub-record.facts" || return 1
    record_id="$(sed -n 's/^record_id=//p' "${TMP}/hub-record.facts" | head -1)"
    # Манифест после успеха хаба обязан называть ту же установку и поколение
    # восстановления, что закреплены до отправки.
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" identity --dir "${TMP}/hub-ops-after" \
        --manifest "${TMP}/installation.toml" >/dev/null || return 1
    check_db_identity || return 1
    local dump
    dump="$(sed -n 's/^record_dump=//p' "${TMP}/hub-record.facts" | head -1)"
    [[ -n ${dump} && ${dump} == /* ]] || die "the hub operation records no pre-update dump"
    remote_test "${dump}" || die "the recorded pre-update dump ${dump} is missing"
    # Ссылка, утилита и контейнер проверяются независимо от пробы: проба печатает
    # версию своего бинаря, а не установленного дерева.
    current="$(remote "readlink $(shq "$(host_path /opt/canterlot/hub/current)")")" || die "cannot read the hub current link"
    [[ ${current} == "releases/${VER}" ]] || die "hub current is ${current}, not releases/${VER}"
    current="$(remote_sha "$(host_path "/opt/canterlot/hub/current/bin/canterlot-hub")")" \
        || die "cannot read the installed hub executable"
    [[ ${current} == "$(sed -n 's/^hub_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the installed hub executable differs from the pinned archive"
    local ctl_target ctl_version
    ctl_target="$(remote_readlink "$(host_path "${INSTALLER_CTL_PATH}")")" || die "cannot resolve the installed CLI"
    ctl_version="${ctl_target##*/ctl/}"
    ctl_version="${ctl_version%%/*}"
    [[ ${ctl_version} == "${VER}" ]] || die "the installed CLI is ${ctl_target}, not the target ${VER}"
    current="$(remote_sha "${ctl_target}")" || die "cannot read the installed CLI"
    [[ ${current} == "$(sed -n 's/^ctl_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the installed CLI differs from the pinned archive"
    local id pid mounts
    id="$(docker_ps_id hub)"
    pid="$(docker_inspect "${id}" '{{.State.Pid}}')" || die "cannot inspect the hub container"
    if ! [[ ${pid} =~ ^[0-9]+$ ]] || ((pid <= 0)); then
        die "the hub container has no live pid"
    fi
    mounts="${TMP}/hub-mounts.json"
    docker_inspect "${id}" '{{json .Mounts}}' >"${mounts}" || die "cannot read the hub mounts"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" mounts --file "${mounts}" \
        --source "$(host_path "/opt/canterlot/hub/releases/${VER}")" \
        --dest /opt/canterlot/hub/current >/dev/null || return 1
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" mounts --file "${mounts}" \
        --source "$(fact_get manifest_dir)" --dest /etc/canterlot/manifest >/dev/null || return 1
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" mount-guard --file "${mounts}" >/dev/null || return 1
    version_out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T hub sha256sum /opt/canterlot/hub/current/bin/canterlot-hub")" \
        || die "cannot hash the hub executable inside the container"
    [[ ${version_out%% *} == "$(sed -n 's/^hub_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the executable inside the hub container differs from the installed one"
    version_out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T hub sha256sum /proc/1/exe")" \
        || die "cannot hash the running hub process in the container"
    [[ ${version_out%% *} == "$(sed -n 's/^hub_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the running hub process differs from the pinned archive"
    version_out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T hub /opt/canterlot/hub/current/bin/canterlot-hub probe --config ${HUB_CONFIG}")" \
        || die "the hub probe failed"
    printf '%s' "${version_out}" | python3 -I -c '
import json, sys
try:
    probe = json.load(sys.stdin)
except Exception as err:
    sys.exit(f"probe printed no JSON: {err}")
if probe.get("ready") is not True:
    sys.exit("probe says the hub is not ready")
print("hub_probe=ready")
' >"${TMP}/probe.facts" 2>&1 || die "$(cat "${TMP}/probe.facts" 2>/dev/null)"
    web="$(remote "readlink $(shq "$(host_path /opt/canterlot/web/build)")")" || die "cannot read the web build link"
    [[ ${web} == "releases/${VER}" ]] || die "web build is ${web}, not releases/${VER}"
    local web_id
    web_id="$(docker_ps_id caddy)"
    docker_inspect "${web_id}" '{{json .NetworkSettings}}' >"${TMP}/caddy-network.json" || die "cannot inspect caddy"
    docker_inspect "${id}" '{{json .NetworkSettings}}' >"${TMP}/hub-network.json" || die "cannot inspect hub"
    remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T caddy cat /srv/canterlot-web/build/_app/version.json" \
        >"${TMP}/container-web-version.json" || die "cannot read the PWA version in caddy"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" web-version --file "${TMP}/container-web-version.json" \
        --sha12 "${SHA12}" >/dev/null || return 1
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ports --hub "${TMP}/hub-network.json" \
        --caddy "${TMP}/caddy-network.json" --install-toml "${TMP}/install.toml" >/dev/null || return 1
    remote_hash_list "$(host_path "/opt/canterlot/web/releases/${WEB_PREVIOUS}/_app/immutable")" \
        "${TMP}/chunks-previous.txt" || die "the previous PWA immutable chunks are missing, unreadable or empty"
    remote_hash_list "$(host_path "/opt/canterlot/web/releases/${VER}/_app/immutable")" \
        "${TMP}/chunks-current.txt" || die "the new PWA immutable chunks are missing, unreadable or empty"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" old-chunks \
        --previous "${TMP}/chunks-previous.txt" --current "${TMP}/chunks-current.txt" >"${TMP}/chunks.facts" \
        || return 1
    curl -fsS --max-time 15 "${ORIGIN}/_app/version.json" >"${TMP}/public-web-version.json" \
        || die "the public PWA version at ${ORIGIN}/_app/version.json is unavailable"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" web-version --file "${TMP}/public-web-version.json" \
        --sha12 "${SHA12}" >/dev/null || return 1
    local socket
    socket="$(fact_get speech_socket)"
    if [[ -n ${socket} ]]; then
        remote "test -S $(shq "$(host_path "${socket}")")" \
            || die "the configured speech socket ${socket} is not a socket"
        # Доступ проверяется из контейнера хаба, а не только наличием файла на хосте.
        remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T hub test -S $(shq "${socket}")" \
            || die "the hub container cannot access the speech socket ${socket}"
        remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T hub /opt/canterlot/hub/current/bin/canterlot-speech health --socket $(shq "${socket}")" \
            >"${TMP}/speech-health.json" 2>&1 \
            || die "the speech health check failed inside the hub container"
        printf '%s' "$(cat "${TMP}/speech-health.json")" | python3 -I -c '
import json, sys
try:
    value = json.load(sys.stdin)
except Exception as err:
    sys.exit(f"speech health printed no JSON: {err}")
if value.get("ok") is not True:
    sys.exit("speech health is not ok")
' >/dev/null || die "the speech health check did not report ok=true"
        printf 'speech_socket=ok\n'
    fi
    cat "${TMP}/hub-record.facts"
    cat "${TMP}/probe.facts"
    cat "${TMP}/chunks.facts"
    printf 'hub_record=%s\nhub_link=%s\nhub_exe_sha256=%s\n' "${record_id}" "${current}" \
        "$(sed -n 's/^hub_bin_sha256=//p' "${TMP}/payload.facts")"
    return 0
}

# Тождество принятого хоста без payload: читается перед тегом и повторяется в
# preflight. Ничего не пишет на хаб и воркер.
cmd_identity() {
    require_version
    need_value SESSION "--session"
    need_value ORIGIN "SITE_ORIGIN"
    mkdir -p "${SESSION}"
    chmod 700 "${SESSION}"
    check_cli
    hub_baseline
    check_manifest_mount
    check_hub_versions
    destinations
    worker_destinations
    check_disk
    worker_baseline "${HUB_PREVIOUS}" "${HUB_PREVIOUS}"
    check_worker_versions
    if ! maintenance_version_managed "${HUB_PREVIOUS}"; then
        reject_activity
    fi
    {
        printf 'backend=installer\n'
        printf 'install_toml=%s\n' "$(host_path /etc/canterlot/install.toml)"
        printf 'ctl_path=%s\nctl_target=%s\nctl_sha256=%s\n' \
            "$(host_path "${INSTALLER_CTL_PATH}")" "${CTL_TARGET}" "${CTL_SHA}"
        printf 'hub_previous=%s\nhub_previous_sha256=%s\nweb_previous=%s\n' \
            "${HUB_PREVIOUS}" "${HUB_PREVIOUS_SHA}" "${WEB_PREVIOUS}"
        printf 'worker_previous_link=%s\nworker_previous_sha256=%s\nworker_previous=%s\n' \
            "${WORKER_PREVIOUS_LINK}" "${WORKER_PREVIOUS_SHA}" "${WORKER_PREVIOUS_VERSION}"
        cat "${TMP}/hub-baseline.facts"
        cat "${TMP}/identity.facts"
        cat "${TMP}/worker-status.facts"
        cat "${TMP}/worker-baseline.facts"
    } | tee "${SESSION}/identity.facts"
}

cmd_preflight() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    need_value ORIGIN "SITE_ORIGIN"
    mkdir -p "${SESSION}"
    chmod 700 "${SESSION}"
    cmd_identity >/dev/null
    payload_pin >"${TMP}/payload.facts"
    payload_verify >/dev/null
    {
        cat "${SESSION}/identity.facts"
        cat "${TMP}/payload.facts"
        printf 'stage_dir=%s\n' "$(stage_path)"
    } | tee "${SESSION}/preflight.facts"
}

hub_remote_update() {
    printf 'dispatched=yes\n'
    local rc=0 verify_rc=0
    set +e
    remote "env -u CANTERLOT_CTL_WORKER_ONLY -u CANTERLOT_CTL_IN_UNIT -u CANTERLOT_REEXEC \
        timeout ${UPDATE_TIMEOUT} $(shq "${CTL_TARGET}") update --version $(shq "${VER}") --from-dir $(shq "$(stage_path)")" \
        >"${SESSION}/hub-update-tool.log" 2>&1
    rc=$?
    set -e
    log "hub update exited ${rc}"
    printf 'hub_update_exit=%s\n' "${rc}"
    if ((rc == 0)); then
        ( verify_hub_live "" ) || verify_rc=$?
        if ((verify_rc == 0)); then
            return 0
        fi
        log "the hub command exited 0 but the operation evidence is not clean"
        return 3
    fi
    fetch_ops "$(host_path "${HUB_OPS}")" "${TMP}/hub-ops-failed" 2>/dev/null || return 3
    if python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-after --dir "${TMP}/hub-ops-failed" \
        --baseline "${SESSION}/hub-baseline.json" --target "${VER}" --role hub \
        --previous "${HUB_PREVIOUS}" --outcome-only >"${TMP}/hub-failed.facts" 2>/dev/null; then
        local result
        result="$(sed -n 's/^record_result=//p' "${TMP}/hub-failed.facts" | head -1)"
        case "${result}" in
            NeedsOwner | RolledBack | FailedBeforeChange | Aborted) return 1 ;;
            Done) log "the hub recorded Done but the command exited ${rc}: the outcome is ambiguous"; return 3 ;;
            *) return 3 ;;
        esac
    fi
    return 3
}

cmd_hub() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    payload_verify_pinned || exit 2
    recheck_hub
    local pinned_version stable preflight stable_sha compat_sha prev managed=no
    pinned_version="$(session_fact hub_previous)"
    [[ ${pinned_version} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
        || die "the pinned preflight names no installed version for hub dispatch"
    stable="$(session_stable_facts)"
    preflight="${SESSION}/preflight.facts"
    [[ -f ${preflight} && ! -L ${preflight} ]] \
        || die "the pinned preflight facts are missing for hub dispatch"
    stable_sha="$(session_fact stable_sha256)"
    compat_sha="$(session_fact compat_sha256)"
    if [[ -e ${stable} || -L ${stable} ]]; then
        [[ -f ${stable} && ! -L ${stable} ]] \
            || die "the stable snapshot is not a safe regular file"
        prev="$(file_fact "${stable}" hub_previous)"
        [[ ${prev} == "${pinned_version}" ]] \
            || die "the stable snapshot names installed version ${prev:-none}, not the checked ${pinned_version}"
    elif maintenance_version_managed "${pinned_version}"; then
        die "the managed hub dispatch requires the pinned stable snapshot"
    fi
    if maintenance_version_managed "${pinned_version}"; then
        managed=yes
        [[ ${stable_sha} =~ ^[0-9a-f]{64}$ && "$(file_sha "${stable}")" == "${stable_sha}" ]] \
            || die "the managed stable snapshot does not match the pinned preflight"
        [[ ${compat_sha} =~ ^[0-9a-f]{64}$ ]] \
            || die "the managed preflight names no pinned compatibility check"
        [[ "$(file_fact "${preflight}" stable_sha256)" == "${stable_sha}" \
            && "$(file_fact "${preflight}" compat_sha256)" == "${compat_sha}" ]] \
            || die "the managed preflight does not bind the stable and compatibility pins"
        [[ -n ${WINDOW_SHA256} ]] \
            || die "the managed hub dispatch requires --window-sha256"
        [[ -f ${SESSION}/window.facts && ! -L ${SESSION}/window.facts \
            && "$(file_sha "${SESSION}/window.facts")" == "${WINDOW_SHA256}" ]] \
            || die "the managed window facts do not match the externally pinned window hash"
    elif [[ -n ${stable_sha} || -n ${compat_sha} ]]; then
        [[ ${stable_sha} =~ ^[0-9a-f]{64}$ && ${compat_sha} =~ ^[0-9a-f]{64}$ ]] \
            || die "the legacy preflight carries incomplete stable or compatibility pins"
        [[ -f ${stable} && ! -L ${stable} && "$(file_sha "${stable}")" == "${stable_sha}" ]] \
            || die "the legacy stable snapshot does not match the pinned preflight"
        [[ "$(file_fact "${preflight}" stable_sha256)" == "${stable_sha}" \
            && "$(file_fact "${preflight}" compat_sha256)" == "${compat_sha}" ]] \
            || die "the legacy preflight does not bind its stable and compatibility pins"
    fi
    if [[ ${managed} == yes ]]; then
        local expected_pbs maint out rc=0 code stage
        expected_pbs="$(file_fact "${SESSION}/window.facts" pbs_sha256)"
        [[ ${expected_pbs} =~ ^[0-9a-f]{64}$ ]] \
            || die "the managed window records no PBS snapshot digest"
        [[ -f ${SESSION}/snapshot.json && ! -L ${SESSION}/snapshot.json \
            && "$(file_sha "${SESSION}/snapshot.json")" == "${expected_pbs}" ]] \
            || die "the PBS snapshot record changed after the window"
        maint="$(maintenance_session_dir)"
        [[ -f "${maint}/snapshot.json" && ! -L "${maint}/snapshot.json" ]] \
            || die "the managed PBS snapshot record is missing"
        cmp -s "${SESSION}/snapshot.json" "${maint}/snapshot.json" \
            || die "the managed PBS snapshot record differs from the window copy"
        recheck_hub
        pre_mutation_worker_check "${HUB_PREVIOUS}"
        out="${TMP}/maintenance-handoff.out"
        maintenance_run "${out}" handoff "${maint}" || rc=$?
        code="$(sed -n 's/^code=//p' "${out}" | head -1)"
        [[ -n ${code} ]] || code="$(sed -n 's/^error: //p' "${out}.err" | head -1)"
        stage=""
        if [[ -f "${maint}/maintenance-prepare.json" && ! -L "${maint}/maintenance-prepare.json" ]]; then
            stage="$(maintenance_state_stage "${maint}/maintenance-prepare.json" || true)"
        fi
        case "${rc}" in
            0)
                grep -qx 'outcome=dispatched' "${out}" \
                    || { log "the managed maintenance handoff returned no dispatched outcome"; exit 3; }
                ;;
            1 | 2)
                case "${stage}:${code}" in
                    dispatch_intent:* | handoff_dispatched:* | \
                    *:coordinator_handoff_intent_recorded | *:status_phase_intent | \
                    *:state_handoff_intent | *:state_uncertain | *:state_busy | \
                    *:state_corrupt | *:state_unsafe | *:state_write_failed)
                        log "the managed maintenance handoff may have recorded an intent; manual reconciliation is required${code:+ (${code})}"
                        exit 3 ;;
                esac
                die "the managed maintenance handoff refused before dispatch${code:+ (${code})}"
                ;;
            *)
                log "the managed maintenance handoff is uncertain${code:+ (${code})}; manual reconciliation is required"
                exit 3
                ;;
        esac
        hub_remote_update
        return $?
    fi
    snapshot_ensure
    recheck_hub
    pre_mutation_worker_check "${HUB_PREVIOUS}"
    hub_remote_update
}

# --- воркер ----------------------------------------------------------------------------

wait_for_hub() {
    local waited=0 status="${TMP}/worker-status.json" current config
    current="$(worker_path /.local/opt/canterlot/current)"
    config="$(worker_path /.config/canterlot/worker.toml)"
    while :; do
        "${current}/bin/canterlot-worker" status --json --config "${config}" >"${status}" 2>/dev/null || true
        if grep -q "\"hub_version\"[[:space:]]*:[[:space:]]*\"${VER}\"" "${status}" 2>/dev/null; then
            return 0
        fi
        ((waited < HUB_WAIT)) || die "the worker still does not see hub ${VER} after ${HUB_WAIT} s"
        sleep 2
        waited=$((waited + 2))
    done
}

install_target_cli() {
    local archive work target sha dir
    archive="${DIST}/publish/canterlot-${VER}-x86_64-linux.tar.gz"
    work="${TMP}/ctl-${SHA12}"
    mkdir -p "${work}"
    tar -xzf "${archive}" -C "${work}" canterlot || die "cannot unpack the target CLI"
    sha="$(sha256sum "${work}/canterlot" | cut -d' ' -f1)"
    [[ ${sha} == "$(sed -n 's/^ctl_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the unpacked target CLI differs from the pinned archive"
    target="$(worker_path "/.local/state/canterlot-ctl/installer-${SHA12}")"
    dir="${target%/*}"
    mkdir -p "${dir}"
    chmod 700 "${dir}"
    install -m 0755 "${work}/canterlot" "${target}" || die "cannot install the target CLI"
    printf '%s' "${target}"
}

verify_worker_live() {
    local expected="$1" current version status config
    verify_window_manifest_if_present
    require_split_window_evidence
    status="${TMP}/worker-status-after.json"
    current="$(worker_path /.local/opt/canterlot/current)"
    [[ "$(readlink "${current}")" == "releases/${VER}" ]] \
        || die "worker current is $(readlink "${current}"), not releases/${VER}"
    version="$(sha256sum "${current}/bin/canterlot-worker" | cut -d' ' -f1)"
    [[ ${version} == "$(sed -n 's/^worker_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the installed worker executable differs from the pinned archive"
    config="$(worker_path /.config/canterlot/worker.toml)"
    "${current}/bin/canterlot-worker" status --json --config "${config}" >"${status}" || die "cannot read the worker status"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" worker-after --file "${status}" \
        --snapshot "${SESSION}/worker-executions.json" --version "${VER}" --hub-version "${VER}" \
        >"${TMP}/worker-after.facts" || return 1
    check_worker_pid "releases/${VER}" "$(sed -n 's/^worker_bin_sha256=//p' "${TMP}/payload.facts")"
    check_caller_context
    check_worker_live "${INSTALLER_CONNECT_WAIT:-60}" "${DIST}/EXPECT"
    [[ -d "$(worker_path /.local/state/canterlot-ctl/ops)" ]] || return 1
    copy_worker_ops "${TMP}/worker-ops-after" || return 1
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-after --dir "${TMP}/worker-ops-after" \
        --baseline "${SESSION}/worker-baseline.json" --target "${VER}" --role worker \
        ${expected:+--expect-id "${expected}"} >"${TMP}/worker-record.facts" || return 1
    local record_id
    record_id="$(sed -n 's/^record_id=//p' "${TMP}/worker-record.facts" | head -1)"
    [[ -n ${record_id} ]] || die "the worker operation record has no id"
    cat "${TMP}/worker-record.facts"
    printf 'worker_record=%s\nworker_current=%s\nworker_exe_sha256=%s\n' \
        "${record_id}" "$(readlink "${current}")" "${version}"
}

cmd_worker() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    session_load
    payload_verify_pinned || exit 2
    ( verify_hub_live "${HUB_RECORD:-}" ) || die "the hub result does not verify before the worker dispatch"
    reject_activity
    local current config rc=0 verify_rc=0
    current="$(worker_path /.local/opt/canterlot/current)"
    config="$(worker_path /.config/canterlot/worker.toml)"
    [[ "$(readlink "${current}")" == "${WORKER_PREVIOUS_LINK}" ]] \
        || die "the worker current moved from ${WORKER_PREVIOUS_LINK} since the preflight"
    [[ "$(sha256sum "${current}/bin/canterlot-worker" | cut -d' ' -f1)" == "${WORKER_PREVIOUS_SHA}" ]] \
        || die "the worker executable changed since the preflight"
    copy_worker_ops "${TMP}/worker-ops-now"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/worker-ops-now" \
        --role worker --prefix worker_ops_ --out "${TMP}/worker-baseline-now.json" >/dev/null
    local want_worker have_worker
    want_worker="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "${SESSION}/worker-baseline.json")"
    have_worker="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "${TMP}/worker-baseline-now.json")"
    [[ ${want_worker} == "${have_worker}" ]] \
        || die "the worker operation records changed since the preflight: another operation is in progress"
    worker_destinations
    wait_for_hub
    pre_mutation_worker_check "${VER}"
    local ctl
    ctl="$(install_target_cli)"
    printf 'dispatched=yes\n'
    set +e
    env -u CANTERLOT_CTL_WORKER_ONLY -u CANTERLOT_CTL_IN_UNIT -u CANTERLOT_REEXEC \
        HOME="${WORKER_HOME}" "${ctl}" update --version "${VER}" --from-dir "${DIST}/publish" \
        >"${SESSION}/worker-update-tool.log" 2>&1
    rc=$?
    set -e
    log "worker update exited ${rc}"
    printf 'worker_update_exit=%s\n' "${rc}"
    if ((rc == 0)); then
        ( verify_worker_live "" ) || verify_rc=$?
        if ((verify_rc == 0)); then
            return 0
        fi
        log "the worker command exited 0 but the operation evidence is not clean"
        return 3
    fi
    mkdir -p "${TMP}/worker-ops-failed"
    [[ -d "$(worker_path /.local/state/canterlot-ctl/ops)" ]] || return 3
    copy_worker_ops "${TMP}/worker-ops-failed" || return 3
    if python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-after --dir "${TMP}/worker-ops-failed" \
        --baseline "${SESSION}/worker-baseline.json" --target "${VER}" --role worker \
        --outcome-only >"${TMP}/worker-failed.facts" 2>/dev/null; then
        local result
        result="$(sed -n 's/^record_result=//p' "${TMP}/worker-failed.facts" | head -1)"
        case "${result}" in
            NeedsOwner | RolledBack | FailedBeforeChange | Aborted) return 1 ;;
            Done) log "the worker recorded Done but the command exited ${rc}: the outcome is ambiguous"; return 3 ;;
            *) return 3 ;;
        esac
    fi
    return 3
}

maintenance_state_file() {
    printf '%s/maintenance-prepare.json' "$(maintenance_session_dir)"
}

maintenance_verifies_reconciled_live() {
    local stable state_file out rc=0 stage
    stable="$(session_stable_facts)"
    state_file="$(maintenance_state_file)"
    if [[ -f ${stable} && ! -L ${stable} ]] \
        && maintenance_version_managed "$(file_fact "${stable}" hub_previous)"; then
        [[ -f ${state_file} && ! -L ${state_file} ]] \
            || die "the managed maintenance state is missing; publication is withheld"
    elif [[ ! -e ${state_file} && ! -L ${state_file} ]]; then
        return 0
    fi
    [[ -f ${state_file} && ! -L ${state_file} ]] \
        || die "the maintenance state is not a safe regular file; publication is withheld"
    stage="$(maintenance_state_stage "${state_file}" || true)"
    out="${TMP}/maintenance-check-reconciled.out"
    maintenance_run "${out}" check-reconciled "$(maintenance_session_dir)" || rc=$?
    if ((rc != 0)); then
        die "the maintenance reconciliation is not confirmed at stage ${stage:-unknown}; publication is withheld until an exact reconciled update is proven"
    fi
    grep -qx 'outcome=reconciled' "${out}" \
        || die "the maintenance reconciliation check returned no reconciled outcome; publication is withheld"
    grep -qx 'update_outcome=updated' "${out}" \
        || die "the maintenance reconciliation is not the updated outcome; publication is withheld"
}

cmd_reconcile() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    session_load
    payload_verify_pinned || exit 2
    maintenance_managed_mode || die "maintenance reconciliation is only available on the managed path"
    local maint state_file logf out rc=0 code stage
    maint="$(maintenance_session_dir)"
    state_file="$(maintenance_state_file)"
    [[ -f ${state_file} && ! -L ${state_file} ]] \
        || die "the managed maintenance state is missing; the update is not reconciled"
    stage="$(maintenance_state_stage "${state_file}" || true)"
    case "${stage}" in
        dispatch_intent|reconcile_intent|reconcile_waiting|reconcile_refused|reconcile_uncertain|handoff_dispatched|reconciled_updated|reconciled_rolled_back)
            ;;
        *) die "the managed maintenance state is not at a reconcilable stage (${stage:-unknown})" ;;
    esac
    logf="${TMP}/reconcile-carrier.log"
    ( verify_hub_live "${HUB_RECORD}" && verify_worker_live "${WORKER_RECORD}" ) >"${logf}" 2>&1 \
        || { tail -20 "${logf}" >&2; die "the target hub and carrier worker do not verify before maintenance reconciliation"; }
    out="${TMP}/maintenance-reconcile.out"
    maintenance_run "${out}" reconcile "${maint}" --outcome updated || rc=$?
    if ((rc == 0)); then
        grep -qx 'outcome=reconciled' "${out}" \
            || die "the maintenance reconciliation returned no confirmed reconciled outcome"
        grep -qx 'update_outcome=updated' "${out}" \
            || die "the maintenance reconciliation returned a non-updated outcome"
        grep -qx 'released=yes' "${out}" \
            || die "the maintenance reconciliation returned without a confirmed release"
        printf 'reconciled=yes\nmaintenance_update=updated\n'
        return 0
    fi
    code="$(sed -n 's/^code=//p' "${out}" | head -1)"
    stage="$(maintenance_state_stage "${state_file}" || true)"
    log "the maintenance reconciliation is not confirmed${code:+ (${code})}${stage:+ at stage ${stage}}; the hold remains closed and publication is withheld"
    printf 'reconciled=no\n'
    if ((rc == 1)); then
        return 1
    fi
    return 3
}

cmd_reconcile_rollback() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    need_value ORIGIN "--origin"
    session_load
    payload_verify_pinned || exit 2
    maintenance_managed_mode || die "rollback reconciliation is only available on the managed path"
    local maint state_file stable stable_sha prev state_stage
    local install restore carrier build
    maint="$(maintenance_session_dir)"
    state_file="$(maintenance_state_file)"
    [[ -f ${state_file} && ! -L ${state_file} ]] \
        || die "the managed maintenance state is missing; the hold remains closed"
    state_stage="$(maintenance_state_stage "${state_file}" || true)"
    case "${state_stage}" in
        handoff_dispatched|reconcile_intent|reconcile_waiting|reconcile_refused|reconcile_uncertain|reconciled_rolled_back)
            ;;
        *) die "rollback reconciliation refused at stage ${state_stage:-unknown}; the hold remains closed" ;;
    esac
    stable="$(session_stable_facts)"
    [[ -f ${stable} && ! -L ${stable} ]] || die "no pinned stable snapshot for rollback reconciliation"
    stable_sha="$(session_fact stable_sha256)"
    stable_verify_pinned "${stable_sha}"
    compat_verify_pinned "$(file_fact "$(session_compat_facts)" compat_sha256)"
    prev="$(file_fact "${stable}" hub_previous)"
    [[ ${prev} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && ${prev} != "${VER}" ]] \
        || die "the pinned previous version ${prev:-none} is not a valid rollback target"
    install="$(file_fact "${stable}" ops_installation_id)"
    restore="$(file_fact "${stable}" ops_restore_generation)"
    carrier="$(worker_machine_id)"
    build="$(maintenance_build_identity)"
    check_hub_root
    local window="${SESSION}/window.facts"
    [[ -f ${window} && ! -L ${window} && -f ${SESSION}/window.manifest && ! -L ${SESSION}/window.manifest ]] \
        || die "the managed rollback window evidence is missing"
    verify_window_manifest_if_present
    [[ "$(file_fact "${window}" stable_sha256)" == "${stable_sha}" \
        && "$(file_fact "${window}" preflight_sha256)" == "$(file_sha "${SESSION}/preflight.facts")" \
        && -f ${SESSION}/snapshot.json && ! -L ${SESSION}/snapshot.json \
        && "$(file_fact "${window}" pbs_sha256)" == "$(file_sha "${SESSION}/snapshot.json")" ]] \
        || die "the managed rollback window does not match the pinned evidence"
    cmp -s "${SESSION}/snapshot.json" "${maint}/snapshot.json" \
        || die "the managed rollback window does not match the pinned evidence"
    fetch_install_toml
    install_facts >"${TMP}/install.facts" || exit 2
    [[ "$(file_sha "${TMP}/install.toml")" == "$(file_fact "${stable}" install_toml_sha256)" ]] \
        || die "install.toml changed since the pinned stable snapshot; rollback reconciliation is held"
    check_manifest_mount
    fetch_manifest
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" manifest --file "${TMP}/installation.toml" \
        >"${TMP}/manifest.facts" || exit 2
    [[ "$(file_sha "${TMP}/installation.toml")" == "$(file_fact "${stable}" manifest_sha256)" ]] \
        || die "the installation manifest changed since the pinned stable snapshot; rollback reconciliation is held"
    local ctl_path ctl_target ctl_sha
    ctl_path="$(host_path "${INSTALLER_CTL_PATH}")"
    [[ ${ctl_path} == "$(file_fact "${stable}" ctl_path)" ]] \
        || die "the installed CLI path changed since the pinned stable snapshot"
    ctl_target="$(remote_readlink "${ctl_path}")" || die "cannot resolve the installed CLI"
    # self_update меняет ссылку до обновления хаба. Откат хаба и базы её не возвращает.
    local pinned_ctl release_ctl
    pinned_ctl="$(file_fact "${stable}" ctl_target)"
    release_ctl="$(host_path "/opt/canterlot/ctl/${VER}/canterlot")"
    [[ ${ctl_target} == "${pinned_ctl}" || ${ctl_target} == "${release_ctl}" ]] \
        || die "the installed CLI target matches neither the pinned snapshot nor the release"
    ctl_sha="$(remote_sha "${ctl_target}")" || die "cannot read the installed CLI"
    [[ ${ctl_sha} =~ ^[0-9a-f]{64}$ ]] || die "invalid installed CLI digest"
    [[ ( ${ctl_target} == "${pinned_ctl}" && ${ctl_sha} == "$(file_fact "${stable}" ctl_sha256)" ) \
        || ( ${ctl_target} == "${release_ctl}" && ${ctl_sha} == "$(file_fact "${TMP}/payload.facts" ctl_bin_sha256)" ) ]] \
        || die "the installed CLI digest does not match the verified digest for its path"
    local hub_current hub_sha worker_current worker_sha hub_id hub_pid probe_out
    hub_current="$(remote "readlink $(shq "$(host_path /opt/canterlot/hub/current)")")" \
        || die "cannot read the live hub link; rollback reconciliation is held"
    [[ ${hub_current} == "releases/${prev}" ]] \
        || die "the live hub is ${hub_current:-unknown}, not the rolled-back releases/${prev}; rollback reconciliation is held"
    hub_sha="$(remote_sha "$(host_path "/opt/canterlot/hub/releases/${prev}/bin/canterlot-hub")")" \
        || die "cannot read the rolled-back hub executable"
    [[ ${hub_sha} == "$(file_fact "${stable}" hub_previous_sha256)" ]] \
        || die "the live hub executable differs from the pinned previous release; rollback reconciliation is held"
    hub_id="$(docker_ps_id hub)" || die "the hub container is not running"
    hub_pid="$(docker_inspect "${hub_id}" '{{.State.Pid}}')" || die "cannot inspect the hub container"
    if ! [[ ${hub_pid} =~ ^[0-9]+$ ]] || ((hub_pid <= 0)); then
        die "the hub container has no live pid"
    fi
    probe_out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T hub /opt/canterlot/hub/current/bin/canterlot-hub probe --config ${HUB_CONFIG}")" \
        || die "the rolled-back hub probe failed"
    printf '%s' "${probe_out}" | python3 -I -c '
import json, sys
version = sys.argv[1]
try:
    probe = json.load(sys.stdin)
except Exception as err:
    sys.exit(f"probe printed no JSON: {err}")
if probe.get("ready") is not True or probe.get("version") != version:
    sys.exit("the rolled-back hub probe does not report the previous version")
' "${prev}" || die "the live hub is not ready on the previous version; rollback reconciliation is held"
    worker_current="$(readlink "$(worker_path /.local/opt/canterlot/current)")" \
        || die "cannot read the worker current link"
    [[ ${worker_current} == "$(file_fact "${stable}" worker_previous_link)" ]] \
        || die "the worker is ${worker_current:-unknown}, not the pinned previous release; rollback reconciliation is held"
    worker_sha="$(sha256sum "$(worker_path /.local/opt/canterlot/current)/bin/canterlot-worker" | cut -d' ' -f1)" \
        || die "cannot read the worker executable"
    [[ ${worker_sha} == "$(file_fact "${stable}" worker_previous_sha256)" ]] \
        || die "the worker executable differs from the pinned previous release; rollback reconciliation is held"
    check_worker_pid current "$(file_fact "${stable}" worker_previous_sha256)"
    local worker_status="${TMP}/rollback-worker-status.json"
    "$(worker_path /.local/opt/canterlot/current)/bin/canterlot-worker" status --json \
        --config "$(worker_path /.config/canterlot/worker.toml)" >"${worker_status}" \
        || die "cannot read the rolled-back worker status"
    python3 -I -c '
import json, sys
status = json.load(open(sys.argv[1], encoding="utf-8"))
version = sys.argv[2]
if status.get("connected") is not True or status.get("version") != version or status.get("hub_version") != version:
    sys.exit("the worker is not connected to the previous hub version")
' "${worker_status}" "${prev}" || die "the rolled-back worker pair is not proven; rollback reconciliation is held"
    local ops_dir="${TMP}/rollback-hub-ops"
    fetch_ops "$(host_path "${HUB_OPS}")" "${ops_dir}"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" identity --dir "${ops_dir}" \
        --manifest "${TMP}/installation.toml" >/dev/null \
        || die "the operation records and installation manifest name different installations"
    local facts="${TMP}/rollback-facts.facts" proof="${TMP}/rollback-proof.json"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" rollback-evidence --dir "${ops_dir}" \
        --baseline "${SESSION}/hub-baseline.json" --state "${state_file}" \
        --target "${VER}" --previous "${prev}" --out "${proof}" >"${facts}" \
        || die "no complete RolledBack/done ctl record with exact target/previous, DB OID, dump and queue proof was found; the maintenance hold remains closed. Keep the record and dump, fix the proof, and rerun the documented reconcile-rollback command"
    local dump want_sha dump_actual
    dump="$(file_fact "${facts}" rollback_record_dump)"
    want_sha="$(file_fact "${facts}" rollback_record_dump_sha256)"
    [[ ${dump} == /* ]] || die "the rollback record names no absolute dump path; the hold remains closed"
    remote_test "${dump}" || die "the pre-update dump ${dump} is missing on the hub; the hold remains closed. Restore the exact dump and rerun reconcile-rollback"
    dump_actual="$(remote_sha "${dump}")" || die "cannot read the pre-update dump ${dump}; the hold remains closed"
    [[ ${dump_actual} == "${want_sha}" ]] \
        || die "the pre-update dump differs from the rollback proof; the hold remains closed. Preserve the dump and reconcile the evidence before rerunning reconcile-rollback"
    local sql out
    sql="select (select system_identifier::text from pg_control_system()) || '|' || (select oid::text from pg_database where datname = current_database()) || '|' || installation_id || '|' || restore_generation || '|' || owner_id from installation"
    out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T postgres psql -U postgres -d canterlot -tAc $(shq "${sql}")")" \
        || die "cannot read the live database identity for rollback reconciliation"
    out="${out//[[:space:]]/}"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" db-identity --row "${out}" \
        >"${TMP}/rollback-db.facts" || die "the live database identity is incomplete; the hold remains closed"
    local key want got
    for key in system_identifier database_oid installation_id restore_generation owner_id; do
        want="$(file_fact "${facts}" "rollback_record_${key}")"
        got="$(file_fact "${TMP}/rollback-db.facts" "db_${key}")"
        [[ -n ${want} && ${want} == "${got}" ]] \
            || die "the live database identity (${key}) differs from the rollback record; the hold remains closed"
    done
    [[ "$(file_fact "${facts}" rollback_record_original_oid)" == "$(file_fact "${stable}" ops_database_oid)" ]] \
        || die "the original database OID differs from the pinned pre-update database"
    [[ "$(file_fact "${facts}" rollback_record_system_identifier)" == "$(file_fact "${stable}" ops_system_identifier)" \
        && "$(file_fact "${facts}" rollback_record_installation_id)" == "${install}" \
        && "$(file_fact "${facts}" rollback_record_restore_generation)" == "${restore}" \
        && "$(file_fact "${facts}" rollback_record_owner_id)" == "$(file_fact "${stable}" ops_owner_id)" ]] \
        || die "the rollback record database identity differs from the pinned installation; the hold remains closed"
    # История хаба появляется до освобождения. Только завершённая строка
    # той же операции допускает повтор после изменения очереди.
    local fence="" evidence_sha
    evidence_sha="$(printf '%s\n' "$(file_fact "${facts}" rollback_record_sha256)" "$(file_sha "${window}")" | sha256sum | cut -d' ' -f1)"
    if [[ ${state_stage} != handoff_dispatched ]]; then
        sql="/* canterlot rollback fence */
select installation_id, round, operation_id, coordinator_id, coordinator_generation,
       carrier_id, restore_generation, encode(scope_digest, 'hex')
from (select * from public.maintenance_fences order by round desc limit 1) latest
where state='reconciled' and terminal_outcome='rolled_back' and handoff='unknown' and reconciled_at is not null"
        fence="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T postgres psql -U postgres -d canterlot -tAc $(shq "${sql}")")" \
            || die "cannot verify the rollback fence"
    fi
    if [[ -z ${fence} ]]; then
        local queue_sql queue_out
        queue_sql="$(python3 -I "${SCRIPT_DIR}/installer-evidence.py" queue-sql)" \
            || die "cannot build the queue boundary query"
        queue_out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T postgres psql -U postgres -d canterlot -tAc $(shq "${queue_sql}")")" \
            || die "cannot read the restored live queue boundary; the hold remains closed"
        printf '%s\n' "${queue_out}" >"${TMP}/queue-boundary.txt"
        python3 -I "${SCRIPT_DIR}/installer-evidence.py" queue-boundary \
            --file "${TMP}/queue-boundary.txt" --proof "${proof}" >"${TMP}/queue-boundary.facts" \
            || die "the restored live queue differs from the recorded proof; the hold remains closed. Reconcile by keys without copying payloads, do not rerun the update or copy the dump"
    fi
    local record_id record_target record_previous record_result record_phase database_oid out_file rc=0 code
    record_id="$(file_fact "${facts}" rollback_record_id)"
    record_target="$(file_fact "${facts}" rollback_record_target)"
    record_previous="$(file_fact "${facts}" rollback_record_previous)"
    record_result="$(file_fact "${facts}" rollback_record_result)"
    record_phase="$(file_fact "${facts}" rollback_record_phase)"
    database_oid="$(file_fact "${facts}" rollback_record_database_oid)"
    out_file="${TMP}/maintenance-reconcile-rollback.out"
    maintenance_run "${out_file}" reconcile "${maint}" --outcome rolled_back \
        --rollback-evidence-sha256 "${evidence_sha}" --rollback-terminal-fence "${fence}" \
        --rollback-record-id "${record_id}" --rollback-record-target "${record_target}" \
        --rollback-record-previous "${record_previous}" --rollback-record-result "${record_result}" \
        --rollback-record-phase "${record_phase}" --rollback-database-oid "${database_oid}" || rc=$?
    if ((rc == 0)); then
        grep -qx 'outcome=reconciled' "${out_file}" \
            || die "the rollback reconciliation returned no confirmed reconciled outcome"
        grep -qx 'update_outcome=rolled_back' "${out_file}" \
            || die "the rollback reconciliation returned another outcome"
        grep -qx 'released=yes' "${out_file}" \
            || die "the rollback reconciliation returned without a confirmed release"
        printf 'reconciled=rolled_back\nreleased=yes\n'
        return 0
    fi
    code="$(sed -n 's/^code=//p' "${out_file}" | head -1)"
    log "the rollback reconciliation is not confirmed${code:+ (${code})}; the hold remains closed. Check the ctl record, dump, live database OID, queue proof and installed pair, then rerun scripts/deploy/installer.sh reconcile-rollback with the same session"
    printf 'reconciled=no\nreleased=no\n'
    if ((rc == 1)); then
        return 1
    fi
    return 3
}

cmd_hub_verify() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    session_load
    payload_verify_pinned || exit 2
    verify_hub_live ""
}

cmd_worker_verify() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    session_load
    payload_verify_pinned || exit 2
    verify_worker_live ""
}

# --- повторная проверка перед публикацией ----------------------------------------------

cmd_live() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    session_load
    payload_verify_pinned || exit 2
    # Полная read-only проверка: payload, записи, живая база, монтирование, probe,
    # порты, публичная и контейнерная PWA, старые чанки, сокет, worker и его PID.
    ( verify_hub_live "${HUB_RECORD}" ) || exit 2
    ( verify_worker_live "${WORKER_RECORD}" ) || exit 2
    maintenance_verifies_reconciled_live
    printf 'live=ok\n'
}

usage() {
    sed -n '2,28p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' >&2
    exit 2
}

command_name="${1:-}"
shift || true
while (($#)); do
    case "$1" in
        --dist) DIST="${2:?}"; shift 2 ;;
        --version) VER="${2:?}"; shift 2 ;;
        --sha12) SHA12="${2:?}"; shift 2 ;;
        --session) SESSION="${2:?}"; shift 2 ;;
        --origin) ORIGIN="${2:?}"; shift 2 ;;
        --compat-sha256) COMPAT_SHA256="${2:?}"; shift 2 ;;
        --stable-sha256) STABLE_SHA256="${2:?}"; shift 2 ;;
        --window-sha256) [[ $command_name == hub ]] || usage; WINDOW_SHA256="${2:?}"; require_sha256 WINDOW_SHA256 "$1"; shift 2 ;;
        --with-backup) [[ $command_name == window ]] || usage; WITH_BACKUP=yes; shift ;;
        --previous-window) [[ $command_name == window ]] || usage; PREVIOUS_WINDOW="${2:?}"; shift 2 ;;
        --maintenance-dir) [[ $command_name == window || $command_name == hub || $command_name == reconcile || $command_name == reconcile-rollback || $command_name == live || $command_name == verify ]] || usage; MAINTENANCE_DIR="${2:?}"; shift 2 ;;
        --hub-record) HUB_RECORD="${2:-}"; shift 2 ;;
        --worker-record) WORKER_RECORD="${2:-}"; shift 2 ;;
        *) usage ;;
    esac
done
ORIGIN="${ORIGIN%/}"
DIST="${DIST%/}"
if [[ -n ${DIST} && ${DIST} != /* ]]; then
    DIST="$(cd "${DIST}" && pwd)" || die "--dist is not an accessible directory"
fi
HUB_RECORD="${HUB_RECORD:-}"
WORKER_RECORD="${WORKER_RECORD:-}"

case "${command_name}" in
    detect) cmd_detect ;;
    pin) require_version; need_value DIST "--dist"; need_value SESSION "--session"; mkdir -p "${SESSION}"; chmod 700 "${SESSION}"; payload_pin ;;
    verify) require_version; need_value DIST "--dist"; need_value SESSION "--session"; payload_verify ;;
    identity) cmd_identity ;;
    preflight) cmd_preflight ;;
    stage) require_version; need_value DIST "--dist"; need_value SESSION "--session"; cmd_stage ;;
    compat-build) cmd_compat_build ;;
    stable) cmd_stable ;;
    stable-payload) cmd_stable_payload ;;
    window) cmd_window ;;
    hub) cmd_hub ;;
    hub-verify) cmd_hub_verify ;;
    worker) cmd_worker ;;
    worker-verify) cmd_worker_verify ;;
    reconcile) cmd_reconcile ;;
    reconcile-rollback) cmd_reconcile_rollback ;;
    live) cmd_live ;;
    *) usage ;;
esac
