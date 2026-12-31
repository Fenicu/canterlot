#!/usr/bin/env bash
# scripts/release.sh ship на принятом хосте установщика: отдельный backend, точный
# закреплённый payload, две независимые операции (хаб, затем воркер), доказательства
# операций из записей, --continue и отказы. Транспорт — fake ssh, утилита хоста —
# fake-bin/canterlot; настоящие архивы выпуска собирает подмена build-release.sh.
# shellcheck disable=SC2015 # assert pattern: both branches always exit 0
HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${HARNESS_DIR}/../../.." && pwd)"
# shellcheck source-path=SCRIPTDIR
# shellcheck source=lib-harness.sh
source "${HARNESS_DIR}/lib-harness.sh"
# shellcheck source-path=SCRIPTDIR
# shellcheck source=cutover-fixture.sh
source "${HARNESS_DIR}/cutover-fixture.sh"
# shellcheck source-path=SCRIPTDIR
# shellcheck source=release-fixture.sh
source "${HARNESS_DIR}/release-fixture.sh"
unset -f cargo

INSTALLATION_ID="00000000-0000-7000-8000-000000000001"
RESTORE_ID="00000000-0000-7000-8000-000000000002"
OWNER_ID="00000000-0000-7000-8000-000000000003"
SYSTEM_ID="7000000000000000001"
DATABASE_OID=16384
LIVE_WORKER_SHA=111111111111

# Запись операции установщика: тот же JSON, что пишет canterlot-ctl (ops.rs).
write_record() {
    local dir="$1" kind="$2" target="$3" previous="$4" result="$5" phase="$6"
    shift 6
    mkdir -p "${dir}"
    python3 - "$dir" "$kind" "$target" "$previous" "$result" "$phase" "$INSTALLATION_ID" "$RESTORE_ID" "$OWNER_ID" "$SYSTEM_ID" "$DATABASE_OID" "$@" <<'PY'
import datetime, json, os, sys, uuid
out, kind, target, previous, result, phase = sys.argv[1:7]
installation, restore, owner, system, oid = sys.argv[7:12]
flags = sys.argv[12:]
now = datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z")
def value(prefix):
    for flag in flags:
        if flag.startswith(prefix + "="):
            return flag.split("=", 1)[1]
    return None
record_id = value("id") or str(uuid.uuid4())
history_phases = (value("history") or "begin,done").split(",")
phase = value("phase") or phase
record = {
    "id": record_id,
    "kind": kind,
    "target": target if target else None,
    "previous": None if previous in ("", "none") else previous,
    "db_identity": {
        "system_identifier": system,
        "database_oid": int(oid),
        "installation_id": installation,
        "restore_generation": restore,
        "owner_id": owner,
    },
    "dump": value("dump"),
    "phase": phase,
    "traffic": value("traffic") or "Admitted",
    "history": [[now, item] for item in history_phases],
    "result": result if result == "Done" else {result: {"reason": "fixture"}},
    "workers": [],
    "details": {
        "migrations": [],
        "tables": 12,
        "reason": None,
        "warnings": json.loads(value("warnings") or "[]"),
        "manual": json.loads(value("manual") or "[]"),
        "created_paths": [],
        "adopt": {},
    },
}
with open(os.path.join(out, record_id + ".json"), "w", encoding="utf-8") as file:
    json.dump(record, file, indent=2)
    file.write("\n")
print(record_id)
PY
}

# Принятый хост: установщик на hub, PWA, v1.0.0; отдельный воркер этой машины на
# прежней раскладке releases/<sha12>, без общих с хабом компонентов.
make_installer_site() {
    local hub="${INSTALLER_HUB_ROOT}" worker="${INSTALLER_WORKER_HOME}"
    local prev="${INSTALLER_PREV:-1.0.0}"
    local ops="${hub}/var/lib/canterlot/ops" rel="${hub}/opt/canterlot/hub/releases/${prev}"
    mkdir -p "${hub}/etc/canterlot" "${hub}/etc/canterlot/manifest" "${hub}/usr/local/bin" \
        "${hub}/opt/canterlot/ctl/${prev}" "${rel}/bin" "${hub}/opt/canterlot/web/releases/${prev}/_app/immutable" \
        "${hub}/var/lib/canterlot/backups" "${hub}/var/lib/canterlot/postgres" \
        "${hub}/var/lib/canterlot/staging" "${ops}"
    # Скаляры идут до таблиц: после [components] ключи относились бы к ней.
    cat >"${hub}/etc/canterlot/install.toml" <<EOF
format = 1
tls = "external"
origin = "https://hub.canterlot.test"
grpc_endpoint = "hub.canterlot.test:7443"
grpc_publish_ip = "192.0.2.5"
http_publish_ip = "192.0.2.5"
manifest_dir = "${hub}/etc/canterlot/manifest"
hub_uid = 980
hub_gid = 980
created_paths = []
adopted_paths = []

[components]
postgres = true
hub = true
web = true
caddy = true
worker = false
host_agent = false
EOF
    printf 'installation_id = "%s"\nrestore_generation = "%s"\nrestore_in_progress = false\n' \
        "${INSTALLATION_ID}" "${RESTORE_ID}" >"${hub}/etc/canterlot/manifest/installation.toml"
    cp "${FAKE_WORKER_BIN}" "${rel}/bin/canterlot-hub"
    chmod 0755 "${rel}/bin/canterlot-hub"
    "${rel}/bin/canterlot-hub" serve --config /dev/null >/dev/null 2>&1 &
    printf '%s\n' "$!" >"${FAKE_ROOT}/state/hub-pid"
    ln -sfn "releases/${prev}" "${hub}/opt/canterlot/hub/current"
    mkdir -p "${hub}/opt/canterlot/web/releases/${prev}/_app/immutable"
    printf '<!doctype html>\n' >"${hub}/opt/canterlot/web/releases/${prev}/200.html"
    printf '{"version":"000000000000"}\n' >"${hub}/opt/canterlot/web/releases/${prev}/_app/version.json"
    printf '// old chunk\n' >"${hub}/opt/canterlot/web/releases/${prev}/_app/immutable/old.js"
    ln -sfn "releases/${prev}" "${hub}/opt/canterlot/web/build"
    printf 'canterlot-pre-1.1.0.dump\n' >"${hub}/var/lib/canterlot/backups/previous.dump"
    # Установленная утилита хаба: роль hub только у стенда; настоящая — один бинарь.
    cat >"${hub}/opt/canterlot/ctl/${prev}/canterlot" <<SH
#!/bin/sh
CANTERLOT_FAKE_ROLE=hub exec "${FAKE_ROOT}/fake-bin/canterlot" "\$@"
SH
    chmod 0755 "${hub}/opt/canterlot/ctl/${prev}/canterlot"
    ln -sfn "${hub}/opt/canterlot/ctl/${prev}/canterlot" "${hub}/usr/local/bin/canterlot"
    write_record "${ops}" Adopt "${prev}" none Done "done" id="01900000-0000-7000-8000-000000000001" >/dev/null
    # Отдельный воркер: прежняя раскладка releases/<sha12>, свой конфиг и состояние.
    mkdir -p "${worker}/.local/opt/canterlot/releases/${LIVE_WORKER_SHA}/bin" \
        "${worker}/.config/canterlot" "${worker}/.local/state/canterlot-ctl/ops"
    cp "${FAKE_WORKER_BIN}" "${worker}/.local/opt/canterlot/releases/${LIVE_WORKER_SHA}/bin/canterlot-worker"
    chmod 0755 "${worker}/.local/opt/canterlot/releases/${LIVE_WORKER_SHA}/bin/canterlot-worker"
    ln -sfn "releases/${LIVE_WORKER_SHA}" "${worker}/.local/opt/canterlot/current"
    printf '[machine]\nname = "workstation"\nmachine_id = "00000000-0000-7000-8000-0000000000ab"\n[codex]\n[opencode]\n' >"${worker}/.config/canterlot/worker.toml"
    # Одно живое привязанное исполнение и настоящая управляющая служба: драйвер
    # обязан поддержать их, а не запрещать всякую сессию.
    execution_id="01900000-0000-7000-8000-0000000000aa"
    mkdir -p "${FAKE_ROOT}/worker/data/executions/${execution_id}"
    "${worker}/.local/opt/canterlot/releases/${LIVE_WORKER_SHA}/bin/canterlot-worker" \
        supervise --exec-dir "${FAKE_ROOT}/worker/data/executions/${execution_id}" >/dev/null 2>&1 &
    printf '%s\n' "$!" >"${FAKE_ROOT}/state/supervise.pid"
    printf '{"version":"%s","connected":true,"connected_since":"%s","hub_version":"%s","executions":[{"id":"%s","attached":true,"supervisor_exe":"%s"}]}\n' \
        "${prev}" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "${prev}" "${execution_id}" \
        "${worker}/.local/opt/canterlot/releases/${LIVE_WORKER_SHA}/bin/canterlot-worker" \
        >"${FAKE_ROOT}/state/worker-status.json"
    "${worker}/.local/opt/canterlot/releases/${LIVE_WORKER_SHA}/bin/canterlot-worker" run \
        --config "${worker}/.config/canterlot/worker.toml" >/dev/null 2>&1 &
    printf '%s\n' "$!" >"${FAKE_ROOT}/state/unit-local-canterlot-worker.pid"
    printf '1\n' >"${FAKE_ROOT}/state/unit-local-canterlot-worker.active"
    date -u +%Y-%m-%dT%H:%M:%SZ >"${FAKE_ROOT}/state/unit-local-canterlot-worker.since"
    printf '/user.slice/fake/session.scope\n' >"${FAKE_ROOT}/state/unit-local-canterlot-worker.cgroup"
    printf 'available:0\n' >"${FAKE_ROOT}/state/installer-machine.txt"
    printf 'exec_v1\n' >"${FAKE_ROOT}/state/installer-machine-caps.txt"
    printf 'codex,opencode\n' >"${FAKE_ROOT}/state/installer-machine-harnesses.txt"
    printf '%s|%s|%s|%s|%s\n' "${SYSTEM_ID}" "${DATABASE_OID}" "${INSTALLATION_ID}" "${RESTORE_ID}" "${OWNER_ID}" \
        >"${FAKE_ROOT}/state/db-identity.txt"
    # Доверенный отпечаток установленной утилиты хаба (в работе — site.env).
    export INSTALLER_CTL_SHA256
    INSTALLER_CTL_SHA256="$(sha256sum "${hub}/opt/canterlot/ctl/${prev}/canterlot" | cut -d' ' -f1)"
    # Свежий проверенный снимок PBS.
    printf '[{"vmid":%s,"ctime":%s,"content":"backup","volid":"backup_storage:backup/ct/%s/fixture","verification":{"state":"ok"}}]\n' \
        "${HUB_CTID}" "$(date +%s)" "${HUB_CTID}" >"${FAKE_ROOT}/state/pbs-content.json"
    export INSTALLER_SNAPSHOT_MAX_AGE_H=24
    export CANTERLOT_DEPLOY_BACKEND=auto
    # Что увидит docker inspect после обновления: стенд обновляет эти файлы fake CLI.
    printf '{"version":"000000000000"}\n' >"${FAKE_ROOT}/state/container-web-version.json"
    printf '[]\n' >"${FAKE_ROOT}/state/hub-mounts.json"
    printf 'sha256:%064d\n' 0 >"${FAKE_ROOT}/state/container-hub-sha256"
    printf '%s\n' "${prev}" >"${FAKE_ROOT}/state/container-hub-version"
    cat >"${FAKE_ROOT}/state/maintenance-rpc.json" <<EOF
{"installation_id":"${INSTALLATION_ID}","restore_generation":"${RESTORE_ID}","maximum_round":0,"active":null,"last_aborted":null,"verify_count":0,"dispatch_count":0}
EOF
}

INSTALLER_ROOTS=()
setup_installer() {
    setup_case "release-installer-$1"
    make_release_repo
    make_installer_site
    INSTALLER_ROOTS+=("${FAKE_ROOT}")
}

write_managed_cargo() {
    cat >"${FAKE_ROOT}/fake-bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf 'cargo %s\n' "$*" >>"${FAKE_ROOT}/state/calls.log"
case " $* " in
    *" --no-run "*)
        printf '{"reason":"compiler-artifact","target":{"kind":["test"],"name":"it"},"executable":"%s/state/spec-compat-test"}\n' "${FAKE_ROOT}"
        ;;
    *)
        printf 'running 1 test\ntest spec_compat::new_control_side_speaks_to_the_old_release_binary ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n'
        ;;
esac
EOF
    chmod 0755 "${FAKE_ROOT}/fake-bin/cargo"
    cat >"${FAKE_ROOT}/state/spec-compat-test" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case " $* " in
    *" --list "*)
        printf 'spec_compat::new_control_side_speaks_to_the_old_release_binary: test\n'
        exit 0 ;;
esac
printf 'compat %s\n' "${CANTERLOT_OLD_RELEASE_BIN:-}" >>"${FAKE_ROOT}/state/calls.log"
printf 'running 1 test\ntest spec_compat::new_control_side_speaks_to_the_old_release_binary ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n'
EOF
    chmod 0755 "${FAKE_ROOT}/state/spec-compat-test"
}

cleanup_installer_roots() {
    local root f pid
    for root in "${INSTALLER_ROOTS[@]}"; do
        for f in state/hub-pid state/supervise.pid state/unit-local-canterlot-worker.pid; do
            [ -f "${root}/${f}" ] || continue
            pid="$(cat "${root}/${f}")"
            [ -z "${pid}" ] || kill -KILL "${pid}" 2>/dev/null || true
        done
    done
}

# Фоновые процессы стенда: страховка поверх общего скана FAKE_ROOT.
teardown_case() {
    local pid f
    for f in state/hub-pid state/supervise.pid state/unit-local-canterlot-worker.pid; do
        [ -f "${FAKE_ROOT}/${f}" ] || continue
        pid="$(cat "${FAKE_ROOT}/${f}")"
        [ -z "${pid}" ] || kill -KILL "${pid}" 2>/dev/null || true
    done
    harness_cleanup normal
}

# Вызовы утилиты установщика: строка на вызов.
installer_calls() { grep '^canterlot ' "${FAKE_ROOT}/state/calls.log" || true; }
hub_calls() { installer_calls | grep '^canterlot hub ' || true; }
worker_calls() { installer_calls | grep '^canterlot worker ' || true; }
state_val() { sed -n "s/^$1=//p" "${RDIR}/release-${RVER}.state" 2>/dev/null | head -1; }
journal_installer() { printf '%s' "${RDIR}/pilot-deploy-log.md"; }

# Ни одного нативного шага: stage/fastpath/cutover/SQL/веб-активация.
assert_no_native_steps() {
    local label="$1" pattern
    for pattern in '^stage ' '^fastpath' '^cutover' '^psql' 'webstage' 'canterlot-hub geoip'; do
        if grep -qE -- "${pattern}" "${FAKE_ROOT}/state/calls.log"; then
            case_fail "${label}: a native step ran (${pattern})"
        else
            case_ok "${label}: no native step ${pattern}"
        fi
    done
}

case_begin "the installer driver is executable in the checkout"
[ -x "${REPO_ROOT}/scripts/deploy/installer.sh" ] && case_ok "installer.sh has the executable bit" || case_fail "installer.sh is not executable in the checkout"
case_end

case_begin "adopted hub: installer backend stages the pinned payload and updates hub then worker"
setup_installer happy
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(rres status)/$(rres backend)" "done/installer" "result: done with backend=installer"
assert_eq "$(rres published)" "yes" "the release is published"
assert_eq "$(rstate backend)" "installer" "state records the backend"
assert_eq "$(rstate phase_hub-update)/$(rstate phase_worker-update)" "done/done" "both operations are done"
assert_eq "$(hub_calls | wc -l)" "1" "the hub was updated exactly once"
assert_eq "$(worker_calls | wc -l)" "1" "the worker was updated exactly once"
assert_contains "${FAKE_ROOT}/state/calls.log" "canterlot hub update --version ${RVER} --from-dir " "the hub takes --version and --from-dir"
assert_contains "${FAKE_ROOT}/state/calls.log" "canterlot worker update --version ${RVER} --from-dir " "the worker takes the same arguments"
assert_not_contains "${FAKE_ROOT}/state/calls.log" "--force" "no --force"
assert_not_contains "${FAKE_ROOT}/state/calls.log" "--worker-only" "no --worker-only"
assert_not_contains "${FAKE_ROOT}/state/calls.log" "--hub-chain" "no colocated chain"
assert_contains "${FAKE_ROOT}/state/calls.log" "check-proxy https://hub.canterlot.test" "the automated check passes the origin alone"
assert_not_contains "${FAKE_ROOT}/state/calls.log" "check-proxy https://hub.canterlot.test --positive" "ship never sends a sign-in"
assert_eq "$(readlink "${INSTALLER_HUB_ROOT}/opt/canterlot/hub/current")" "releases/${RVER}" "hub current points at the target"
assert_eq "$(readlink "${INSTALLER_WORKER_HOME}/.local/opt/canterlot/current")" "releases/${RVER}" "worker current points at the target"
assert_eq "$(readlink "${INSTALLER_HUB_ROOT}/opt/canterlot/web/build")" "releases/${RVER}" "web build points at the target"
assert_eq "$(readlink "${INSTALLER_HUB_ROOT}/usr/local/bin/canterlot" | sed 's#.*/ctl/##; s#/canterlot##')" "${RVER}" "the installed CLI is the target one"
stage="$(state_val stage_dir)"
assert_eq "$(find "${stage}" -maxdepth 1 -type f | wc -l)" "12" "the staged payload has exactly 12 files"
(cd "${stage}" && sha256sum --quiet -c SHA256SUMS) && case_ok "the staged SHA256SUMS verifies" || case_fail "the staged SHA256SUMS does not verify"
assert_eq "$(state_val hub_exit)/$(state_val worker_exit)" "0/0" "both recorded exits are zero"
assert_eq "$(state_val ops_digest)" "$(rres installer_ops_digest)" "the hub baseline digest is recorded in the result"
assert_eq "$(rstate installed_payload_files)" "12" "the state pins 12 payload files"
assert_contains "$(journal_installer)" "### Installer" "journal: installer section"
assert_contains "$(journal_installer)" "record \`" "journal: the operation records"
assert_contains "$(journal_installer)" "--positive --installer" "journal: the owner-only positive command"
assert_no_native_steps happy
# Второй запуск без --continue только печатает состояние, ничего не повторяя.
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "3" "a saved state needs --continue"
assert_eq "$(hub_calls | wc -l)" "1" "no second hub update"
teardown_case
case_end

case_begin "managed non-split ship prepares immutable evidence, binds window SHA and continues safely"
OLD_RVER="$RVER"
OLD_PREV="${INSTALLER_PREV:-1.0.0}"
RVER=1.83.1
INSTALLER_PREV=1.83.0
setup_installer managed
write_managed_cargo
: >"${FAKE_ROOT}/state/proxy-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "first managed run stops before publication"
assert_eq "$(rres status)" "stopped_before_publish" "result stops after the updates"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "managed window takes one backup"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/1" "managed handoff updates hub and worker once"
session="${RDIR}/installer-${RVER}"
window_sha="$(state_val window_sha256)"
[[ ${window_sha} =~ ^[0-9a-f]{64}$ ]] && case_ok "state pins the window SHA externally" || case_fail "state has no window SHA"
assert_eq "$(sha256sum "${session}/window.facts" | cut -d' ' -f1)" "${window_sha}" "window facts match the pinned state SHA"
assert_eq "$(state_val hub_dispatched)/$(state_val hub_exit)" "yes/0" "hub dispatch used the pinned window SHA"
assert_eq "$(grep -c '^maintenance open$' "${FAKE_ROOT}/state/calls.log")" "1" "one managed operation opened"
assert_eq "$(grep -c '^maintenance dispatch_handoff$' "${FAKE_ROOT}/state/calls.log")" "1" "one managed handoff"
assert_eq "$(grep -c '^maintenance verify_pbs_continuity$' "${FAKE_ROOT}/state/calls.log")" "1" "handoff freshly verifies continuity"
assert_eq "$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["dispatch_count"])' "${FAKE_ROOT}/state/maintenance-rpc.json")" "1" "fake hub dispatched once"
[ -f "${session}/stable.facts" ] && case_ok "managed stable evidence exists" || case_fail "no stable evidence"
[ "$(head -1 "${session}/preflight.facts")" = "format=1" ] && case_ok "managed preflight facts use the pinned format" || case_fail "preflight facts were overwritten in a legacy format"
for pin in identity.facts preflight.facts stable.facts window.facts window.manifest snapshot.json; do
    stat -c '%i %Y %s' "${session}/${pin}" >"${FAKE_ROOT}/state/${pin}.before"
done
cp "${FAKE_ROOT}/state/maintenance-rpc.json" "${FAKE_ROOT}/state/maint.before"
rm -f "${FAKE_ROOT}/state/proxy-fail"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "managed --continue publishes"
assert_eq "$(rres status)/$(rres published)" "done/yes" "managed result is done and published"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/1" "resume does not repeat updates"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "resume takes no new backup"
assert_eq "$(grep -c '^maintenance dispatch_handoff$' "${FAKE_ROOT}/state/calls.log")" "1" "resume does not repeat handoff"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${FAKE_ROOT}/state/calls.log")" "1" "managed update reconciles once"
maint_stage="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["stage"])' "${session}/maintenance-prepare.json")"
assert_eq "${maint_stage}" "reconciled_updated" "managed maintenance reaches the terminal updated state"
for pin in identity.facts preflight.facts stable.facts window.facts window.manifest snapshot.json; do
    stat -c '%i %Y %s' "${session}/${pin}" >"${FAKE_ROOT}/state/${pin}.after"
    cmp -s "${FAKE_ROOT}/state/${pin}.before" "${FAKE_ROOT}/state/${pin}.after" \
        && case_ok "resume preserves pinned ${pin}" || case_fail "resume rewrote pinned ${pin}"
done
RVER="${OLD_RVER}"
INSTALLER_PREV="${OLD_PREV}"
teardown_case
case_end

case_begin "managed reconcile waiting holds publication and exact --continue completes without repeats"
OLD_RVER="$RVER"
OLD_PREV="${INSTALLER_PREV:-1.0.0}"
RVER=1.83.1
INSTALLER_PREV=1.83.0
setup_installer managed-reconcile-waiting
write_managed_cargo
python3 - "${FAKE_ROOT}/state/maintenance-rpc.json" <<'PY'
import json, sys
path = sys.argv[1]
value = json.load(open(path, encoding="utf-8"))
value["reconcile_partial_times"] = 1
json.dump(value, open(path, "w", encoding="utf-8"))
PY
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "partial release holds publication"
assert_eq "$(rres status)/$(rres published)" "installer_unknown/no" "no publication while the hold is partial"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/1" "updates ran once"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "publication did not run under a partial release"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${FAKE_ROOT}/state/calls.log")" "1" "one reconcile attempt"
session="${RDIR}/installer-${RVER}"
maint_stage="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["stage"])' "${session}/maintenance-prepare.json")"
assert_eq "${maint_stage}" "reconcile_waiting" "the local state records the partial release"
assert_eq "$(rstate phase_worker-update)" "started" "the update phase is not marked done before reconciliation"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "exact continuation completes"
assert_eq "$(rres status)/$(rres published)" "done/yes" "publication happens only after release is confirmed"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/1" "continuation repeats no update"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "continuation takes no backup"
assert_eq "$(grep -c '^maintenance dispatch_handoff$' "${FAKE_ROOT}/state/calls.log")" "1" "continuation repeats no handoff intent or dispatch"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${FAKE_ROOT}/state/calls.log")" "2" "continuation repeats only the exact reconciliation"
maint_stage="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["stage"])' "${session}/maintenance-prepare.json")"
assert_eq "${maint_stage}" "reconciled_updated" "continuation reaches the terminal updated state"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "1" "publication runs once"
RVER="${OLD_RVER}"
INSTALLER_PREV="${OLD_PREV}"
teardown_case
case_end

case_begin "managed lost reconcile reply holds publication and exact --continue resumes by idempotent reconciliation"
OLD_RVER="$RVER"
OLD_PREV="${INSTALLER_PREV:-1.0.0}"
RVER=1.83.1
INSTALLER_PREV=1.83.0
setup_installer managed-reconcile-lost
write_managed_cargo
python3 - "${FAKE_ROOT}/state/maintenance-rpc.json" <<'PY'
import json, sys
path = sys.argv[1]
value = json.load(open(path, encoding="utf-8"))
value["reconcile_lost_after_commit"] = True
json.dump(value, open(path, "w", encoding="utf-8"))
PY
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "lost reconcile reply holds publication"
assert_eq "$(rres status)/$(rres published)" "installer_unknown/no" "nothing published on lost reconcile reply"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/1" "updates ran once"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "publication withheld"
session="${RDIR}/installer-${RVER}"
maint_stage="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["stage"])' "${session}/maintenance-prepare.json")"
assert_eq "${maint_stage}" "reconcile_uncertain" "lost reconcile reply is recorded as uncertain"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "exact continuation after lost reconcile reply succeeds"
assert_eq "$(rres status)/$(rres published)" "done/yes" "release publishes after confirmed reconciliation"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/1" "continuation repeats no update"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "continuation takes no backup"
assert_eq "$(grep -c '^maintenance dispatch_handoff$' "${FAKE_ROOT}/state/calls.log")" "1" "continuation repeats no dispatch"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${FAKE_ROOT}/state/calls.log")" "2" "continuation repeats only reconciliation"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "1" "publication runs once"
RVER="${OLD_RVER}"
INSTALLER_PREV="${OLD_PREV}"
teardown_case
case_end

rollback_attempt() {
    local rc=0
    (cd "${RREPO}" && bash scripts/deploy/installer.sh reconcile-rollback \
        --dist "${RDIR}/dist/${sha12}" --version "${RVER}" --sha12 "${sha12}" \
        --session "${session}" --origin https://hub.canterlot.test) >"${fixture}/rollback.out" 2>&1 || rc=$?
    if [[ $1 == success && $rc == 0 ]] || [[ $1 == refused && $rc != 0 ]]; then
        case_ok "$2"
    else
        cat "${fixture}/rollback.out"
        case_fail "$2 (rc=$rc)"
    fi
}

case_begin "rollback accepts the unchanged pinned CLI only with its original digest"
OLD_RVER="$RVER"
OLD_PREV="${INSTALLER_PREV:-1.0.0}"
RVER=1.83.1
INSTALLER_PREV=1.83.0
setup_installer managed-rollback-previous
write_managed_cargo
fixture="${FAKE_ROOT}/state"
: >"${fixture}/installer-keep-cli"
: >"${fixture}/installer-hub-rolled-back"
run_release ship "${RVER}"
session="${RDIR}/installer-${RVER}"
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
previous_cli="${INSTALLER_HUB_ROOT}/opt/canterlot/ctl/${INSTALLER_PREV}/canterlot"
assert_eq "$(readlink -f "${INSTALLER_HUB_ROOT}/usr/local/bin/canterlot")" "${previous_cli}" "previous CLI remains installed"
cp "${previous_cli}" "${fixture}/previous-cli"
printf 'changed\n' >>"${previous_cli}"
rollback_attempt refused "changed bytes at the previous path"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${fixture}/calls.log")" 0 "previous CLI mismatch blocks reconciliation"
cp "${fixture}/previous-cli" "${previous_cli}"
rollback_attempt success "unchanged pinned CLI allows reconciliation"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${fixture}/calls.log")" 1 "one reconciliation with the previous CLI"
assert_eq "$(grep -c '^maintenance dispatch_handoff$' "${fixture}/calls.log")" 1 "no redispatch with the previous CLI"
assert_eq "$(grep -c '^publish-release ' "${fixture}/calls.log")" 0 "no publication with the previous CLI"
RVER="${OLD_RVER}"
INSTALLER_PREV="${OLD_PREV}"
teardown_case
case_end

case_begin "rollback requires a complete window and queue, and resumes only a proven release"
OLD_RVER="$RVER"
OLD_PREV="${INSTALLER_PREV:-1.0.0}"
RVER=1.83.1
INSTALLER_PREV=1.83.0
setup_installer managed-rollback-resume
write_managed_cargo
: >"${FAKE_ROOT}/state/installer-hub-rolled-back"
run_release ship "${RVER}"
session="${RDIR}/installer-${RVER}"
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
local_state="${session}/maintenance-prepare.json"
fixture="${FAKE_ROOT}/state"
rpc="${fixture}/maintenance-rpc.json"
record="$(grep -l '"managed_rollback"' "${INSTALLER_HUB_ROOT}"/var/lib/canterlot/ops/*.json)"
ctl_link="${INSTALLER_HUB_ROOT}/usr/local/bin/canterlot"
ctl_dir="${INSTALLER_HUB_ROOT}/opt/canterlot/ctl"
target_cli="${ctl_dir}/${RVER}/canterlot"
assert_eq "$(readlink -f "${ctl_link}")" "${target_cli}" "rollback leaves the target CLI installed"
mkdir -p "${ctl_dir}/1.83.2"
cp "${target_cli}" "${ctl_dir}/1.83.2/canterlot"
mv "${target_cli}" "${fixture}/target-cli"
ln -s "${ctl_dir}/1.83.2/canterlot" "${target_cli}"
rollback_attempt refused "identical bytes resolved through the target to a different version"
mv -Tf "${fixture}/target-cli" "${target_cli}"
cp "${ctl_dir}/${INSTALLER_PREV}/canterlot" "${target_cli}"
rollback_attempt refused "previous bytes at the target path"
cp "${ctl_dir}/1.83.2/canterlot" "${target_cli}"
mv "${session}/payload.manifest" "${fixture}/saved-manifest"
rollback_attempt refused "missing pinned payload evidence"
mv "${fixture}/saved-manifest" "${session}/payload.manifest"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${fixture}/calls.log")" 0 "invalid CLI proof never calls reconcile"
cp "${record}" "${fixture}/original-record"
cp "${rpc}" "${fixture}/original-rpc"
cp "${local_state}" "${fixture}/dispatched"
cp "${fixture}/queue-boundary.txt" "${fixture}/original-queue"
for variant in stage window oid subset; do
    case "${variant}" in
        stage) printf '{"stage":"reconciled_rolled_back"}\n' >"${local_state}" ;;
        window) mv "${session}"/window.{facts,manifest} "${fixture}/" ;;
        oid) sed -i 's/"original_database_oid": 16384/"original_database_oid": 16385/' "${record}" ;;
        subset)
            python3 - "${record}" "${fixture}/queue-boundary.txt" <<'PY'
import hashlib, json, sys
path, queue = sys.argv[1:]
value = json.load(open(path))
boundary = value["details"]["managed_rollback"]["queue_boundary"]
boundary["tables"] = boundary["tables"][:1]
line = open(queue).readline()
open(queue, "w").write(line)
boundary["sha256"] = hashlib.sha256(line.encode()).hexdigest()
json.dump(value, open(path, "w"))
PY
            ;;
    esac
    rollback_attempt refused "${variant}: incomplete evidence refused"
    if [[ $variant == window ]]; then mv "${fixture}"/window.{facts,manifest} "${session}/"; fi
    cp "${fixture}/original-record" "${record}"
    cp "${fixture}/original-rpc" "${rpc}"
    cp "${fixture}/dispatched" "${local_state}"
    cp "${fixture}/original-queue" "${fixture}/queue-boundary.txt"
done
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${fixture}/calls.log")" 0 "bad proof never calls reconcile"
python3 - "${rpc}" <<'PY'
import json, sys
value = json.load(open(sys.argv[1]))
value["reconcile_lost_after_commit"] = True
json.dump(value, open(sys.argv[1], "w"))
PY
rollback_attempt refused "lost rollback reply leaves release unconfirmed"
cp "${local_state}" "${fixture}/uncertain"
cp "${rpc}" "${fixture}/committed-rpc"
# Строка базы берётся из исходной привязки независимо от истории хаба.
python3 - "${fixture}/dispatched" >"${fixture}/terminal-row" <<'PY'
import json, sys
binding = json.load(open(sys.argv[1]))["binding"]
fields = ("installation_id", "round", "operation_id", "coordinator_id",
          "coordinator_generation", "carrier_id", "restore_generation", "scope_digest")
print("|".join(str(binding[k]) for k in fields))
PY
fence="${fixture}/rollback-fence"
cp "${fixture}/terminal-row" "${fence}"
sed -i 's/^maintenance_fences|0|/maintenance_fences|1|/' "${fixture}/queue-boundary.txt"
for variant in held conflict history record first; do
    case "${variant}" in
        held) : >"${fence}" ;;
        conflict) sed -i 's/|1|/|2|/' "${fence}" ;;
        history) sed -i 's/"database_oid": *16401/"database_oid": 16402/' "${rpc}" ;;
        record) sed -i 's/fixture candidate failed/changed/' "${record}" ;;
        first) cp "${fixture}/dispatched" "${local_state}" ;;
    esac
    rollback_attempt refused "${variant}: changed queue cannot authorize release"
    cp "${fixture}/terminal-row" "${fence}"
    cp "${fixture}/original-record" "${record}"
    cp "${fixture}/uncertain" "${local_state}"
    cp "${fixture}/committed-rpc" "${rpc}"
done
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${fixture}/calls.log")" 1 "no retry on unproven release"
rollback_attempt success "lost reply resumes after terminal fence changed the queue"
# Воспроизводим обрыв до записи ответа, когда на диске осталось намерение.
python3 - "${fixture}/uncertain" >"${local_state}" <<'PY'
import json, sys
state = json.load(open(sys.argv[1]))
assert state["history"].pop() == "reconcile_uncertain"
state["stage"] = state["history"][-1]
assert state["stage"] == "reconcile_intent"
json.dump(state, sys.stdout)
PY
rollback_attempt success "interrupted response persistence resumes exact intent"
rollback_attempt success "terminal replay is idempotent"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${fixture}/calls.log")" 3 "only interrupted replies need RPC confirmation"
assert_eq "$(grep -c '^maintenance dispatch_handoff$' "${fixture}/calls.log")" 1 "no redispatch"
assert_eq "$(grep -c '^vzdump ' "${fixture}/calls.log")" 1 "no second backup"
sed -i 's/fixture candidate failed/changed/' "${record}"
rollback_attempt refused "terminal replay rejects another record with the same id"
cp "${fixture}/original-record" "${record}"
printf '\n' >>"${session}/snapshot.json"
rollback_attempt refused "terminal replay verifies snapshot"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/0" "replay repeats no update"
assert_eq "$(grep -c '^publish-release ' "${fixture}/calls.log")" 0 "rollback is never published"
RVER="${OLD_RVER}"
INSTALLER_PREV="${OLD_PREV}"
teardown_case
case_end

case_begin "managed local rollback is never published and standalone exact reconciliation verifies the ctl record"
OLD_RVER="$RVER"
OLD_PREV="${INSTALLER_PREV:-1.0.0}"
RVER=1.83.1
INSTALLER_PREV=1.83.0
setup_installer managed-rollback
write_managed_cargo
: >"${FAKE_ROOT}/state/installer-hub-rolled-back"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "a rolled-back hub update stops the release"
assert_eq "$(rres status)/$(rres published)" "installer_update_failed/no" "rollback is reported as a failed update, never a success"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/0" "the worker is not updated after the hub rollback"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "a rollback is never published"
session="${RDIR}/installer-${RVER}"
maint_stage="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["stage"])' "${session}/maintenance-prepare.json")"
assert_eq "${maint_stage}" "handoff_dispatched" "the hold remains after the local rollback"
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
rollback_rc=0
(cd "${RREPO}" && bash scripts/deploy/installer.sh reconcile-rollback \
    --dist "${RDIR}/dist/${sha12}" --version "${RVER}" --sha12 "${sha12}" \
    --session "${session}" --origin https://hub.canterlot.test) >"${FAKE_ROOT}/state/rollback.out" 2>&1 || rollback_rc=$?
assert_eq "${rollback_rc}" "0" "standalone rollback reconciliation succeeds with checked proof"
assert_contains "${FAKE_ROOT}/state/rollback.out" "reconciled=rolled_back" "the output names a reconciled rollback, not a successful update"
assert_not_contains "${FAKE_ROOT}/state/rollback.out" "dispatched=yes" "rollback reconciliation is not a dispatch"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${FAKE_ROOT}/state/calls.log")" "1" "one explicit rollback reconciliation"
python3 - "${FAKE_ROOT}/state/maintenance-rpc.json" "${session}/maintenance-prepare.json" <<'PY'
import json, sys
rpc = json.load(open(sys.argv[1], encoding="utf-8"))
state = json.load(open(sys.argv[2], encoding="utf-8"))
assert rpc["last_reconciled"]["outcome"] == "rolled_back", rpc
assert rpc["last_reconciled"]["rollback"]["record_result"] == "RolledBack", rpc
assert rpc["last_reconciled"]["rollback"]["record_phase"] == "done", rpc
assert state["stage"] == "reconciled_rolled_back", state
assert state["reconcile"]["outcome"] == "rolled_back", state
assert state["reconcile"]["released"] is True, state
PY
case_ok "the terminal state and wire history carry the exact rolled_back evidence"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "1" "a failed update is still never retried after rollback reconciliation"
assert_eq "$(rres status)/$(rres published)" "installer_update_failed/no" "the failed release remains unpublishable"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/0" "the failed release repeats no update"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "rollback reconciliation never unlocks publication"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${FAKE_ROOT}/state/calls.log")" "1" "release --continue never invokes rollback reconciliation"
RVER="${OLD_RVER}"
INSTALLER_PREV="${OLD_PREV}"
teardown_case
case_end

case_begin "standalone rollback reconciliation refuses missing or mismatched dump and queue proof without releasing the hold"
OLD_RVER="$RVER"
OLD_PREV="${INSTALLER_PREV:-1.0.0}"
RVER=1.83.1
INSTALLER_PREV=1.83.0
for variant in dump queue missing; do
    setup_installer "managed-rollback-${variant}"
    write_managed_cargo
    : >"${FAKE_ROOT}/state/installer-hub-rolled-back"
    run_release ship "${RVER}"
    assert_eq "${RREL_RC}" "1" "${variant}: rollback run stops"
    session="${RDIR}/installer-${RVER}"
    dump="${INSTALLER_HUB_ROOT}/var/lib/canterlot/backups/canterlot-pre-${RVER}-fixture.dump"
    case "${variant}" in
        dump) printf 'tampered\n' >>"${dump}" ;;
        queue) printf 'jobs|1|%064d\n' 1 >"${FAKE_ROOT}/state/queue-boundary.txt" ;;
        missing) rm -f "${dump}" ;;
    esac
    sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
    rollback_rc=0
    (cd "${RREPO}" && bash scripts/deploy/installer.sh reconcile-rollback \
        --dist "${RDIR}/dist/${sha12}" --version "${RVER}" --sha12 "${sha12}" \
        --session "${session}" --origin https://hub.canterlot.test) >"${FAKE_ROOT}/state/rollback-${variant}.out" 2>&1 || rollback_rc=$?
    [ "${rollback_rc}" != "0" ] && case_ok "${variant}: mismatched rollback proof is refused" || case_fail "${variant}: mismatched proof was accepted"
    assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${FAKE_ROOT}/state/calls.log")" "0" "${variant}: no reconciliation RPC on bad proof"
    maint_stage="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["stage"])' "${session}/maintenance-prepare.json")"
    assert_eq "${maint_stage}" "handoff_dispatched" "${variant}: the hold remains closed"
    assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "${variant}: nothing is published"
    teardown_case
done
RVER="${OLD_RVER}"
INSTALLER_PREV="${OLD_PREV}"
case_end

case_begin "--continue after a failed proxy check republishes without repeating the updates"
setup_installer resume
: >"${FAKE_ROOT}/state/proxy-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the first run stops before publishing"
assert_eq "$(rres published)" "no" "nothing was published"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/1" "both updates ran once"
rm -f "${FAKE_ROOT}/state/proxy-fail"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "the resumed run publishes"
assert_eq "$(rres status)/$(rres published)" "done/yes" "result: done and published"
assert_eq "$(hub_calls | wc -l)/$(worker_calls | wc -l)" "1/1" "the updates are not repeated"
assert_eq "$(grep -c '^check-proxy ' "${FAKE_ROOT}/state/calls.log")" "5" "the negative check runs before publication, before promote and on both attempts"
assert_not_contains "${FAKE_ROOT}/state/calls.log" "--positive" "the resumed publication is still negative-only"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "1" "published once"
teardown_case
case_end

case_begin "legacy saved state or another backend is refused on an adopted host"
setup_installer legacy
head_sha="$(git -C "${RREPO}" rev-parse HEAD)"
mkdir -p "${RDIR}"
printf 'format=1\nversion=%s\ntag=v%s\nsha=%s\n' "${RVER}" "${RVER}" "${head_sha}" >"${RDIR}/release-${RVER}.state"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "2" "a state without backend is refused"
case "$(rres reason)" in *legacy*|*backend*) case_ok "the refusal names the backend" ;; *) case_fail "reason [$(rres reason)]" ;; esac
assert_eq "$(installer_calls | wc -l)" "0" "nothing was dispatched"
assert_eq "$(origin_tag)" "" "no tag was created"
teardown_case
case_end

case_begin "version comparison is decimal, not octal"
setup_installer version
# shellcheck disable=SC1090 # функция из проверяемого драйвера
eval "$(sed -n '/^version_key()/,/^}/p' "${REPO_ROOT}/scripts/deploy/installer.sh")"
(( $(version_key 1.78.0) > $(version_key 1.72.8) )) && case_ok "1.78.0 is newer than 1.72.8" || case_fail "octal comparison"
(( $(version_key 1.78.0) > $(version_key 1.77.9) )) && case_ok "1.78.0 is newer than 1.77.9" || case_fail "component comparison"
(( $(version_key 1.10.0) > $(version_key 1.9.0) )) && case_ok "1.10.0 is newer than 1.9.0" || case_fail "decimal component comparison"
teardown_case
case_end

case_begin "an attached supervisor inside the unit cgroup is allowed"
setup_installer attached-caller
self_cgroup="$(sed 's/^0:://' /proc/self/cgroup)"
printf '%s\n' "${self_cgroup}" >"${FAKE_ROOT}/state/unit-local-canterlot-worker.cgroup"
cat >"${INSTALLER_WORKER_HOME}/attached-supervise" <<'SH'
#!/bin/bash
cd "$4" && bash scripts/release.sh ship "$5"
SH
chmod 0755 "${INSTALLER_WORKER_HOME}/attached-supervise"
RREL_RC=0
"${INSTALLER_WORKER_HOME}/attached-supervise" supervise --exec-dir \
    "${INSTALLER_WORKER_HOME}/data/executions/01900000-0000-7000-8000-0000000000aa" \
    "${RREPO}" "${RVER}" >"${FAKE_ROOT}/release.out" 2>&1 || RREL_RC=$?
assert_eq "${RREL_RC}" "0" "the attached supervisor may ship"
assert_eq "$(rres status)" "done" "the release completed"
teardown_case
case_end

case_begin "a standalone caller inside the unit cgroup is refused"
setup_installer standalone-inside
printf '%s\n' "$(sed 's/^0:://' /proc/self/cgroup)" >"${FAKE_ROOT}/state/unit-local-canterlot-worker.cgroup"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "the run refuses"
assert_contains "${RDIR}/installer-identity.log" "standalone caller" "the log names the unsafe standalone caller"
assert_eq "$(installer_calls | wc -l)" "0" "nothing was dispatched"
teardown_case
case_end

case_begin "an attached supervisor from another worker root is foreign"
setup_installer foreign-caller
foreign_id="01900000-0000-7000-8000-0000000000cd"
mkdir -p "${INSTALLER_WORKER_HOME}/data/executions/${foreign_id}"
cat >"${INSTALLER_WORKER_HOME}/foreign-supervise" <<'SH'
#!/bin/bash
cd "$4" && bash scripts/release.sh ship "$5"
SH
chmod 0755 "${INSTALLER_WORKER_HOME}/foreign-supervise"
RREL_RC=0
"${INSTALLER_WORKER_HOME}/foreign-supervise" supervise --exec-dir \
    "${INSTALLER_WORKER_HOME}/data/executions/${foreign_id}" "${RREPO}" "${RVER}" \
    >"${FAKE_ROOT}/release.out" 2>&1 || RREL_RC=$?
assert_eq "${RREL_RC}" "2" "the run refuses"
assert_contains "${RDIR}/installer-identity.log" "foreign" "the log names the foreign supervisor"
assert_eq "$(installer_calls | wc -l)" "0" "nothing was dispatched"
teardown_case
case_end

case_begin "a lost pinned manifest is refused, not re-derived"
setup_installer lost-manifest
: >"${FAKE_ROOT}/state/proxy-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the first run stops before publication"
rm -f "${RDIR}/installer-${RVER}/payload.manifest"
before="$(hub_calls | wc -l)"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "2" "the resume refuses"
assert_eq "$(hub_calls | wc -l)" "${before}" "nothing is re-dispatched"
case "$(rres reason)" in *manifest*|*pinned*) case_ok "the refusal names the lost pin" ;; *) case_fail "reason [$(rres reason)]" ;; esac
rm -f "${FAKE_ROOT}/state/proxy-fail"
teardown_case
case_end

case_begin "a changed baseline operation record blocks publication"
setup_installer changed-ops
: >"${FAKE_ROOT}/state/proxy-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the first run stops before publication"
python3 - "${INSTALLER_HUB_ROOT}/var/lib/canterlot/ops" <<'PY'
import glob, json, sys
paths = glob.glob(sys.argv[1] + "/*.json")
path = next(p for p in paths if json.load(open(p, encoding="utf-8")).get("kind") == "Adopt")
record = json.load(open(path, encoding="utf-8"))
record["details"]["tables"] = 999
json.dump(record, open(path, "w", encoding="utf-8"))
PY
before="$(hub_calls | wc -l)"
run_release ship "${RVER}" --continue
assert_eq "$(rres published)" "no" "nothing is published from a changed baseline"
assert_eq "$(hub_calls | wc -l)" "${before}" "no update is dispatched again"
assert_contains "${RDIR}/installer-live-${RVER}.log" "changed since the preflight" "the log names the changed record"
rm -f "${FAKE_ROOT}/state/proxy-fail"
teardown_case
case_end

case_begin "a changed payload after the pin blocks publication"
setup_installer changed-payload
: >"${FAKE_ROOT}/state/proxy-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the first run stops before publication"
printf 'tampered\n' >>"${RDIR}/dist/${RVER}/publish/install.sh" 2>/dev/null || true
publish="${RDIR}/dist/${RVER}/publish/install.sh"
if [ ! -f "${publish}" ]; then
    publish="$(find "${RDIR}/dist" -path '*/publish/install.sh' | head -1)"
    printf 'tampered\n' >>"${publish}"
fi
before="$(hub_calls | wc -l)"
run_release ship "${RVER}" --continue
assert_eq "$(rres published)" "no" "nothing is published from changed bytes"
assert_eq "$(hub_calls | wc -l)" "${before}" "no update is dispatched again"
rm -f "${FAKE_ROOT}/state/proxy-fail"
teardown_case
case_end

case_begin "a failed backend discovery is not absence: no native fallback"
setup_installer detect-fail
export FAKE_FAIL_CMD="etc/canterlot/install.toml"
run_release ship "${RVER}"
unset FAKE_FAIL_CMD
assert_eq "${RREL_RC}" "2" "the run refuses"
case "$(rres reason)" in *backend*|*detect*) case_ok "the refusal names backend detection" ;; *) case_fail "reason [$(rres reason)]" ;; esac
assert_eq "$(installer_calls | wc -l)" "0" "no installer command ran"
assert_eq "$(origin_tag)" "" "no tag was created"
assert_no_native_steps detect-fail
teardown_case
case_end

case_begin "the first installed CLI is pinned by an operator-supplied sha256"
setup_installer trust
export INSTALLER_CTL_SHA256=""
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "a missing digest is refused"
case "$(rres reason)" in *sha256*|*trusted*|*CLI*) case_ok "the refusal names the trusted CLI digest" ;; *) case_fail "reason [$(rres reason)]" ;; esac
assert_eq "$(installer_calls | wc -l)" "0" "nothing ran"
INSTALLER_CTL_SHA256="$(printf '%064d' 7)"
export INSTALLER_CTL_SHA256
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "a mismatching digest is refused"
assert_eq "$(installer_calls | wc -l)" "0" "nothing ran with the wrong CLI"
teardown_case
case_end

case_begin "a live attached execution survives the worker switch"
setup_installer live-exec
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(worker_calls | wc -l)" "1" "the worker updated once with a live execution"
assert_eq "$(rres status)/$(rres published)" "done/yes" "the release completed"
assert_contains "${FAKE_ROOT}/state/calls.log" "spec_compat::" "the live supervisor binary went through spec_compat"
assert_not_contains "${RDIR}/worker-update-${RVER}.log" "machine lacks claude_histories_v1" "a capability disabled by config is not required"
teardown_case
case_end

case_begin "an execution missing after the switch blocks publication"
setup_installer missing-exec
: >"${FAKE_ROOT}/state/installer-worker-missing-execution"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops"
assert_eq "$(rres published)" "no" "nothing is published"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "publication did not run"
assert_contains "${RDIR}/worker-update-${RVER}.log" "missing" "the evidence names the lost execution"
teardown_case
case_end

case_begin "a control-only worker is refused by the live journal"
setup_installer control-only
export FAKE_WORKER_JOURNAL_MODE=backoff
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "the run refuses before the tag"
assert_contains "${RDIR}/installer-identity.log" "no live session" "the log names the non-live journal"
assert_eq "$(installer_calls | wc -l)" "0" "nothing was dispatched"
unset FAKE_WORKER_JOURNAL_MODE
teardown_case
case_end

case_begin "an old but healthy connection is accepted"
setup_installer old-live
python3 - "${FAKE_ROOT}/state/worker-status.json" <<'PY'
import json, sys, datetime
path = sys.argv[1]
status = json.load(open(path, encoding="utf-8"))
status["connected_since"] = (datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(hours=3)).isoformat().replace("+00:00", "Z")
json.dump(status, open(path, "w", encoding="utf-8"))
PY
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "an hour-old live connection still ships"
teardown_case
case_end

case_begin "wrong KillMode and a mismatched MainPID executable block before mutation"
setup_installer killmode
export FAKE_WORKER_KILLMODE=control-group
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "the run refuses"
assert_contains "${RDIR}/installer-identity.log" "KillMode" "the log names the unit mode"
assert_eq "$(installer_calls | wc -l)" "0" "nothing was dispatched"
unset FAKE_WORKER_KILLMODE
teardown_case
case_end

case_begin "a MainPID outside the selected release is refused"
setup_installer wrong-pid
sleep 30 &
printf '%s\n' "$!" >"${FAKE_ROOT}/state/unit-local-canterlot-worker.pid"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "the run refuses"
assert_contains "${RDIR}/installer-identity.log" "not the selected" "the log names the mismatched executable"
assert_eq "$(installer_calls | wc -l)" "0" "nothing was dispatched"
teardown_case
case_end

case_begin "a job-shim under the worker blocks the window"
setup_installer job-shim
setsid "${INSTALLER_WORKER_HOME}/.local/opt/canterlot/releases/${LIVE_WORKER_SHA}/bin/canterlot-worker" \
    job-shim --kept >/dev/null 2>&1 &
shim_pid=$!
for _ in $(seq 1 1000); do
    tr '\0' '\n' <"/proc/${shim_pid}/cmdline" 2>/dev/null | grep -qx 'job-shim' && break
done
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "the run refuses before the tag"
assert_contains "${RDIR}/installer-identity.log" "job-shim" "the log names the active job"
assert_eq "$(installer_calls | wc -l)" "0" "nothing was dispatched"
teardown_case
case_end

case_begin "a colocated worker is refused: the hub must be hub-only"
setup_installer colocated
sed -i 's/^worker = false$/worker = true/' "${INSTALLER_HUB_ROOT}/etc/canterlot/install.toml"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "the run refuses"
assert_contains "${RDIR}/installer-identity.log" "hub-only" "the log names the hub-only rule"
assert_eq "$(installer_calls | wc -l)" "0" "no update ran"
assert_eq "$(origin_tag)" "" "no tag was created"
teardown_case
case_end

case_begin "speech health is checked from inside the hub with a configured socket"
setup_installer speech-health
socket="${INSTALLER_HUB_ROOT}/run/canterlot-speech/speech.sock"
mkdir -p "$(dirname "${socket}")"
python3 -I - "${socket}" <<'PY'
import socket, sys
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.bind(sys.argv[1])
sock.close()
PY
sed -i '/^manifest_dir/a speech_socket = "'"${socket}"'"' "${INSTALLER_HUB_ROOT}/etc/canterlot/install.toml"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "the release passes with healthy speech"
teardown_case
case_end

case_begin "failing speech health blocks publication"
setup_installer speech-fail
socket="${INSTALLER_HUB_ROOT}/run/canterlot-speech/speech.sock"
mkdir -p "$(dirname "${socket}")"
python3 -I - "${socket}" <<'PY'
import socket, sys
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.bind(sys.argv[1])
sock.close()
PY
sed -i '/^manifest_dir/a speech_socket = "'"${socket}"'"' "${INSTALLER_HUB_ROOT}/etc/canterlot/install.toml"
: >"${FAKE_ROOT}/state/speech-health-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops"
assert_eq "$(rres published)" "no" "nothing is published"
assert_contains "${RDIR}/hub-update-${RVER}.log" "speech health" "the log names speech health"
teardown_case
case_end

case_begin "a manifest that is not its own mount is refused"
setup_installer manifest-mount
: >"${FAKE_ROOT}/state/manifest-not-mounted"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "the run refuses before the tag"
assert_contains "${RDIR}/installer-identity.log" "not its own mount" "the log names the mount check"
assert_eq "$(installer_calls | wc -l)" "0" "nothing was dispatched"
teardown_case
case_end

case_begin "a dangling target link is an existing destination, not an absent one"
setup_installer dangling
ln -s releases/missing "${INSTALLER_HUB_ROOT}/opt/canterlot/hub/releases/${RVER}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "the run refuses"
assert_contains "${RDIR}/installer-identity.log" "existing tree" "the log names the existing destination"
assert_eq "$(installer_calls | wc -l)" "0" "no update ran"
assert_eq "$(origin_tag)" "" "no tag was created"
teardown_case
case_end

case_begin "an explicitly empty GitHub destination is refused"
setup_installer empty-github
export CANTERLOT_GITHUB_REPO=""
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "the run refuses"
case "$(rres reason)" in *GitHub*) case_ok "the refusal names the mirror" ;; *) case_fail "reason [$(rres reason)]" ;; esac
assert_eq "$(installer_calls | wc -l)" "0" "nothing was dispatched"
unset CANTERLOT_GITHUB_REPO
teardown_case
case_end

case_begin "a failed PBS verification refuses before dispatch"
setup_installer failed-pbs
export FAKE_PBS_VERIFY=failed INSTALLER_SNAPSHOT_WAIT_S=2 INSTALLER_SNAPSHOT_POLL_S=1
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops before any update"
assert_eq "$(hub_calls | wc -l)" "0" "no hub update was dispatched"
assert_eq "$(rres published)" "no" "nothing was published"
assert_contains "${RDIR}/hub-update-${RVER}.log" "PBS verification failed" "the log names the failed snapshot"
unset FAKE_PBS_VERIFY INSTALLER_SNAPSHOT_WAIT_S INSTALLER_SNAPSHOT_POLL_S
teardown_case
case_end

case_begin "an occupied snapshot slot refuses before dispatch"
setup_installer busy-slot
export FAKE_CT_LOCK=1
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops before any update"
assert_eq "$(hub_calls | wc -l)" "0" "no hub update was dispatched"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "0" "vzdump was not started into an occupied slot"
assert_contains "${RDIR}/hub-update-${RVER}.log" "snapshot slot is occupied" "the log names the occupied slot"
unset FAKE_CT_LOCK
teardown_case
case_end

case_begin "a modified staged payload is refused, not overwritten"
setup_installer tamper
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
stage="${INSTALLER_HUB_ROOT}/var/lib/canterlot/staging/installer-${sha12}"
mkdir -p "${stage}"
printf 'tampered\n' >"${stage}/install.sh"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops at staging"
assert_eq "$(hub_calls | wc -l)" "0" "no update ran against a tampered payload"
assert_eq "$(cat "${stage}/install.sh")" "tampered" "the foreign file is left as it was"
assert_eq "$(rres published)" "no" "nothing was published"
teardown_case
case_end

case_begin "missing or unreadable old chunks block publication"
setup_installer chunks
rm -rf "${INSTALLER_HUB_ROOT}/opt/canterlot/web/releases/1.0.0/_app/immutable"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops"
assert_eq "$(rres published)" "no" "nothing is published"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "publication did not run"
assert_contains "${RDIR}/hub-update-${RVER}.log" "immutable chunks" "the log names the missing chunks"
teardown_case
case_end

case_begin "a changed database identity blocks publication"
setup_installer bad-identity
: >"${FAKE_ROOT}/state/installer-hub-bad-identity"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops"
assert_eq "$(rres published)" "no" "nothing is published"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "publication did not run"
assert_contains "${RDIR}/hub-update-${RVER}.log" "database identity differs" "the log names the changed identity"
teardown_case
case_end

case_begin "a worker update without a switch record blocks publication"
setup_installer no-switch
: >"${FAKE_ROOT}/state/installer-worker-no-switch"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops"
assert_eq "$(rres published)" "no" "nothing was published"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "publication did not run"
case "$(rres reason)" in *switch*|*worker*) case_ok "the refusal names the worker evidence" ;; *) case_fail "reason [$(rres reason)]" ;; esac
teardown_case
case_end

case_begin "hub warnings or a needs-owner record hold publication"
for flag in installer-hub-warn installer-hub-needs-owner installer-hub-fail; do
    setup_installer "${flag}"
    : >"${FAKE_ROOT}/state/${flag}"
    run_release ship "${RVER}"
    assert_eq "${RREL_RC}" "1" "${flag}: the run stops"
    if [[ ${flag} == installer-hub-warn ]]; then
        assert_eq "$(rres status)" "installer_unknown" "${flag}: a Done record with warnings is ambiguous"
    else
        assert_eq "$(rres status)" "installer_update_failed" "${flag}: a definitive failure is classified as such"
    fi
    assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "${flag}: nothing is published"
    assert_eq "$(worker_calls | wc -l)" "0" "${flag}: the worker is not updated after a failed hub"
    teardown_case
done
case_end

case_begin "a rolled-back worker is a definitive failure, not unknown"
setup_installer worker-rollback
: >"${FAKE_ROOT}/state/installer-worker-rolled-back"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops"
assert_eq "$(rres status)" "installer_update_failed" "the rollback is classified as a failure"
assert_contains "${RDIR}/installer-${RVER}/worker-update-tool.log" "did not reconnect" "the tool log keeps the rollback reason"
assert_eq "$(rres published)" "no" "nothing is published"
teardown_case
case_end

case_begin "a failed promotion cannot move latest after the deployment drifts"
setup_installer promote-drift
: >"${FAKE_ROOT}/state/latest-fail"
run_release ship "${RVER}"
assert_eq "$(rres status)/$(rres published)" "promote_failed/yes" "the release is published but latest did not move"
latest_before="$(grep -c 'canterlot-hub:latest' "${FAKE_ROOT}/state/calls.log" || true)"
rm -f "${FAKE_ROOT}/state/latest-fail"
ln -sfn releases/1.0.0 "${INSTALLER_HUB_ROOT}/opt/canterlot/hub/current"
run_release ship "${RVER}" --continue
assert_eq "$(rres status)/$(rres published)" "promote_failed/yes" "the resume refuses to promote a drifted deployment"
latest_after="$(grep -c 'canterlot-hub:latest' "${FAKE_ROOT}/state/calls.log" || true)"
assert_eq "${latest_after}" "${latest_before}" "latest was not moved after the drift"
teardown_case
case_end

case_begin "a lost hub reply stays ambiguous and --continue never repeats it"
setup_installer lost
: >"${FAKE_ROOT}/state/installer-hub-exit-lost"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the run stops as ambiguous"
assert_eq "$(rres status)" "installer_unknown" "result: installer_unknown"
assert_eq "$(rres published)" "no" "nothing was published"
assert_eq "$(hub_calls | wc -l)" "1" "the hub update was dispatched once"
before="$(hub_calls | wc -l)"
rm -f "${FAKE_ROOT}/state/installer-hub-exit-lost"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "1" "a resume refuses the ambiguous operation"
assert_eq "$(hub_calls | wc -l)" "${before}" "the hub update was not repeated even though a Done record exists"
assert_eq "$(grep -c '^publish-release ' "${FAKE_ROOT}/state/calls.log")" "0" "nothing is published"
teardown_case
case_end

case_begin "a stale refused status cannot re-enable dispatch after interrupted retries"
setup_installer stale-refused
: >"${FAKE_ROOT}/state/installer-hub-exit-lost"
run_release ship "${RVER}"
assert_eq "$(hub_calls | wc -l)" "1" "the first attempt dispatched once"
rm -f "${FAKE_ROOT}/state/installer-hub-exit-lost"
python3 - "${RDIR}/release-${RVER}.state" <<'PY'
import sys
path = sys.argv[1]
lines = open(path, encoding="utf-8").read().splitlines()
out = []
for line in lines:
    if line.startswith("phase_hub-update="):
        line = "phase_hub-update=refused stale"
    elif line.startswith("hub_status="):
        line = "hub_status=refused"
    out.append(line)
open(path, "w", encoding="utf-8").write("\n".join(out) + "\n")
PY
run_release ship "${RVER}" --continue
assert_eq "$(hub_calls | wc -l)" "1" "a stale refused state does not dispatch"
run_release ship "${RVER}" --continue
assert_eq "$(hub_calls | wc -l)" "1" "a second resume does not dispatch either"
assert_eq "$(rres published)" "no" "nothing is published"
teardown_case
case_end

case_begin "read-only preflight and dry-run touch neither the hub nor the worker"
setup_installer dryrun
sha="$(git -C "${RREPO}" rev-parse HEAD)"
sha12="${sha:0:12}"
dist="${FAKE_ROOT}/dry-dist"
git -C "${RREPO}" tag -a "v${RVER}" -m "fixture" >/dev/null
(cd "${RREPO}" && CANTERLOT_DIST_ROOT="${dist}" bash scripts/build-release.sh "v${RVER}" --local >/dev/null)
printf '{"hub":{"id":"sha256:%064d","digest":"sha256:%064d"},"web":{"id":"sha256:%064d","digest":"sha256:%064d"},"worker":{"id":"sha256:%064d","digest":"sha256:%064d"},"speech":{"id":"sha256:%064d","digest":"sha256:%064d"},"updater":{"id":"sha256:%064d","digest":"sha256:%064d"}}\n' \
    1 1 2 2 3 3 4 4 5 5 >"${FAKE_ROOT}/state/dry-images.json"
(cd "${RREPO}" && bash scripts/compose/release-assets.sh --dist "${dist}/${sha12}" \
    --images "${FAKE_ROOT}/state/dry-images.json" --version "${RVER}" >/dev/null)
: >"${FAKE_ROOT}/state/calls.log"
snapshot() { find "${INSTALLER_HUB_ROOT}" "${INSTALLER_WORKER_HOME}" -printf '%p %s %T@\n' 2>/dev/null | sort; }
before="$(snapshot)"
(cd "${RREPO}" && bash scripts/deploy/installer.sh pin --dist "${dist}/${sha12}" --session "${FAKE_ROOT}/state/dry-manifest" \
    --version "${RVER}" --sha12 "${sha12}" >/dev/null)
(cd "${RREPO}" && bash scripts/deploy/installer.sh preflight --dist "${dist}/${sha12}" \
    --session "${FAKE_ROOT}/state/dry-manifest" --version "${RVER}" --sha12 "${sha12}" \
    --origin https://hub.canterlot.test >"${FAKE_ROOT}/state/dry-preflight.out")
assert_eq "$?" "0" "the read-only preflight passes"
after="$(snapshot)"
if [ "${before}" = "${after}" ]; then case_ok "preflight changed no file on the hub or the worker"; else case_fail "preflight changed files"; fi
assert_eq "$(grep -c '^canterlot ' "${FAKE_ROOT}/state/calls.log" || true)" "0" "preflight dispatched no update"
assert_contains "${FAKE_ROOT}/state/dry-preflight.out" "backend=installer" "preflight reports the backend"
assert_contains "${FAKE_ROOT}/state/dry-preflight.out" "payload_files=12" "preflight pins the payload"
assert_contains "${FAKE_ROOT}/state/dry-preflight.out" "hub_previous=1.0.0" "preflight names the live hub"
assert_contains "${FAKE_ROOT}/state/dry-preflight.out" "worker_previous_link=releases/${LIVE_WORKER_SHA}" "preflight pins the legacy worker link"
teardown_case
case_end

case_begin "the staging transfer keeps the exact inventory"
setup_installer inventory
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
stage="$(state_val stage_dir)"
(cd "${stage}" && find . -mindepth 1 -maxdepth 1 -printf '%f\n' | LC_ALL=C sort) >"${FAKE_ROOT}/state/stage.list"
expected="$(printf '%s\n' env.example install.sh compose.yaml compose.grpc.yaml compose.sandbox.yaml compose.updater.yaml \
    "canterlot-csp-${RVER}.txt" "canterlot-hub-${RVER}-x86_64-linux-gnu.tar.gz" \
    "canterlot-worker-${RVER}-x86_64-linux-gnu.tar.gz" "canterlot-web-${RVER}.tar.gz" \
    "canterlot-${RVER}-x86_64-linux.tar.gz" SHA256SUMS | LC_ALL=C sort)"
assert_eq "$(cat "${FAKE_ROOT}/state/stage.list")" "${expected}" "the stage holds exactly the published inventory"
teardown_case
case_end

cleanup_installer_roots
if [ "${FAIL_COUNT}" = "0" ]; then
    printf 'PASS: all installer release cases\n'
else
    printf 'FAIL: %s installer release check(s) failed\n' "${FAIL_COUNT}" >&2
fi
[ "${FAIL_COUNT}" = "0" ]
