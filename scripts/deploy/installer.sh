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
# shellcheck disable=SC1091 # путь к deploy.conf задаётся рабочей копией
source "${SCRIPT_DIR}/deploy.conf"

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
MAX_AGE="${INSTALLER_SNAPSHOT_MAX_AGE_H:-24}"
GRPC_PORT="${INSTALLER_GRPC_PORT:-7443}"
UPDATE_TIMEOUT="${INSTALLER_UPDATE_TIMEOUT:-1800}"
HUB_WAIT="${INSTALLER_HUB_WAIT:-180}"
MIN_FREE_MB="${INSTALLER_MIN_FREE_MB:-2048}"

need_value() { [[ -n ${!1:-} ]] || die "$2"; }
require_version() {
    [[ ${VER} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--version must be X.Y.Z"
    [[ ${SHA12} =~ ^[0-9a-f]{12}$ ]] || die "--sha12 must be 12 hex characters"
}
version_key() {
    local major minor patch
    IFS=. read -r major minor patch <<<"$1"
    printf '%010d%010d%010d' "$major" "$minor" "$patch"
}

cmd_detect() {
    local target out
    target="$(host_path /etc/canterlot/install.toml)"
    out="$(remote "if [ -e $(shq "${target}") ] || [ -L $(shq "${target}") ]; then echo installer; else echo native; fi")" \
        || { printf 'error: cannot determine the deployment backend on %s\n' "${HUB_SSH}" >&2; exit 3; }
    case "${out}" in
        installer | native) ;;
        *) printf 'error: cannot determine the deployment backend on %s: %s\n' "${HUB_SSH}" "${out}" >&2; exit 3 ;;
    esac
    printf 'backend=%s\ninstall_toml=%s\n' "${out}" "${target}"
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

fetch_ops() {
    local dir="$1" into="$2"
    mkdir -p "${into}"
    remote_pipe "tar -C $(shq "${dir}") -cf - ." | tar -x -C "${into}" -f - \
        || die "cannot read the operation records in ${dir}"
    # tar мог оставить только каталоги; записи должны быть настоящими JSON.
    if ! compgen -G "${into}/*.json" >/dev/null; then
        die "no operation records in ${dir}"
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
    local grpc
    grpc="$(fact_get grpc_endpoint)"
    [[ ${grpc##*:} == "${GRPC_PORT}" ]] \
        || die "grpc_endpoint ${grpc} does not use the expected port ${GRPC_PORT}"
    fetch_manifest
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" manifest --file "${TMP}/installation.toml" \
        >"${TMP}/manifest.facts"
    fetch_ops "$(host_path "${HUB_OPS}")" "${TMP}/hub-ops"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/hub-ops" \
        --role hub --out "${SESSION}/hub-baseline.json" >"${TMP}/hub-baseline.facts"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" identity --dir "${TMP}/hub-ops" \
        --manifest "${TMP}/installation.toml" >"${TMP}/identity.facts"
}

worker_baseline() {
    local status="${TMP}/worker-status.json" current config
    [[ -n ${WORKER_HOME} ]] || die "INSTALLER_WORKER_HOME is empty"
    [[ ${EUID} -ne 0 ]] || die "the worker update runs as the ordinary worker user, not root"
    current="$(worker_path /.local/opt/canterlot/current)"
    config="$(worker_path /.config/canterlot/worker.toml)"
    [[ -e ${current} || -L ${current} ]] || die "no worker current at ${current}"
    [[ -f ${config} ]] || die "no worker config at ${config}"
    "${current}/bin/canterlot-worker" status --json --config "${config}" >"${status}" \
        || die "cannot read the worker status"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" status --file "${status}" \
        --version "$1" --hub-version "$2" >"${TMP}/worker-status.facts" || exit 2
    "${current}/bin/canterlot-worker" capabilities >"${TMP}/worker-capabilities" 2>&1 \
        || die "the worker does not report its capabilities"
    mkdir -p "${TMP}/worker-ops"
    if [[ -d "$(worker_path /.local/state/canterlot-ctl/ops)" ]]; then
        cp -a "$(worker_path /.local/state/canterlot-ctl/ops)/." "${TMP}/worker-ops/" 2>/dev/null || true
    fi
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/worker-ops" \
        --role worker --prefix worker_ops_ --out "${SESSION}/worker-baseline.json" >"${TMP}/worker-baseline.facts"
}

# Живые исполнения и оболочки задач: скан /proc по exe и argv, без pgrep -f
# (он ловит сам себя). Наследники job-shim тоже считаются занятостью.
# Скан /proc живёт в lib.sh (правило guardrails): здесь только вызов в подоболочке,
# чтобы set -e и ловушки библиотеки не попали в драйвер.
worker_activity() {
    bash -c 'source "$1/lib.sh"; worker_activity_under "$2"' _ "${SCRIPT_DIR}" "${WORKER_HOME}"
}

reject_activity() {
    local found
    if found="$(worker_activity)"; then
        die "active work on the worker: ${found}; finish or stop it first"
    fi
}

check_snapshot() {
    local out
    out="$(ssh -n -o BatchMode=yes -o ConnectTimeout=10 "${PROXMOX_SSH}" \
        "pvesh get /nodes/${PROXMOX_NODE}/storage/${PBS_STORAGE}/content --output-format json" </dev/null)" \
        || die "cannot read the PBS storage ${PBS_STORAGE} on ${PROXMOX_SSH}"
    printf '%s' "${out}" | python3 -I -c '
import json, sys, time
max_age = int(sys.argv[1]) * 3600
vmid = int(sys.argv[2])
try:
    rows = json.load(sys.stdin)
except Exception as err:
    sys.exit(f"PBS content is not JSON: {err}")
now = time.time()
fresh = []
for row in rows:
    if row.get("vmid") != vmid and str(row.get("vmid")) != str(vmid):
        continue
    if row.get("content") not in (None, "backup"):
        continue
    try:
        age = now - float(row.get("ctime"))
    except (TypeError, ValueError):
        continue
    state = ((row.get("verification") or {}).get("state") or "").lower()
    if age < 0 or age > max_age:
        continue
    if state != "ok":
        continue
    fresh.append(row)
if not fresh:
    sys.exit(f"no fresh verified PBS snapshot of CT {vmid} within {sys.argv[1]} h")
fresh.sort(key=lambda row: row.get("ctime") or 0, reverse=True)
print("snapshot=" + str(fresh[0].get("volid") or fresh[0].get("ctime")))
' "${MAX_AGE}" "${HUB_CTID}" >"${TMP}/snapshot.facts" 2>&1 || {
        local reason
        reason="$(cat "${TMP}/snapshot.facts" 2>/dev/null)"
        die "${reason:-the PBS snapshot check failed}"
    }
}

check_disk() {
    local out
    out="$(remote "df -Pk $(shq "$(host_path /var/lib/canterlot/backups)") $(shq "$(host_path /var/lib/canterlot/postgres)") | awk 'NR > 1 {print \$4}'")" \
        || die "cannot read free space on the hub"
    while read -r kb; do
        [[ ${kb} =~ ^[0-9]+$ ]] || continue
        ((kb / 1024 >= MIN_FREE_MB)) || die "only $((kb / 1024)) MB free on the hub (need ${MIN_FREE_MB})"
    done <<<"${out}"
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

check_hub_versions() {
    local current link
    link="$(host_path /opt/canterlot/hub/current)"
    current="$(remote "readlink $(shq "${link}")")" || die "cannot read ${link}"
    HUB_PREVIOUS="${current##*/}"
    [[ ${HUB_PREVIOUS} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "hub current ${current:-missing} names no version"
    remote_test "$(host_path "/opt/canterlot/hub/releases/${HUB_PREVIOUS}/bin/canterlot-hub")" \
        || die "the live hub release ${HUB_PREVIOUS} has no executable"
    HUB_PREVIOUS_SHA="$(remote_sha "$(host_path "/opt/canterlot/hub/releases/${HUB_PREVIOUS}/bin/canterlot-hub")")" \
        || die "cannot read the live hub executable"
    local web
    web="$(remote "readlink $(shq "$(host_path /opt/canterlot/web/build)")")" || die "cannot read the web build link"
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

cmd_stage() {
    local stage target tmp
    local -a names=()
    payload_verify >/dev/null || exit 2
    stage="$(stage_path)"
    mapfile -t names < <(stage_files)
    if remote_test "${stage}"; then
        verify_remote_tree "${stage}" "${names[@]}"
        log "the exact payload is already staged at ${stage}"
        printf 'stage_dir=%s\nstaged=yes\n' "${stage}"
        return 0
    fi
    target="$(host_path "/var/lib/canterlot/staging")"
    remote "mkdir -p $(shq "${target}") && chmod 700 $(shq "${target}")" \
        || die "cannot create the staging directory ${target}"
    tmp="${stage}.tmp.$$"
    remote "mkdir $(shq "${tmp}") && chmod 700 $(shq "${tmp}")" || die "cannot create ${tmp}"
    tar -C "${DIST}/publish" -cf - -- "${names[@]}" | remote_pipe "tar -C $(shq "${tmp}") -xf -" \
        || die "the payload transfer to ${tmp} failed"
    verify_remote_tree "${tmp}" "${names[@]}"
    if remote_test "${stage}"; then
        remote "rm -rf $(shq "${tmp}")" || true
        die "the staging path ${stage} appeared while transferring; nothing is overwritten"
    fi
    remote "mv $(shq "${tmp}") $(shq "${stage}")" || die "cannot publish the staged payload"
    verify_remote_tree "${stage}" "${names[@]}"
    log "staged $((${#names[@]})) files at ${stage}"
    printf 'stage_dir=%s\nstaged=yes\n' "${stage}"
}

# --- хаб -------------------------------------------------------------------------------

recheck_hub() {
    check_hub_root
    session_load
    fetch_install_toml
    install_facts >"${TMP}/install.facts" || exit 2
    check_cli
    check_hub_versions
    [[ ${HUB_PREVIOUS} == "$(session_fact hub_previous)" ]] \
        || die "the live hub moved from $(session_fact hub_previous) to ${HUB_PREVIOUS} since the preflight"
    destinations
    check_snapshot
    check_disk
    fetch_manifest
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" manifest --file "${TMP}/installation.toml" \
        >"${TMP}/manifest.facts"
    fetch_ops "$(host_path "${HUB_OPS}")" "${TMP}/hub-ops-now"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/hub-ops-now" \
        --role hub --out "${TMP}/hub-baseline-now.json" >/dev/null
    local want have
    want="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "${SESSION}/hub-baseline.json")"
    have="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "${TMP}/hub-baseline-now.json")"
    [[ ${want} == "${have}" ]] \
        || die "the hub operation records changed since the preflight: another operation is in progress"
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
    local expected_record="$1" stage record_id current web version_out
    local -a names=()
    mapfile -t names < <(stage_files)
    stage="$(stage_path)"
    verify_remote_tree "${stage}" "${names[@]}"
    fetch_ops "$(host_path "${HUB_OPS}")" "${TMP}/hub-ops-after"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-after --dir "${TMP}/hub-ops-after" \
        --baseline "${SESSION}/hub-baseline.json" --target "${VER}" --role hub \
        --previous "${HUB_PREVIOUS}" ${expected_record:+--expect-id "${expected_record}"} \
        >"${TMP}/hub-record.facts" || return 1
    record_id="$(sed -n 's/^record_id=//p' "${TMP}/hub-record.facts" | head -1)"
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
    version_out="$(remote "docker compose -f $(shq "$(host_path "${HUB_COMPOSE}")") exec -T hub sha256sum /opt/canterlot/hub/current/bin/canterlot-hub")" \
        || die "cannot hash the hub executable inside the container"
    [[ ${version_out%% *} == "$(sed -n 's/^hub_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the executable inside the hub container differs from the installed one"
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
    remote_test "$(host_path "/opt/canterlot/web/releases/${WEB_PREVIOUS}")" \
        || die "the previous PWA tree releases/${WEB_PREVIOUS} is gone before the old chunks are checked"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" old-chunks \
        --current "$(host_path "/opt/canterlot/web/releases/${VER}")" \
        --previous "$(host_path "/opt/canterlot/web/releases/${WEB_PREVIOUS}")" >"${TMP}/chunks.facts" \
        || return 1
    local socket
    socket="$(fact_get speech_socket)"
    if [[ -n ${socket} ]]; then
        remote "test -S $(shq "$(host_path "${socket}")")" \
            || die "the configured speech socket ${socket} is not a socket"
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
    check_hub_versions
    destinations
    check_snapshot
    check_disk
    worker_baseline "${HUB_PREVIOUS}" "${HUB_PREVIOUS}"
    check_worker_versions
    reject_activity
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
        cat "${TMP}/snapshot.facts"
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

cmd_hub() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    payload_verify >"${TMP}/payload.facts" || exit 2
    recheck_hub
    printf 'dispatched=yes\n'
    local rc=0 verify_rc=0
    set +e
    remote "env -u CANTERLOT_CTL_WORKER_ONLY -u CANTERLOT_CTL_IN_UNIT -u CANTERLOT_REEXEC \
        timeout ${UPDATE_TIMEOUT} $(shq "${CTL_TARGET}") update --version $(shq "${VER}") --from-dir $(shq "$(stage_path)")"
    rc=$?
    set -e
    log "hub update exited ${rc}"
    printf 'hub_exit=%s\n' "${rc}"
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
        --previous "${HUB_PREVIOUS}" >"${TMP}/hub-failed.facts" 2>/dev/null; then
        log "the hub recorded Done but the command exited ${rc}: the outcome is ambiguous"
        return 3
    fi
    local result
    result="$(sed -n 's/^record_result=//p' "${TMP}/hub-failed.facts" 2>/dev/null || true)"
    if [[ ${result} == "NeedsOwner" || ${result} == "RolledBack" || ${result} == "FailedBeforeChange" || ${result} == "Aborted" ]]; then
        return 1
    fi
    return 3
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
    status="${TMP}/worker-status-after.json"
    current="$(worker_path /.local/opt/canterlot/current)"
    [[ "$(readlink "${current}")" == "releases/${VER}" ]] \
        || die "worker current is $(readlink "${current}"), not releases/${VER}"
    version="$(sha256sum "${current}/bin/canterlot-worker" | cut -d' ' -f1)"
    [[ ${version} == "$(sed -n 's/^worker_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the installed worker executable differs from the pinned archive"
    config="$(worker_path /.config/canterlot/worker.toml)"
    "${current}/bin/canterlot-worker" status --json --config "${config}" >"${status}" || die "cannot read the worker status"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" status --file "${status}" \
        --version "${VER}" --hub-version "${VER}" >/dev/null || return 1
    mkdir -p "${TMP}/worker-ops-after"
    cp -a "$(worker_path /.local/state/canterlot-ctl/ops)/." "${TMP}/worker-ops-after/" 2>/dev/null || true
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
    payload_verify >"${TMP}/payload.facts" || exit 2
    check_snapshot
    reject_activity
    local current config rc=0 verify_rc=0
    current="$(worker_path /.local/opt/canterlot/current)"
    config="$(worker_path /.config/canterlot/worker.toml)"
    [[ "$(readlink "${current}")" == "${WORKER_PREVIOUS_LINK}" ]] \
        || die "the worker current moved from ${WORKER_PREVIOUS_LINK} since the preflight"
    [[ "$(sha256sum "${current}/bin/canterlot-worker" | cut -d' ' -f1)" == "${WORKER_PREVIOUS_SHA}" ]] \
        || die "the worker executable changed since the preflight"
    mkdir -p "${TMP}/worker-ops-now"
    cp -a "$(worker_path /.local/state/canterlot-ctl/ops)/." "${TMP}/worker-ops-now/" 2>/dev/null || true
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-baseline --dir "${TMP}/worker-ops-now" \
        --role worker --prefix worker_ops_ --out "${TMP}/worker-baseline-now.json" >/dev/null
    local want_worker have_worker
    want_worker="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "${SESSION}/worker-baseline.json")"
    have_worker="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "${TMP}/worker-baseline-now.json")"
    [[ ${want_worker} == "${have_worker}" ]] \
        || die "the worker operation records changed since the preflight: another operation is in progress"
    worker_destinations
    wait_for_hub
    local ctl
    ctl="$(install_target_cli)"
    printf 'dispatched=yes\n'
    set +e
    env -u CANTERLOT_CTL_WORKER_ONLY -u CANTERLOT_CTL_IN_UNIT -u CANTERLOT_REEXEC \
        HOME="${WORKER_HOME}" "${ctl}" update --version "${VER}" --from-dir "${DIST}/publish"
    rc=$?
    set -e
    log "worker update exited ${rc}"
    printf 'worker_exit=%s\n' "${rc}"
    if ((rc == 0)); then
        ( verify_worker_live "" ) || verify_rc=$?
        if ((verify_rc == 0)); then
            return 0
        fi
        log "the worker command exited 0 but the operation evidence is not clean"
        return 3
    fi
    mkdir -p "${TMP}/worker-ops-failed"
    cp -a "$(worker_path /.local/state/canterlot-ctl/ops)/." "${TMP}/worker-ops-failed/" 2>/dev/null || true
    if python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-after --dir "${TMP}/worker-ops-failed" \
        --baseline "${SESSION}/worker-baseline.json" --target "${VER}" --role worker \
        >"${TMP}/worker-failed.facts" 2>/dev/null; then
        log "the worker recorded Done but the command exited ${rc}: the outcome is ambiguous"
        return 3
    fi
    local result
    result="$(sed -n 's/^record_result=//p' "${TMP}/worker-failed.facts" 2>/dev/null || true)"
    if [[ ${result} == "NeedsOwner" || ${result} == "RolledBack" || ${result} == "FailedBeforeChange" || ${result} == "Aborted" ]]; then
        return 1
    fi
    return 3
}

cmd_hub_verify() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    session_load
    payload_verify >"${TMP}/payload.facts" || exit 2
    verify_hub_live ""
}

cmd_worker_verify() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    session_load
    payload_verify >"${TMP}/payload.facts" || exit 2
    verify_worker_live ""
}

# --- повторная проверка перед публикацией ----------------------------------------------

cmd_live() {
    require_version
    need_value DIST "--dist"
    need_value SESSION "--session"
    session_load
    local current status
    payload_verify >"${TMP}/payload.facts" || exit 2
    fetch_ops "$(host_path "${HUB_OPS}")" "${TMP}/hub-ops-live"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-after --dir "${TMP}/hub-ops-live" \
        --baseline "${SESSION}/hub-baseline.json" --target "${VER}" --role hub \
        --previous "${HUB_PREVIOUS}" --expect-id "${HUB_RECORD}" >/dev/null || exit 2
    current="$(remote "readlink $(shq "$(host_path /opt/canterlot/hub/current)")")" || exit 2
    [[ ${current} == "releases/${VER}" ]] || die "hub current moved away from ${VER}"
    current="$(remote_sha "$(host_path "/opt/canterlot/hub/current/bin/canterlot-hub")")" || exit 2
    [[ ${current} == "$(sed -n 's/^hub_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the installed hub executable changed after the update"
    local ctl_target ctl_sha
    ctl_target="$(remote_readlink "$(host_path "${INSTALLER_CTL_PATH}")")" || exit 2
    [[ ${ctl_target} == *"/ctl/${VER}/"* ]] || die "the installed CLI moved away from the target ${VER}"
    ctl_sha="$(remote_sha "${ctl_target}")" || exit 2
    [[ ${ctl_sha} == "$(sed -n 's/^ctl_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the installed CLI changed after the update"
    current="$(worker_path /.local/opt/canterlot/current)"
    [[ "$(readlink "${current}")" == "releases/${VER}" ]] || die "worker current moved away from ${VER}"
    current="$(sha256sum "${current}/bin/canterlot-worker" | cut -d' ' -f1)"
    [[ ${current} == "$(sed -n 's/^worker_bin_sha256=//p' "${TMP}/payload.facts")" ]] \
        || die "the installed worker executable changed after the update"
    local live_worker
    live_worker="$(worker_path /.local/opt/canterlot/current)"
    "${live_worker}/bin/canterlot-worker" status --json \
        --config "$(worker_path /.config/canterlot/worker.toml)" >"${TMP}/worker-live.json" \
        || die "cannot read the worker status"
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" status --file "${TMP}/worker-live.json" \
        --version "${VER}" --hub-version "${VER}" >/dev/null || exit 2
    mkdir -p "${TMP}/worker-ops-live"
    cp -a "$(worker_path /.local/state/canterlot-ctl/ops)/." "${TMP}/worker-ops-live/" 2>/dev/null || true
    python3 -I "${SCRIPT_DIR}/installer-evidence.py" ops-after \
        --dir "${TMP}/worker-ops-live" --baseline "${SESSION}/worker-baseline.json" \
        --target "${VER}" --role worker --expect-id "${WORKER_RECORD}" >/dev/null \
        || die "the worker operation disappeared before publication"
    printf 'live=ok\n'
}

usage() {
    sed -n '2,20p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' >&2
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
    hub) cmd_hub ;;
    hub-verify) cmd_hub_verify ;;
    worker) cmd_worker ;;
    worker-verify) cmd_worker_verify ;;
    live) cmd_live ;;
    *) usage ;;
esac
