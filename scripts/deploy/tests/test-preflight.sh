#!/usr/bin/env bash
# shellcheck disable=SC2015 # assert pattern: both branches always exit 0
# Тесты preflight.sh в hermetic-окружении: снапшот, сверки, ownership, pipe-конфиги.
set -euo pipefail
HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source-path=SCRIPTDIR
# shellcheck source=lib-harness.sh
source "${HARNESS_DIR}/lib-harness.sh"

cargo() { echo "cargo $*" >>"${FAKE_ROOT}/state/calls.log"; return 0; }
export -f cargo
sleep() { case "${1:-}" in 1|60) command sleep 0.1;; *) command sleep "$@";; esac; }
export -f sleep

SHA_PREV="bbbbbbbbbbbb"
EXEC1=""
EXEC2=""

# Минимальный валидный ownership snapshot: EXEC1 неосвобождён, мёртвая спека освобождена.
write_ownership() {
    mkdir -p "${WORKER_DATA}/ownership"
    python3 - "${WORKER_DATA}/ownership/snapshot.toml" "${EXEC1}" <<'EOF'
import sys
path, live = sys.argv[1], sys.argv[2]
def varint(n):
    out = b""
    while True:
        b = n & 0x7F; n >>= 7
        out += bytes([b | (0x80 if n else 0)])
        if not n: return out
def rec(exec_id, phase):
    b = varint(1 << 3 | 2) + varint(len(exec_id)) + exec_id.encode() + varint(14 << 3 | 0) + varint(phase)
    return "[" + ", ".join(str(x) for x in b) + "]"
dead = "deadbeef-dead-4ead-beef-deadbeefdead"
open(path, "w").write("seq = 0\nrecords = [%s, %s]\n" % (rec(live, 0), rec(dead, 3)))
EOF
}

setup_live() {
    setup_case "preflight-$1"
    EXEC1="$(new_exec_id)"
    EXEC2="$(new_exec_id)"
    export EXEC1 EXEC2
    write_configs
    deploy_release hub "${SHA_PREV}"
    deploy_release web "${SHA_PREV}"
    deploy_release worker "${SHA_PREV}"
    printf 'MIGR_MAX=40\nFAILED=0\npayload\n' >"${FAKE_ROOT}/state/db.txt"
    printf '%s\n%s\n' "${EXEC1}" "${EXEC2}" >"${FAKE_ROOT}/state/live-ids"
    printf 'aaaaaaaa-0000-4000-8000-000000000001\n' >"${FAKE_ROOT}/state/live-convs"
    FAKE_ROOT_BIN="${FAKE_ROOT}/fake-bin" PATH="${FAKE_ROOT}/fake-bin:${PATH}" \
        FAKE_HOST=local "${FAKE_ROOT}/fake-bin/systemctl" start canterlot-worker >/dev/null
    FAKE_ROOT_BIN="${FAKE_ROOT}/fake-bin" PATH="${FAKE_ROOT}/fake-bin:${PATH}" \
        FAKE_HOST=fakehub "${FAKE_ROOT}/fake-bin/systemctl" start canterlot-hub >/dev/null
    # Крючок теста: процессы-приманки должны появиться ДО настоящих сессий.
    if declare -F pre_spawn_hook >/dev/null; then pre_spawn_hook; fi
    spawn_session "${EXEC1}" "${SHA_PREV}" 100
    spawn_session "${EXEC2}" "${SHA_PREV}" 200
    mkdir -p "${WORKER_DATA}/cj"
    python3 -c "import struct,sys; sys.stdout.buffer.write(struct.pack('<Q', 50) + b'\0'*4)" \
        >"${WORKER_DATA}/cj/ack"
    write_ownership
    printf '{"version":"%s"}' "${SHA_PREV}" >"${FAKE_ROOT}/container/version.json"
    printf 'CSP-BODY' >"${FAKE_ROOT}/container/csp"
    printf 'CANTERLOT_CSP="CSP-BODY"\n' >"${WEB_ENV}"
}

# 1. happy path: снапшот пишется, сверки проходят, конфиги через pipe читаются.
case_begin "preflight happy"
setup_live happy
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" --state "${FAKE_ROOT}/snap.state" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_ok "exit 0"
else
    case_fail "exit nonzero"; tail -5 "${FAKE_ROOT}/out.log"
fi
assert_contains "${FAKE_ROOT}/out.log" "MATCH 1dbdd180ffce.toml" "spec fixtures matched"
assert_contains "${FAKE_ROOT}/out.log" "config OK against WorkerConfig" "worker config parsed"
assert_contains "${FAKE_ROOT}/out.log" "config OK against HubConfig" "hub config via pipe parsed"
assert_contains "${FAKE_ROOT}/out.log" "ownership OK: 1 unreleased" "ownership decoded, 1 unreleased"
[ -f "${FAKE_ROOT}/snap.state" ] && [ -f "${FAKE_ROOT}/snap.state.procids" ] \
    && case_ok "snapshot files written" || case_fail "snapshot files missing"
# shellcheck disable=SC2015
[ -f "${FAKE_ROOT}/snap.state" ] && grep -q "sup=" "${FAKE_ROOT}/snap.state" \
    && case_ok "snapshot has sup lines" || case_fail "snapshot lacks sup lines"
[ ! -f "/tmp/hub.toml.${SHA_PREV}.preflight" ] && case_ok "no hub.toml temp file" \
    || case_fail "hub.toml temp file leaked"
teardown_case
case_end

# Источник «цели новее репозитория»: те же крейты, но OpenCodeConfig знает provider_models
# (как с 1.4.0). Копируется только config.rs воркера, остальное — ссылки.
make_newer_source() {
    local root="$1" crate
    mkdir -p "${root}/crates/canterlot-worker/src"
    for crate in "${REPO_ROOT}"/crates/*; do
        [ "${crate##*/}" = "canterlot-worker" ] || ln -s "${crate}" "${root}/crates/${crate##*/}"
    done
    ln -s "${REPO_ROOT}/crates/canterlot-worker/tests" "${root}/crates/canterlot-worker/tests"
    for entry in "${REPO_ROOT}"/crates/canterlot-worker/src/*; do
        [ "${entry##*/}" = "config.rs" ] || ln -s "${entry}" "${root}/crates/canterlot-worker/src/${entry##*/}"
    done
    # Текущий исходник уже знает provider_models (1.4.0+); копируем как есть.
    cp "${REPO_ROOT}/crates/canterlot-worker/src/config.rs" "${root}/crates/canterlot-worker/src/config.rs"
    grep -q 'pub provider_models' "${root}/crates/canterlot-worker/src/config.rs"
}

# Источник «старее живой спеки»: тот же config.rs без поля provider_models.
make_older_source() {
    local root="$1" crate
    mkdir -p "${root}/crates/canterlot-worker/src"
    for crate in "${REPO_ROOT}"/crates/*; do
        [ "${crate##*/}" = "canterlot-worker" ] || ln -s "${crate}" "${root}/crates/${crate##*/}"
    done
    ln -s "${REPO_ROOT}/crates/canterlot-worker/tests" "${root}/crates/canterlot-worker/tests"
    for entry in "${REPO_ROOT}"/crates/canterlot-worker/src/*; do
        [ "${entry##*/}" = "config.rs" ] || ln -s "${entry}" "${root}/crates/canterlot-worker/src/${entry##*/}"
    done
    sed '/^    pub provider_models: /d' "${REPO_ROOT}/crates/canterlot-worker/src/config.rs" \
        >"${root}/crates/canterlot-worker/src/config.rs"
    ! grep -q 'pub provider_models:' "${root}/crates/canterlot-worker/src/config.rs"
}

# 1b. необязательный ключ, известный цели (opencode.provider_models, 1.4.0), форму не ломает.
case_begin "preflight spec with an optional key known to the target"
setup_live optkey
printf '\n[opencode.provider_models]\nopencode = ["m1"]\n' >>"${WORKER_DATA}/executions/${EXEC1}/spec.toml"
make_newer_source "${FAKE_ROOT}/newsrc" || case_fail "newer source not built"
make_older_source "${FAKE_ROOT}/oldsrc" || case_fail "older source not built"
# Источник без ключа (старее живой спеки) обязан отказать: допустимость выводится из кода цели.
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${FAKE_ROOT}/oldsrc" >"${FAKE_ROOT}/old.log" 2>&1; then
    case_fail "exit 0 although the target does not know the key"
else
    case_ok "target without the key refuses the spec"
fi
assert_contains "${FAKE_ROOT}/old.log" "unknown key 'opencode.provider_models'" "refusal names the key"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${FAKE_ROOT}/newsrc" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_ok "exit 0"
else
    case_fail "exit nonzero"; tail -5 "${FAKE_ROOT}/out.log"
fi
assert_contains "${FAKE_ROOT}/out.log" "optional in target: opencode.provider_models" "optional key accepted and named"
assert_not_contains "${FAKE_ROOT}/out.log" "m1" "map values are never printed"
teardown_case
case_end

# 1c. ключ, неизвестный цели, по-прежнему провал, и значение не печатается.
case_begin "preflight spec with a key the target does not know"
setup_live badkey
{ printf 'retired_key_zz = "SECRET-VALUE-1"\n'; cat "${WORKER_DATA}/executions/${EXEC1}/spec.toml"; } >"${FAKE_ROOT}/spec.new"
cp "${FAKE_ROOT}/spec.new" "${WORKER_DATA}/executions/${EXEC1}/spec.toml"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_fail "exit 0 with an unknown spec key"
else
    case_ok "exit nonzero"
fi
assert_contains "${FAKE_ROOT}/out.log" "matches no known fixture shape" "unknown key reported"
assert_contains "${FAKE_ROOT}/out.log" "retired_key_zz" "key name reported"
assert_not_contains "${FAKE_ROOT}/out.log" "SECRET-VALUE-1" "value not printed"
teardown_case
case_end

# 1d. ключ без Option, но с #[serde(default)] у поля (agent_nice с 1.39.0), форму не ломает.
case_begin "preflight spec with a field-level serde default key"
setup_live fielddefault
{ printf 'agent_nice = 10\n'; cat "${WORKER_DATA}/executions/${EXEC1}/spec.toml"; } >"${FAKE_ROOT}/spec.new"
cp "${FAKE_ROOT}/spec.new" "${WORKER_DATA}/executions/${EXEC1}/spec.toml"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_ok "exit 0"
else
    case_fail "exit nonzero"; tail -5 "${FAKE_ROOT}/out.log"
fi
assert_contains "${FAKE_ROOT}/out.log" "optional in target: agent_nice" "field default accepted and named"
teardown_case
case_end

# 2. супервизор без строки хаба: жёсткая ошибка.
case_begin "supervisor without hub row"
setup_live norow
printf '%s\n' "${EXEC1}" >"${FAKE_ROOT}/state/live-ids"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_fail "exit 0 despite orphan supervisor"
else
    case_ok "exit nonzero"
fi
assert_contains "${FAKE_ROOT}/out.log" "no live hub row" "orphan supervisor reported"
teardown_case
case_end

# 2a. супервизор делегата, чья строка хаба ещё starting (провал прогона 1.24.0).
# Третья сессия EXEC3 живёт в /proc, её строка задаётся state/exec-states.
setup_transient() {
    setup_live "$1"
    EXEC3="$(new_exec_id)"
    spawn_session "${EXEC3}" "${SHA_PREV}" 300
}
run_preflight_transient() {
    if DEPLOY_FAIL_LOG="${FAKE_ROOT}/codes" bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" --state "${FAKE_ROOT}/snap.state" \
            >"${FAKE_ROOT}/out.log" 2>&1; then
        PF_RC=0
    else
        PF_RC=$?
    fi
    PF_CODES="$(sort -u "${FAKE_ROOT}/codes" 2>/dev/null || true)"
}

case_begin "supervisor with a starting row that becomes running"
setup_transient startrun
printf '%s starting 3 running\n' "${EXEC3}" >"${FAKE_ROOT}/state/exec-states"
run_preflight_transient
assert_eq "${PF_RC}" "0" "exit 0 once the row reached running"
assert_contains "${FAKE_ROOT}/out.log" "waiting up to 2 s for transitional supervisor rows: ${EXEC3} starting" "wait reported with the state"
assert_contains "${FAKE_ROOT}/out.log" "supervisor rows settled after" "settle reported"
assert_not_contains "${FAKE_ROOT}/out.log" "HARD-FAIL" "no hard failure"
assert_not_contains "${FAKE_ROOT}/out.log" "SOFT-FAIL: supervisor runs" "no soft failure for the settled row"
grep -q "^${EXEC3} sup=" "${FAKE_ROOT}/snap.state" \
    && case_ok "settled execution is in the tick snapshot" || case_fail "settled execution missing from the tick snapshot"
grep -qx "${EXEC3}" "${FAKE_ROOT}/state/live-ids" && case_fail "fixture leaked into live-ids" || case_ok "row came from the transition only"
teardown_case
case_end

# Строка стала running между чтением running и чтением состояний (fake: «starting 1
# running» — первое чтение её не видит, а запрос состояний уже отвечает running).
# Такая строка живая: ни ожидания, ни отказа, и сессия входит в снимок тиков —
# и когда ожидание уже истекло на этом же чтении (SUPERVISOR_SETTLE_WAIT=0).
for settle_wait in 0 2; do
    case_begin "row turns running between the two reads (settle wait ${settle_wait} s)"
    setup_transient "race${settle_wait}"
    printf '%s starting 1 running\n' "${EXEC3}" >"${FAKE_ROOT}/state/exec-states"
    SUPERVISOR_SETTLE_WAIT="${settle_wait}" run_preflight_transient
    assert_eq "${PF_RC}" "0" "exit 0: a row read as running is live"
    assert_not_contains "${FAKE_ROOT}/out.log" "HARD-FAIL" "no hard failure"
    assert_not_contains "${FAKE_ROOT}/out.log" "SOFT-FAIL: supervisor runs" "no soft failure"
    assert_not_contains "${FAKE_ROOT}/out.log" "transitional" "no wait for a running row"
    assert_eq "${PF_CODES}" "" "no failure codes"
    assert_contains "${FAKE_ROOT}/out.log" "live execution: ${EXEC3}" "listed as live"
    grep -q "^${EXEC3} sup=" "${FAKE_ROOT}/snap.state" \
        && case_ok "execution is in the tick snapshot" || case_fail "execution missing from the tick snapshot"
    teardown_case
    case_end
done

case_begin "supervisor with a row that stays starting"
setup_transient startstay
printf '%s starting\n' "${EXEC3}" >"${FAKE_ROOT}/state/exec-states"
run_preflight_transient
assert_eq "${PF_RC}" "0" "transitional row is not a hard failure"
assert_contains "${FAKE_ROOT}/out.log" "SOFT-FAIL: supervisor runs for execution ${EXEC3} whose hub row is still starting after 2 s" "soft failure names the state"
assert_contains "${FAKE_ROOT}/out.log" "supervisor rows still transitional after 2 s: ${EXEC3} starting" "bounded wait expired"
assert_eq "${PF_CODES}" "session_starting" "only the soft code session_starting"
assert_not_contains "${FAKE_ROOT}/out.log" "HARD-FAIL" "no hard failure"
grep -q "^${EXEC3} " "${FAKE_ROOT}/snap.state" \
    && case_fail "transitional execution in the tick snapshot" || case_ok "transitional execution not in the tick snapshot"
teardown_case
case_end

case_begin "supervisor with no hub row at all"
setup_transient norowat
run_preflight_transient
assert_eq "${PF_RC}" "1" "exit 1"
assert_contains "${FAKE_ROOT}/out.log" "HARD-FAIL: supervisor runs for execution ${EXEC3} with no live hub row (hub row: none)" "missing row is hard"
assert_eq "${PF_CODES}" "session_inventory" "hard code session_inventory"
assert_not_contains "${FAKE_ROOT}/out.log" "waiting up to" "no wait for a missing row"
teardown_case
case_end

case_begin "supervisor with a terminal hub row"
setup_transient terminal
printf '%s stopped\n' "${EXEC3}" >"${FAKE_ROOT}/state/exec-states"
run_preflight_transient
assert_eq "${PF_RC}" "1" "exit 1"
assert_contains "${FAKE_ROOT}/out.log" "HARD-FAIL: supervisor runs for execution ${EXEC3} with no live hub row (hub row: stopped)" "terminal row is hard"
assert_not_contains "${FAKE_ROOT}/out.log" "waiting up to" "no wait for a terminal row"
teardown_case
case_end

# Все строки ещё переходные, running нет: пустой список хаба при живых супервизорах
# и неосвобождённом ownership их сессии не превращается в общий HARD.
case_begin "only transitional rows: no blanket hard failure"
setup_live alltransient
: >"${FAKE_ROOT}/state/live-ids"
printf '%s starting\n%s stopping\n' "${EXEC1}" "${EXEC2}" >"${FAKE_ROOT}/state/exec-states"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_ok "exit 0"
else
    case_fail "exit nonzero"; grep -E 'HARD-FAIL' "${FAKE_ROOT}/out.log" | head -5
fi
assert_contains "${FAKE_ROOT}/out.log" "${EXEC2} whose hub row is still stopping" "stopping row reported soft"
assert_not_contains "${FAKE_ROOT}/out.log" "hub reports no live executions while" "no blanket hard failure"
assert_contains "${FAKE_ROOT}/out.log" "unreleased ownership for ${EXEC1} belongs to a supervisor with a transitional hub row" "ownership of a transitional supervisor noted"
teardown_case
case_end

# 2b. сопровождение тестового воркера из worktree под WORKER_DATA (стек-тест
# делегата): его exec-dir не прямой каталог WORKER_DATA/executions/<id>, и
# preflight не принимает его за прод-сессию без строки хаба.
case_begin "nested test-stack supervisor is not a production session"
setup_live nestedsup
NESTED_ID="$(new_exec_id)"
NESTED_BIN="${WORKER_DATA}/worktrees/0000/target/debug/canterlot-worker"
NESTED_DIR="${WORKER_DATA}/worktrees/0000/stack/executions/${NESTED_ID}"
mkdir -p "${NESTED_BIN%/*}" "${NESTED_DIR}"
cp "${FAKE_WORKER_BIN}" "${NESTED_BIN}"
setsid bash -c "exec -a '${NESTED_BIN}' '${NESTED_BIN}' supervise --exec-dir '${NESTED_DIR}'" >/dev/null 2>&1 <&- &
HARNESS_PIDS+=("$!")
harness_wait_supervisor "${NESTED_DIR}"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_ok "exit 0 with a nested test-stack supervisor"
else
    case_fail "exit nonzero"; tail -5 "${FAKE_ROOT}/out.log"
fi
assert_not_contains "${FAKE_ROOT}/out.log" "${NESTED_ID}" "nested supervisor not listed as a production session"
assert_contains "${FAKE_ROOT}/out.log" "supervise: ${EXEC1}" "production supervisors still listed"
teardown_case
case_end

# 3. битый ownership журнал: жёсткая ошибка декодирования.
case_begin "corrupt ownership"
setup_live corrupt
printf 'seq = 0\nrecords = [[999]]\n' >"${WORKER_DATA}/ownership/snapshot.toml"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_fail "exit 0 despite corrupt ownership"
else
    case_ok "exit nonzero"
fi
assert_contains "${FAKE_ROOT}/out.log" "ownership journal decode failed" "decode failure reported"
teardown_case
case_end

# 4. неизвестный ключ в hub.toml: жёсткая ошибка (ловит и таблицы с отступом).
case_begin "unknown hub key"
setup_live badkey
sed -i 's/^\[http\]/  [http]/' "${HUB_CONFIG}"
printf '  bogus_indented = 1\n' >>"${HUB_CONFIG}"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_fail "exit 0 despite unknown key"
else
    case_ok "exit nonzero"
fi
assert_contains "${FAKE_ROOT}/out.log" "unknown key" "unknown key reported"
teardown_case
case_end

# 4b. провал запроса compactions — жёстко, а не «таблицы нет».
case_begin "compactions query fails"
setup_live compactionsfail
export FAKE_PSQL_FAIL_MATCH="information_schema.tables"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_fail "exit 0 despite failed compactions query"
else
    case_ok "exit nonzero"
fi
unset FAKE_PSQL_FAIL_MATCH
assert_contains "${FAKE_ROOT}/out.log" "cannot query compactions table" "query failure reported"
assert_not_contains "${FAKE_ROOT}/out.log" "no compactions table yet" "not treated as a missing table"
teardown_case
case_end

# 5. процесс-пустышка с exec id в командной строке не затмевает сопровождение.
case_begin "supervisor not shadowed by decoy"
setup_case decoy
export SITE_CODES="a.example:200 b.example:302"
write_configs
EXEC1="$(new_exec_id)"; export EXEC1
deploy_release hub "bbbbbbbbbbbb"
deploy_release web "bbbbbbbbbbbb"
deploy_release worker "bbbbbbbbbbbb"
printf 'MIGR_MAX=40\nFAILED=0\npayload\n' >"${FAKE_ROOT}/state/db.txt"
printf '%s\n' "${EXEC1}" >"${FAKE_ROOT}/state/live-ids"
printf 'aaaaaaaa-0000-4000-8000-000000000001\n' >"${FAKE_ROOT}/state/live-convs"
FAKE_HOST=local "${FAKE_ROOT}/fake-bin/systemctl" start canterlot-worker >/dev/null
# Пустышка раньше сопровождения (меньший PID): её командная строка содержит exec id,
# как профиль playwright у живого агента. Без 'grep supervise' она бы выиграла head -1.
cp /bin/sleep "${FAKE_ROOT}/fake-bin/decoy-sleep" && chmod +x "${FAKE_ROOT}/fake-bin/decoy-sleep"
setsid bash -c "exec -a 'profile-holder ${EXEC1}' ${FAKE_ROOT}/fake-bin/decoy-sleep 1000" >/dev/null 2>&1 <&- &
HARNESS_PIDS+=("$!")
mkdir -p "${WORKER_DATA}/executions/${EXEC1}/sj"
cp "${REPO_ROOT}/crates/canterlot-worker/tests/it/fixtures/spec/1dbdd180ffce.toml" \
    "${WORKER_DATA}/executions/${EXEC1}/spec.toml"
spawn_session "${EXEC1}" "bbbbbbbbbbbb" 100
mkdir -p "${WORKER_DATA}/cj"
python3 -c "import struct,sys; sys.stdout.buffer.write(struct.pack('<Q', 50) + b'\0'*4)" >"${WORKER_DATA}/cj/ack"
mkdir -p "${WORKER_DATA}/ownership"
python3 - "${WORKER_DATA}/ownership/snapshot.toml" "${EXEC1}" <<'EOF'
import sys
path, live = sys.argv[1], sys.argv[2]
def varint(n):
    out = b""
    while True:
        b = n & 0x7F; n >>= 7
        out += bytes([b | (0x80 if n else 0)])
        if not n: return out
def rec(exec_id, phase):
    b = varint(1 << 3 | 2) + varint(len(exec_id)) + exec_id.encode() + varint(14 << 3 | 0) + varint(phase)
    return "[" + ", ".join(str(x) for x in b) + "]"
open(path, "w").write("seq = 0\nrecords = [%s]\n" % rec(live, 0))
EOF
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" --state "${FAKE_ROOT}/snap.state" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_ok "exit 0 despite decoy"
else
    case_fail "exit nonzero"; tail -3 "${FAKE_ROOT}/out.log"
fi
SUP_EXE="$(grep -o 'sup_exe=[^ ]*' "${FAKE_ROOT}/snap.state" | cut -d= -f2)"
case "${SUP_EXE}" in
    *"/bin/canterlot-worker") case_ok "supervisor identified, not the decoy" ;;
    *) case_fail "wrong process snapshotted as supervisor: ${SUP_EXE}" ;;
esac
teardown_case
case_end

# 6. config-check понимает serde-атрибуты поля, ownership-check — диапазоны.
case_begin "checkers honour serde attrs and integer ranges"
setup_case checkers
mkdir -p "${FAKE_ROOT}/check"
cat >"${FAKE_ROOT}/check/structs.rs" <<'EOF'
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Root {
    #[serde(rename = "renamed")]
    pub original: String,
    #[serde(alias = "legacy")]
    pub canonical: String,
    #[serde(skip, default)]
    pub hidden: String,
    #[serde(flatten)]
    pub extra: Extra,
}
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Extra {
    pub extra_key: String,
}
EOF
printf 'renamed = "a"\ncanonical = "b"\nextra_key = "c"\n' >"${FAKE_ROOT}/check/valid.toml"
printf 'renamed = "a"\nlegacy = "b"\nextra_key = "c"\n' >"${FAKE_ROOT}/check/alias.toml"
printf 'renamed = "a"\ncanonical = "b"\nextra_key = "c"\nhidden = "nope"\n' >"${FAKE_ROOT}/check/skip.toml"
printf 'original = "a"\ncanonical = "b"\nextra_key = "c"\n' >"${FAKE_ROOT}/check/oldname.toml"
if python3 "${DEPLOY_DIR}/config-check.py" "${FAKE_ROOT}/check/structs.rs" Root "${FAKE_ROOT}/check/valid.toml" >/dev/null 2>&1; then
    case_ok "rename + flatten accepted"
else
    case_fail "rename/flatten valid config rejected"
fi
if python3 "${DEPLOY_DIR}/config-check.py" "${FAKE_ROOT}/check/structs.rs" Root "${FAKE_ROOT}/check/alias.toml" >/dev/null 2>&1; then
    case_ok "alias accepted"
else
    case_fail "alias rejected"
fi
if python3 "${DEPLOY_DIR}/config-check.py" "${FAKE_ROOT}/check/structs.rs" Root "${FAKE_ROOT}/check/skip.toml" >"${FAKE_ROOT}/check/skip.log" 2>&1; then
    case_fail "serde(skip) field accepted"
else
    case_ok "serde(skip) field rejected"
fi
assert_contains "${FAKE_ROOT}/check/skip.log" "unknown key 'hidden'" "skip field reported unknown"
if python3 "${DEPLOY_DIR}/config-check.py" "${FAKE_ROOT}/check/structs.rs" Root "${FAKE_ROOT}/check/oldname.toml" >/dev/null 2>&1; then
    case_fail "unrenamed field accepted"
else
    case_ok "unrenamed field rejected"
fi
# [pricing."<модель>"]: открытая карта структур HubConfig, неизвестный ключ цены — ошибка.
printf 'database_url_file = "d"\ngrpc_listen = "127.0.0.1:1"\ntls_cert = "c"\ntls_key = "k"\nmanifest = "m"\n[pricing."gpt-6.1-sol"]\ninput = 2.0\noutput = 10.0\ncache_read = 0.1\n' >"${FAKE_ROOT}/check/pricing.toml"
printf 'database_url_file = "d"\ngrpc_listen = "127.0.0.1:1"\ntls_cert = "c"\ntls_key = "k"\nmanifest = "m"\n[pricing."gpt-6.1-sol"]\ninput = 2.0\noutput = 10.0\ncashe_read = 0.1\n' >"${FAKE_ROOT}/check/pricing-bad.toml"
if python3 "${DEPLOY_DIR}/config-check.py" "${REPO_ROOT}/crates/canterlot-hub/src/config.rs" HubConfig "${FAKE_ROOT}/check/pricing.toml" >/dev/null 2>&1; then
    case_ok "hub.toml [pricing.\"model\"] accepted"
else
    case_fail "hub.toml [pricing] rejected"
fi
if python3 "${DEPLOY_DIR}/config-check.py" "${REPO_ROOT}/crates/canterlot-hub/src/config.rs" HubConfig "${FAKE_ROOT}/check/pricing-bad.toml" >/dev/null 2>&1; then
    case_fail "unknown key in [pricing] accepted"
else
    case_ok "unknown key in [pricing] rejected"
fi
# --require: обязательный ключ — тот, который потребует serde. Значение по умолчанию в атрибуте
# на несколько строк (так его пишет rustfmt) делает ключ необязательным, а у структуры со своим
# impl Deserialize о ключах ничего сказать нельзя: ни её поля, ни таблицы под ней не требуются.
cat >"${FAKE_ROOT}/check/require.rs" <<'EOF'
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Root {
    pub must: String,
    #[serde(
        default = "Root::default_wait",
        with = "humantime_serde"
    )]
    pub wait: Duration,
    #[serde(default)]
    pub own: Own,
    #[serde(default)]
    pub inner: Option<Inner>,
}
#[derive(Debug, Clone, Default)]
pub struct Own {
    pub computed: bool,
    pub below: Option<Inner>,
}
#[derive(
    Debug,
    serde::Deserialize
)]
#[serde(deny_unknown_fields)]
pub struct Inner {
    pub needed: String,
}
EOF
cc_require() { python3 "${DEPLOY_DIR}/config-check.py" --require "$@" >"${FAKE_ROOT}/check/require.log" 2>&1; }
printf 'must = "a"\n' >"${FAKE_ROOT}/check/require-min.toml"
cc_require "${FAKE_ROOT}/check/require.rs" Root "${FAKE_ROOT}/check/require-min.toml" \
    && case_ok "--require: a multi-line serde default is not a required key" \
    || { case_fail "--require demands a key with a multi-line serde default"; cat "${FAKE_ROOT}/check/require.log"; }
printf 'must = "a"\n[own.below]\nother = 1\n' >"${FAKE_ROOT}/check/require-own.toml"
cc_require "${FAKE_ROOT}/check/require.rs" Root "${FAKE_ROOT}/check/require-own.toml" \
    && case_fail "an unknown key under a hand-written Deserialize passed" || case_ok "unknown keys are still reported under a hand-written Deserialize"
assert_not_contains "${FAKE_ROOT}/check/require.log" "missing required key" "--require: nothing is required in or under a struct with its own Deserialize"
printf 'wait = "1s"\n[inner]\n' >"${FAKE_ROOT}/check/require-missing.toml"
cc_require "${FAKE_ROOT}/check/require.rs" Root "${FAKE_ROOT}/check/require-missing.toml" \
    && case_fail "--require passed without the required keys" || case_ok "--require: missing keys fail"
assert_contains "${FAKE_ROOT}/check/require.log" "missing required key 'must'" "the missing root key is named"
assert_contains "${FAKE_ROOT}/check/require.log" "missing required key 'inner.needed'" "the missing key of a multi-line derive struct is named"
# Обязательные ключи внутри элементов массива таблиц ([[list]]) и значений карты структур: раньше
# --require туда не спускался, и неполный [[runners.ssh]] проходил предпроверку.
cat >"${FAKE_ROOT}/check/require-nested.rs" <<'EOF'
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Top {
    #[serde(default)]
    pub list: Vec<Item>,
    #[serde(default)]
    pub named: BTreeMap<String, Item>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub machine: String,
    pub ssh: String,
}
EOF
printf '[[list]]\nmachine = "m"\nssh = "s"\n[[list]]\nmachine = "m2"\n[named.one]\nssh = "s"\n' >"${FAKE_ROOT}/check/require-nested.toml"
cc_require "${FAKE_ROOT}/check/require-nested.rs" Top "${FAKE_ROOT}/check/require-nested.toml" \
    && case_fail "--require passed incomplete array and map elements" || case_ok "--require: incomplete array and map elements fail"
assert_contains "${FAKE_ROOT}/check/require.log" "missing required key 'list[1].ssh'" "the missing key of an array element is named"
assert_contains "${FAKE_ROOT}/check/require.log" "missing required key 'named.one.machine'" "the missing key of a map value is named"
assert_not_contains "${FAKE_ROOT}/check/require.log" "list[0]" "a complete array element is not reported"
# Настоящие структуры: минимальные конфиги стенда проходят, [runners.cloud] без ключей с
# умолчаниями и с ключами прежнего провайдера не объявляется неполным (RunnersConfig разбирает
# таблицу сам), а конфиг без обязательного ключа отвергается с его именем.
write_configs
cc_require "${REPO_ROOT}/crates/canterlot-hub/src/config.rs" HubConfig "${HUB_CONFIG}" \
    && case_ok "--require: the minimal hub.toml passes" || { case_fail "--require rejects the minimal hub.toml"; cat "${FAKE_ROOT}/check/require.log"; }
cc_require "${REPO_ROOT}/crates/canterlot-worker/src/config.rs" WorkerConfig "${WORKER_CONFIG}" \
    && case_ok "--require: the minimal worker.toml passes" || { case_fail "--require rejects the minimal worker.toml"; cat "${FAKE_ROOT}/check/require.log"; }
{ cat "${HUB_CONFIG}"; printf '\n[runners.cloud]\nprovider = "yandex"\n'; } >"${FAKE_ROOT}/check/hub-cloud.toml"
cc_require "${REPO_ROOT}/crates/canterlot-hub/src/config.rs" HubConfig "${FAKE_ROOT}/check/hub-cloud.toml" || true
assert_not_contains "${FAKE_ROOT}/check/require.log" "missing required key" "--require: [runners.cloud] is not judged (RunnersConfig has its own Deserialize)"
grep -v '^manifest = ' "${HUB_CONFIG}" >"${FAKE_ROOT}/check/hub-nomanifest.toml"
cc_require "${REPO_ROOT}/crates/canterlot-hub/src/config.rs" HubConfig "${FAKE_ROOT}/check/hub-nomanifest.toml" \
    && case_fail "--require passed a hub.toml without manifest" || case_ok "--require: hub.toml without manifest fails"
assert_contains "${FAKE_ROOT}/check/require.log" "missing required key 'manifest'" "the missing hub key is named"
grep -v '^data_dir = ' "${WORKER_CONFIG}" >"${FAKE_ROOT}/check/worker-nodatadir.toml"
cc_require "${REPO_ROOT}/crates/canterlot-worker/src/config.rs" WorkerConfig "${FAKE_ROOT}/check/worker-nodatadir.toml" \
    && case_fail "--require passed a worker.toml without data_dir" || case_ok "--require: worker.toml without data_dir fails"
assert_contains "${FAKE_ROOT}/check/require.log" "missing required key 'data_dir'" "the missing worker key is named"
mkdir -p "${FAKE_ROOT}/own-neg/ownership"
printf 'seq = -1\nrecords = []\n' >"${FAKE_ROOT}/own-neg/ownership/snapshot.toml"
if python3 "${DEPLOY_DIR}/ownership-check.py" \
        "${REPO_ROOT}/crates/canterlot-proto/proto/canterlot/worker/v1/ipc.proto" \
        "${FAKE_ROOT}/own-neg" >"${FAKE_ROOT}/check/own-neg.log" 2>&1; then
    case_fail "negative ownership seq accepted"
else
    case_ok "negative ownership seq rejected"
fi
assert_contains "${FAKE_ROOT}/check/own-neg.log" "seq is not a u64" "negative seq reported"
mkdir -p "${FAKE_ROOT}/own-range/ownership"
python3 - "${FAKE_ROOT}/own-range/ownership/snapshot.toml" <<'PYEOF'
import sys
def varint(n):
    out = b""
    while True:
        b = n & 0x7F; n >>= 7
        out += bytes([b | (0x80 if n else 0)])
        if not n: return out
def rec(eid, pid, phase):
    return (varint(1 << 3 | 2) + varint(len(eid)) + eid.encode()
            + varint(6 << 3 | 0) + varint(pid)
            + varint(14 << 3 | 0) + varint(phase))
blob = rec("11111111-1111-4111-8111-111111111111", 2**32, 0)
open(sys.argv[1], "w").write("seq = 0\nrecords = [%s]\n" % list(blob))
PYEOF
if python3 "${DEPLOY_DIR}/ownership-check.py" \
        "${REPO_ROOT}/crates/canterlot-proto/proto/canterlot/worker/v1/ipc.proto" \
        "${FAKE_ROOT}/own-range" >"${FAKE_ROOT}/check/own-range.log" 2>&1; then
    case_fail "uint32 overflow accepted"
else
    case_ok "uint32 overflow rejected"
fi
assert_contains "${FAKE_ROOT}/check/own-range.log" "outside uint32 range" "uint32 range reported"

# Имя сегмента несёт first_seq и обязано совпасть с первым рекордом.
mkdir -p "${FAKE_ROOT}/own-seg/ownership"
python3 - "${FAKE_ROOT}/own-seg/ownership" <<'PYEOF'
import os
import struct
import sys

def crc32c(data, crc=0):
    poly = 0x82F63B78
    table = []
    for i in range(256):
        c = i
        for _ in range(8):
            c = (c >> 1) ^ poly if c & 1 else c >> 1
        table.append(c & 0xFFFFFFFF)
    crc ^= 0xFFFFFFFF
    for byte in data:
        crc = table[(crc ^ byte) & 0xFF] ^ (crc >> 8)
    return (crc ^ 0xFFFFFFFF) & 0xFFFFFFFF

def checksum(seq, payload):
    return crc32c(payload, crc32c(struct.pack("<Q", seq)))

def varint(n):
    out = b""
    while True:
        b = n & 0x7F
        n >>= 7
        out += bytes([b | (0x80 if n else 0)])
        if not n:
            return out

eid = b"22222222-2222-4222-8222-222222222222"
payload = (varint(1 << 3 | 2) + varint(len(eid)) + eid
           + varint(14 << 3 | 0) + varint(0))
seq = 6
record = struct.pack("<IIQ", len(payload), checksum(seq, payload), seq) + payload
# Имя говорит first_seq=5, а первый рекорд — 6: без сверки имени это проходит.
open(os.path.join(sys.argv[1], "seg-00000000000000000005.log"), "wb").write(record)
open(os.path.join(sys.argv[1], "snapshot.toml"), "w").write("seq = 5\nrecords = []\n")
PYEOF
if python3 "${DEPLOY_DIR}/ownership-check.py" \
        "${REPO_ROOT}/crates/canterlot-proto/proto/canterlot/worker/v1/ipc.proto" \
        "${FAKE_ROOT}/own-seg" >"${FAKE_ROOT}/check/own-seg.log" 2>&1; then
    case_fail "segment first-seq mismatch accepted"
else
    case_ok "segment first-seq mismatch rejected"
fi
assert_contains "${FAKE_ROOT}/check/own-seg.log" "name says 5" "segment name mismatch reported"

# Настоящий WorkerConfig: serde(skip) у [codex] owner_home означает, что в TOML
# этого ключа нет — он обязан падать так же, как у бинаря.
write_configs
cp "${WORKER_CONFIG}" "${FAKE_ROOT}/check/worker-valid.toml"
printf '\n[codex]\nhome_dir = "/tmp/codex-home"\n' >>"${FAKE_ROOT}/check/worker-valid.toml"
if python3 "${DEPLOY_DIR}/config-check.py" \
        "${REPO_ROOT}/crates/canterlot-worker/src/config.rs" WorkerConfig \
        "${FAKE_ROOT}/check/worker-valid.toml" >/dev/null 2>&1; then
    case_ok "real WorkerConfig accepts a known [codex] key"
else
    case_fail "real WorkerConfig rejected a known [codex] key"
fi
cp "${WORKER_CONFIG}" "${FAKE_ROOT}/check/worker-ownerhome.toml"
printf '\n[codex]\nowner_home = "/tmp/owner-codex"\n' >>"${FAKE_ROOT}/check/worker-ownerhome.toml"
if python3 "${DEPLOY_DIR}/config-check.py" \
        "${REPO_ROOT}/crates/canterlot-worker/src/config.rs" WorkerConfig \
        "${FAKE_ROOT}/check/worker-ownerhome.toml" >"${FAKE_ROOT}/check/ownerhome.log" 2>&1; then
    case_fail "serde(skip) worker key codex.owner_home accepted"
else
    case_ok "serde(skip) worker key codex.owner_home rejected"
fi
assert_contains "${FAKE_ROOT}/check/ownerhome.log" "unknown key 'codex.owner_home'" "[codex] owner_home reported unknown"

# Поле toml::Value (worker.legacy_ignored, ключ antigravity) принимает любую
# таблицу без проверки внутри; неизвестная таблица в другом месте по-прежнему отказ.
cp "${WORKER_CONFIG}" "${FAKE_ROOT}/check/worker-antigravity.toml"
printf '\n[antigravity]\nenabled = true\n[antigravity.nested]\nkey = "v"\n' >>"${FAKE_ROOT}/check/worker-antigravity.toml"
if python3 "${DEPLOY_DIR}/config-check.py" \
        "${REPO_ROOT}/crates/canterlot-worker/src/config.rs" WorkerConfig \
        "${FAKE_ROOT}/check/worker-antigravity.toml" >"${FAKE_ROOT}/check/antigravity.log" 2>&1; then
    case_ok "real WorkerConfig accepts the legacy [antigravity] table"
else
    cat "${FAKE_ROOT}/check/antigravity.log"
    case_fail "real WorkerConfig rejected the legacy [antigravity] table"
fi
cp "${WORKER_CONFIG}" "${FAKE_ROOT}/check/worker-unknown-table.toml"
printf '\n[nonsense]\nkey = 1\n' >>"${FAKE_ROOT}/check/worker-unknown-table.toml"
if python3 "${DEPLOY_DIR}/config-check.py" \
        "${REPO_ROOT}/crates/canterlot-worker/src/config.rs" WorkerConfig \
        "${FAKE_ROOT}/check/worker-unknown-table.toml" >"${FAKE_ROOT}/check/unknown-table.log" 2>&1; then
    case_fail "unknown worker table [nonsense] accepted"
else
    case_ok "unknown worker table [nonsense] rejected"
fi
assert_contains "${FAKE_ROOT}/check/unknown-table.log" "unknown key 'nonsense'" "unknown table reported"
teardown_case
case_end

# 7. ownership-check: поле 20 Go-bindings разрешается через объявленный импорт
# worker.proto; старые записи без поля 20 принимаются, чужой wire type и
# неизвестный/не тот package тип отвергаются.
case_begin "ownership-check resolves Go binding field 20 from the declared import"
setup_case own-go
IPC_PROTO="${REPO_ROOT}/crates/canterlot-proto/proto/canterlot/worker/v1/ipc.proto"
mkdir -p "${FAKE_ROOT}/check" "${FAKE_ROOT}/own-go/ownership"
python3 - "${FAKE_ROOT}/own-go/ownership/snapshot.toml" <<'PYEOF'
import sys
def varint(n):
    out = b""
    while True:
        b = n & 0x7F
        n >>= 7
        out += bytes([b | (0x80 if n else 0)])
        if not n:
            return out
def ld(num, payload):
    return varint(num << 3 | 2) + varint(len(payload)) + payload
def rec(exec_id, phase, binding=None):
    b = ld(1, exec_id.encode()) + varint(14 << 3 | 0) + varint(phase)
    if binding is not None:
        b += ld(20, binding)
    return "[" + ", ".join(str(x) for x in b) + "]"
binding = ld(1, b"account-synthetic-secret") + ld(2, b"profile")
live = "33333333-3333-4333-8333-333333333333"
legacy = "44444444-4444-4444-8444-444444444444"
open(sys.argv[1], "w").write(
    "seq = 0\nrecords = [%s, %s]\n" % (rec(live, 0, binding), rec(legacy, 0)))
PYEOF
if python3 "${DEPLOY_DIR}/ownership-check.py" "${IPC_PROTO}" "${FAKE_ROOT}/own-go" \
        >"${FAKE_ROOT}/check/own-go.log" 2>&1; then
    case_ok "field 20 with a legacy record accepted"
else
    case_fail "field 20 with a legacy record rejected"; cat "${FAKE_ROOT}/check/own-go.log"
fi
assert_contains "${FAKE_ROOT}/check/own-go.log" "ownership OK: 2 unreleased of 2 records" "both unreleased records decoded"
assert_contains "${FAKE_ROOT}/check/own-go.log" "UNRELEASED 33333333-3333-4333-8333-333333333333" "new record listed"
assert_contains "${FAKE_ROOT}/check/own-go.log" "UNRELEASED 44444444-4444-4444-8444-444444444444" "legacy record listed"
assert_not_contains "${FAKE_ROOT}/check/own-go.log" "account-synthetic-secret" "nested binding value not leaked"

mkdir -p "${FAKE_ROOT}/own-go-wire/ownership"
python3 - "${FAKE_ROOT}/own-go-wire/ownership/snapshot.toml" <<'PYEOF'
import sys
def varint(n):
    out = b""
    while True:
        b = n & 0x7F
        n >>= 7
        out += bytes([b | (0x80 if n else 0)])
        if not n:
            return out
def ld(num, payload):
    return varint(num << 3 | 2) + varint(len(payload)) + payload
eid = b"55555555-5555-4555-8555-555555555555"
b = (ld(1, eid) + varint(14 << 3 | 0) + varint(0)
     + varint(20 << 3 | 0) + varint(1))
open(sys.argv[1], "w").write("seq = 0\nrecords = [%s]\n" % list(b))
PYEOF
if python3 "${DEPLOY_DIR}/ownership-check.py" "${IPC_PROTO}" "${FAKE_ROOT}/own-go-wire" \
        >"${FAKE_ROOT}/check/own-go-wire.log" 2>&1; then
    case_fail "wrong wire type for field 20 accepted"
else
    case_ok "wrong wire type for field 20 rejected"
fi
assert_contains "${FAKE_ROOT}/check/own-go-wire.log" "field 20 (go_binding) has wire type 0, expected 2" "wrong wire type reported"

mkdir -p "${FAKE_ROOT}/own-go-unknown/ownership"
mkdir -p "${FAKE_ROOT}/protos/canterlot/worker/v1"
cp "${REPO_ROOT}/crates/canterlot-proto/proto/canterlot/worker/v1/worker.proto" \
    "${FAKE_ROOT}/protos/canterlot/worker/v1/worker.proto"
sed 's/canterlot\.worker\.v1\.GoExecutionBinding go_binding = 20;/other.v1.GoExecutionBinding go_binding = 20;/' \
    "${IPC_PROTO}" >"${FAKE_ROOT}/protos/canterlot/worker/v1/ipc.proto"
printf 'seq = 0\nrecords = []\n' >"${FAKE_ROOT}/own-go-unknown/ownership/snapshot.toml"
if python3 "${DEPLOY_DIR}/ownership-check.py" \
        "${FAKE_ROOT}/protos/canterlot/worker/v1/ipc.proto" "${FAKE_ROOT}/own-go-unknown" \
        >"${FAKE_ROOT}/check/own-go-unknown.log" 2>&1; then
    case_fail "unknown dotted type accepted"
else
    case_ok "unknown dotted type rejected"
fi
assert_contains "${FAKE_ROOT}/check/own-go-unknown.log" "cannot parse ipc.proto" "unknown type fails proto parsing"
assert_contains "${FAKE_ROOT}/check/own-go-unknown.log" "other.v1.GoExecutionBinding" "unknown type is named"

# Объявленный import обязан разрешаться только в соседний worker.proto, а не в
# одноимённый файл выше по дереву: приманка в предке не должна спасать пропажу.
mkdir -p "${FAKE_ROOT}/own-go-missing/ownership" \
    "${FAKE_ROOT}/own-go-missing/nested/canterlot/worker/v1" \
    "${FAKE_ROOT}/own-go-missing/canterlot/worker/v1"
cp "${REPO_ROOT}/crates/canterlot-proto/proto/canterlot/worker/v1/worker.proto" \
    "${FAKE_ROOT}/own-go-missing/canterlot/worker/v1/worker.proto"
cp "${IPC_PROTO}" "${FAKE_ROOT}/own-go-missing/nested/canterlot/worker/v1/ipc.proto"
printf 'seq = 0\nrecords = []\n' >"${FAKE_ROOT}/own-go-missing/ownership/snapshot.toml"
if python3 "${DEPLOY_DIR}/ownership-check.py" \
        "${FAKE_ROOT}/own-go-missing/nested/canterlot/worker/v1/ipc.proto" \
        "${FAKE_ROOT}/own-go-missing" >"${FAKE_ROOT}/check/own-go-missing.log" 2>&1; then
    case_fail "missing sibling worker.proto accepted via an ancestor decoy"
else
    case_ok "missing sibling worker.proto fails closed despite ancestor decoy"
fi
assert_contains "${FAKE_ROOT}/check/own-go-missing.log" "cannot parse ipc.proto" "missing sibling fails proto parsing"
assert_contains "${FAKE_ROOT}/check/own-go-missing.log" "no sibling worker.proto" "missing sibling is named"
teardown_case
case_end

# 8. имя развёрнутого релиза с хоста с shell-метасимволами: громкий отказ,
# ничего не исполняется ни в preflight, ни в verify/retain/cutover --dry-run.
case_begin "hostile deployed release name from a host"
setup_live hostilecurrent
ln -sfn "releases/';>PWN;#xxxx" "${HUB_CURRENT}"
if ( cd "${FAKE_ROOT}" && bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" ) >"${FAKE_ROOT}/out.log" 2>&1; then
    case_fail "preflight passed with a hostile deployed release name"
else
    case_ok "preflight exit nonzero"
fi
assert_contains "${FAKE_ROOT}/out.log" "invalid release id" "invalid release id reported"
[ ! -e "${FAKE_ROOT}/PWN" ] && case_ok "preflight injected nothing" || case_fail "preflight executed the release name"
rm -f "${FAKE_ROOT}/PWN"
for tool in "verify.sh --dry-run" "retain.sh" "cutover.sh --dry-run"; do
    # shellcheck disable=SC2086
    if ( cd "${FAKE_ROOT}" && bash "${DEPLOY_DIR}/${tool%% *}" ${tool#* } ) >"${FAKE_ROOT}/out2.log" 2>&1 && [ "${tool%% *}" != "retain.sh" ]; then
        case_fail "${tool} passed with a hostile release name"
    elif [ "${tool%% *}" = "retain.sh" ] && ( cd "${FAKE_ROOT}" && bash "${DEPLOY_DIR}/retain.sh" ) >"${FAKE_ROOT}/out2.log" 2>&1; then
        case_fail "retain passed with a hostile release name"
    else
        case_ok "${tool} refused"
    fi
    [ ! -e "${FAKE_ROOT}/PWN" ] && case_ok "${tool} injected nothing" || case_fail "${tool} executed the release name"
    rm -f "${FAKE_ROOT}/PWN"
done
teardown_case
case_end

# 9. приманка со словом mcp-relay и exec id в argv раньше настоящего релея:
# снимок обязан держать настоящий релей (точная подкоманда), а не приманку.
case_begin "relay snapshot is exact, not a substring match"
pre_spawn_hook() {
    # Три приманки: подстрока mcp-relay + exec id, но argv[1] — не mcp-relay.
    for n in 1 2 3; do
        setsid bash -c "exec -a 'decoy-mcp-relay${n} ${WORKER_DATA}/executions/${EXEC1}/mcp.sock' sleep 1000" >/dev/null 2>&1 <&- &
        HARNESS_PIDS+=("$!")
    done
    sleep 0.3
}
setup_live relaydecoy
unset -f pre_spawn_hook
REAL_RELAY="$(ps -eo pid=,args= | awk -v id="${EXEC1}" '$3 == "mcp-relay" && index($0, id) {print $1}' | head -1)"
DECOY_PIDS="$(ps -eo pid=,args= | awk -v id="${EXEC1}" '$2 ~ /^decoy-mcp-relay/ && index($0, id) {print $1}' | tr '\n' ' ')"
[ -n "${REAL_RELAY}" ] && [ -n "${DECOY_PIDS}" ] && case_ok "real relay and decoys exist" || case_fail "setup: relay=${REAL_RELAY:-none} decoys=${DECOY_PIDS:-none}"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" --state "${FAKE_ROOT}/snap.state" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_ok "preflight exit 0"
else
    case_fail "preflight exit nonzero"; tail -5 "${FAKE_ROOT}/out.log"
fi
SNAP_LINE="$(grep "^${EXEC1} " "${FAKE_ROOT}/snap.state" || true)"
case "${SNAP_LINE}" in
    *"relay=${REAL_RELAY}:"*) case_ok "snapshot holds the real relay ${REAL_RELAY}" ;;
    *) case_fail "snapshot lacks the real relay ${REAL_RELAY}: ${SNAP_LINE}" ;;
esac
for d in ${DECOY_PIDS}; do
    case "${SNAP_LINE}" in
        *"relay=${d}:"*|*",${d}:"*) case_fail "decoy ${d} recorded as a relay" ;;
        *) ;;
    esac
done
# Убитый настоящий релей обязан завалить verify по снимку (приманки живы).
kill "${REAL_RELAY}" 2>/dev/null || true
sleep 0.3
if bash "${DEPLOY_DIR}/verify.sh" "${SHA_PREV}" --state "${FAKE_ROOT}/snap.state" >"${FAKE_ROOT}/verify.log" 2>&1; then
    case_fail "verify passed after the real relay was killed"
else
    case_ok "verify failed after the real relay was killed"
fi
assert_contains "${FAKE_ROOT}/verify.log" "session process gone" "killed relay detected via the snapshot"
teardown_case
case_end

# 14. нода CT: умолчание deploy.conf — нейтральный pve-node1, он и должен совпасть
# с нодой из кластерного списка, а заданная вручную чужая нода — громкая ошибка
# с названием настоящей.
# Ворота 3: обязательный ключ, которого нет в боевом hub.toml или worker.toml, — отказ в
# предпроверке, а не хаб или воркер, не стартовавшие уже после flip.
case_begin "preflight refuses a hub.toml or worker.toml without a required key"
setup_live requiredkeys
sed -i '/^manifest = /d' "${HUB_CONFIG}"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_fail "exit 0 with hub.toml lacking manifest"
else
    case_ok "hub.toml without manifest: exit nonzero"
fi
assert_contains "${FAKE_ROOT}/out.log" "missing required key 'manifest'" "the missing hub.toml key is named"
assert_contains "${FAKE_ROOT}/out.log" "HARD-FAIL: hub.toml" "hub.toml gate failed hard"
write_configs
sed -i '/^data_dir = /d' "${WORKER_CONFIG}"
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_fail "exit 0 with worker.toml lacking data_dir"
else
    case_ok "worker.toml without data_dir: exit nonzero"
fi
assert_contains "${FAKE_ROOT}/out.log" "missing required key 'data_dir'" "the missing worker.toml key is named"
assert_contains "${FAKE_ROOT}/out.log" "HARD-FAIL: worker.toml" "worker.toml gate failed hard"
teardown_case
case_end

case_begin "PROXMOX_NODE default matches the cluster node and a disagreeing one fails loudly"
setup_live pvenode
unset PROXMOX_NODE
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_ok "deploy.conf default node: exit 0"
else
    case_fail "deploy.conf default node: exit nonzero"; grep -E 'HARD|FATAL|hostname' "${FAKE_ROOT}/out.log" | head -3
fi
assert_contains "${FAKE_ROOT}/out.log" "CT 101 runs on node pve-node1" "node discovered from the cluster resources"
assert_contains "${FAKE_ROOT}/out.log" "no CT lock" "lock queried on the discovered node"
export PROXMOX_NODE=pve-node2
if bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1; then
    case_fail "exit 0 although PROXMOX_NODE disagrees with the real node"
else
    case_ok "disagreeing PROXMOX_NODE: exit nonzero"
fi
assert_contains "${FAKE_ROOT}/out.log" "PROXMOX_NODE=pve-node2 but CT 101 runs on node pve-node1" "both names reported"
export PROXMOX_NODE=pve-node1
FAKE_PVES_FAIL=1 bash "${DEPLOY_DIR}/preflight.sh" "${SHA_PREV}" --source "${REPO_ROOT}" >"${FAKE_ROOT}/out.log" 2>&1 \
    && case_fail "exit 0 although the node discovery failed" || case_ok "failed discovery: exit nonzero"
assert_contains "${FAKE_ROOT}/out.log" "cannot discover the node of CT 101" "discovery failure reported"
teardown_case
case_end

# 15. lock-risk нового миграционного файла: слова целиком, иначе clock_timestamp()
# в обычном create table даёт ложный «lock_timestamp(),».
migration_risks() {
    bash -c 'set -euo pipefail; source "$1"; migration_lock_risks "$2"' _ \
        "${DEPLOY_DIR}/lib.sh" "$1"
}
case_begin "migration lock-risk heuristic"
FIXTURES="${HARNESS_DIR}/fixtures/migrations"
risks="$(migration_risks "${FIXTURES}/0091_dictation_terms.sql")"
assert_eq "${risks}" "" "plain create table with clock_timestamp() is not a lock risk"
risks="$(migration_risks "${FIXTURES}/0092_lock_table.sql")"
assert_eq "${risks}" "lock table conversations in access exclusive mode;" \
    "a real lock table is still reported"
case_end

printf 'preflight harness: %s passed, %s failed\n' "${PASS_COUNT}" "${FAIL_COUNT}"
[ "${FAIL_COUNT}" = "0" ]
