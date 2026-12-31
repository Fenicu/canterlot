#!/usr/bin/env bash
# Синтетическая проверка управляемого окна/передачи #11 через настоящие installer.sh
# и release.sh-фрагменты: fake ssh/docker/RPC/PBS, без сети, Docker, cargo и прода.
# shellcheck disable=SC2015 # assert pattern: both branches always exit 0
HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${HARNESS_DIR}/../../.." && pwd)"
# shellcheck source-path=SCRIPTDIR
# shellcheck disable=SC1091 # общая обвязка лежит рядом
source "${HARNESS_DIR}/lib-harness.sh"
unset -f cargo

INSTALLATION_ID="00000000-0000-7000-8000-000000000001"
RESTORE_ID="00000000-0000-7000-8000-000000000002"
OWNER_ID="00000000-0000-7000-8000-000000000003"
SYSTEM_ID="7000000000000000001"
DATABASE_OID=16384
ORIGIN="https://hub.canterlot.test"
PREV_VERSION="1.83.0"
RVER="1.83.1"
SOURCE_SHA=""
SOURCE_SHA12=""
SESSION=""
WORKDIR=""
DIST=""
COMPAT=""
STABLE=""

make_repo() {
    WORKDIR="${FAKE_ROOT}/repo"
    mkdir -p "${WORKDIR}/scripts/deploy" "${WORKDIR}/crates/canterlot-worker/tests/it"
    cp "${REPO_ROOT}/scripts/deploy/installer.sh" "${REPO_ROOT}/scripts/deploy/installer-maintenance.py" \
        "${REPO_ROOT}/scripts/deploy/installer-evidence.py" "${REPO_ROOT}/scripts/deploy/installer-payload.py" \
        "${REPO_ROOT}/scripts/deploy/expectations.py" "${REPO_ROOT}/scripts/deploy/deploy.conf" \
        "${REPO_ROOT}/scripts/deploy/lib.sh" "${REPO_ROOT}/scripts/deploy/traps.sh" "${WORKDIR}/scripts/deploy/"
    (
        cd "${WORKDIR}" || exit 1
        export GIT_CONFIG_GLOBAL="${FAKE_ROOT}/gitconfig" GIT_CONFIG_NOSYSTEM=1
        git init -q
        git config --file "${FAKE_ROOT}/gitconfig" user.name Fixture
        git config --file "${FAKE_ROOT}/gitconfig" user.email fixture@canterlot.invalid
        git add -A
        git commit -q -m "Начало"
    )
    SOURCE_SHA="$(GIT_CONFIG_GLOBAL="${FAKE_ROOT}/gitconfig" GIT_CONFIG_NOSYSTEM=1 git -C "${WORKDIR}" rev-parse HEAD)"
    SOURCE_SHA12="${SOURCE_SHA:0:12}"
    SESSION="${FAKE_ROOT}/state/session"
}

make_fake_cargo() {
    cat >"${FAKE_ROOT}/fake-bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf 'cargo %s\n' "$*" >>"${FAKE_ROOT}/state/calls.log"
case " $* " in *" --no-run "*) ;; *) echo fake-cargo >&2; exit 91 ;; esac
printf '{"reason":"compiler-artifact","target":{"kind":["test"],"name":"it"},"executable":"%s/state/spec-compat-test"}\n' "${FAKE_ROOT}"
EOF
    chmod 0755 "${FAKE_ROOT}/fake-bin/cargo"
    cat >"${FAKE_ROOT}/state/spec-compat-test" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case " $* " in
    *" --list "*) printf 'spec_compat::new_control_side_speaks_to_the_old_release_binary: test\n'; exit 0 ;;
esac
printf 'compat %s\n' "${CANTERLOT_OLD_RELEASE_BIN:-}" >>"${FAKE_ROOT}/state/calls.log"
printf 'running 1 test\ntest spec_compat::new_control_side_speaks_to_the_old_release_binary ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s\n'
EOF
    chmod 0755 "${FAKE_ROOT}/state/spec-compat-test"
}

write_ops_record() {
    local dir="$1" id="$2" kind="$3" prev="$4"
    mkdir -p "${dir}"
    python3 - "${dir}" "${id}" "${kind}" "${prev}" "${INSTALLATION_ID}" "${RESTORE_ID}" "${OWNER_ID}" "${SYSTEM_ID}" "${DATABASE_OID}" <<'PY'
import datetime, json, os, sys
out, rid, kind, prev, inst, restore, owner, system, oid = sys.argv[1:10]
now = datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z")
record = {
    "id": rid, "kind": kind, "target": "1.0.0", "previous": None if prev == "none" else prev,
    "db_identity": {"system_identifier": system, "database_oid": int(oid),
                    "installation_id": inst, "restore_generation": restore,
                    "owner_id": owner},
    "dump": None, "phase": "done", "traffic": "Admitted",
    "history": [[now, "begin"], [now, "done"]],
    "result": "Done", "workers": [],
    "details": {"migrations": [], "tables": 12, "reason": None, "warnings": [],
                "manual": [], "created_paths": [], "adopt": {}},
}
with open(os.path.join(out, rid + ".json"), "w", encoding="utf-8") as file:
    json.dump(record, file, indent=2)
    file.write("\n")
PY
}

make_site() {
    local hub="${INSTALLER_HUB_ROOT}" worker="${INSTALLER_WORKER_HOME}"
    local ops="${hub}/var/lib/canterlot/ops" rel="${hub}/opt/canterlot/hub/releases/${PREV_VERSION}"
    mkdir -p "${hub}/etc/canterlot" "${hub}/etc/canterlot/manifest" "${hub}/usr/local/bin" \
        "${hub}/opt/canterlot/ctl/${PREV_VERSION}" "${rel}/bin" \
        "${hub}/opt/canterlot/web/releases/${PREV_VERSION}/_app/immutable" \
        "${hub}/var/lib/canterlot/backups" "${hub}/var/lib/canterlot/postgres" \
        "${hub}/var/lib/canterlot/staging" "${ops}"
    cat >"${hub}/etc/canterlot/install.toml" <<EOF
format = 1
tls = "external"
origin = "${ORIGIN}"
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
    ln -sfn "releases/${PREV_VERSION}" "${hub}/opt/canterlot/hub/current"
    printf '<!doctype html>\n' >"${hub}/opt/canterlot/web/releases/${PREV_VERSION}/200.html"
    printf '{"version":"000000000000"}\n' >"${hub}/opt/canterlot/web/releases/${PREV_VERSION}/_app/version.json"
    printf '// old\n' >"${hub}/opt/canterlot/web/releases/${PREV_VERSION}/_app/immutable/old.js"
    ln -sfn "releases/${PREV_VERSION}" "${hub}/opt/canterlot/web/build"
    cat >"${hub}/opt/canterlot/ctl/${PREV_VERSION}/canterlot" <<EOF
#!/bin/sh
CANTERLOT_FAKE_ROLE=hub exec /bin/bash "${REPO_ROOT}/scripts/deploy/tests/fake-bin/canterlot" "\$@"
EOF
    chmod 0755 "${hub}/opt/canterlot/ctl/${PREV_VERSION}/canterlot"
    ln -sfn "${hub}/opt/canterlot/ctl/${PREV_VERSION}/canterlot" "${hub}/usr/local/bin/canterlot"
    write_ops_record "${ops}" "01900000-0000-7000-8000-000000000001" Adopt none
    write_ops_record "${ops}" "01900000-0000-7000-8000-000000000011" Update "1.0.0"
    printf '%s|%s|%s|%s|%s\n' "${SYSTEM_ID}" "${DATABASE_OID}" "${INSTALLATION_ID}" "${RESTORE_ID}" "${OWNER_ID}" \
        >"${FAKE_ROOT}/state/db-identity.txt"
    export INSTALLER_CTL_SHA256
    INSTALLER_CTL_SHA256="$(sha256sum "${hub}/opt/canterlot/ctl/${PREV_VERSION}/canterlot" | cut -d' ' -f1)"

    mkdir -p "${worker}/.local/opt/canterlot/releases/111111111111/bin" \
        "${worker}/.local/opt/canterlot/releases/222222222222/bin" \
        "${worker}/.config/canterlot" "${worker}/.local/state/canterlot-ctl/ops"
    write_ops_record "${worker}/.local/state/canterlot-ctl/ops" "01900000-0000-7000-8000-000000000010" Update none
    cp "${FAKE_WORKER_BIN}" "${worker}/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker"
    cp "${FAKE_WORKER_BIN}" "${worker}/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker"
    chmod 0755 "${worker}/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker" \
        "${worker}/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker"
    ln -sfn "releases/111111111111" "${worker}/.local/opt/canterlot/current"
    printf '[machine]\nname = "workstation"\nmachine_id = "00000000-0000-7000-8000-0000000000ab"\n[codex]\n[opencode]\n' \
        >"${worker}/.config/canterlot/worker.toml"
    "${worker}/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker" run \
        --config "${worker}/.config/canterlot/worker.toml" >/dev/null 2>&1 &
    printf '%s\n' "$!" >"${FAKE_ROOT}/state/unit-local-canterlot-worker.pid"
    printf '1\n' >"${FAKE_ROOT}/state/unit-local-canterlot-worker.active"
    date -u +%Y-%m-%dT%H:%M:%SZ >"${FAKE_ROOT}/state/unit-local-canterlot-worker.since"
    printf '/user.slice/fake/session.scope\n' >"${FAKE_ROOT}/state/unit-local-canterlot-worker.cgroup"
    printf 'available:0\n' >"${FAKE_ROOT}/state/installer-machine.txt"
    printf 'exec_v1\n' >"${FAKE_ROOT}/state/installer-machine-caps.txt"
    printf 'codex,opencode\n' >"${FAKE_ROOT}/state/installer-machine-harnesses.txt"
    python3 - "${FAKE_ROOT}/state/worker-status.json" "${worker}" "${PREV_VERSION}" <<'PY'
import json, sys
path, home, prev = sys.argv[1:4]
json.dump({"version": prev, "connected": True, "connected_since": "2026-01-01T00:00:00Z",
           "hub_version": prev, "executions": [
               {"id": "01900000-0000-7000-8000-0000000000aa", "attached": True,
                "supervisor_exe": home + "/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker"},
               {"id": "01900000-0000-7000-8000-0000000000bb", "attached": True,
                "supervisor_exe": home + "/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker"},
           ]}, open(path, "w", encoding="utf-8"))
PY
    cat >"${FAKE_ROOT}/state/maintenance-rpc.json" <<EOF
{"installation_id":"${INSTALLATION_ID}","restore_generation":"${RESTORE_ID}","maximum_round":0,"active":null,"last_aborted":null,"verify_count":0,"dispatch_count":0}
EOF
    : >"${FAKE_ROOT}/state/pbs-content.json"
    printf '{"version":"000000000000"}\n' >"${FAKE_ROOT}/state/container-web-version.json"
    printf '[]\n' >"${FAKE_ROOT}/state/hub-mounts.json"
    printf 'sha256:%064d\n' 0 >"${FAKE_ROOT}/state/container-hub-sha256"
    printf '%s\n' "${PREV_VERSION}" >"${FAKE_ROOT}/state/container-hub-version"
}

make_dist() {
    local dist="${FAKE_ROOT}/dist/${SOURCE_SHA12}" pub="${FAKE_ROOT}/dist/${SOURCE_SHA12}/publish"
    local work="${FAKE_ROOT}/tmp/distwork" name
    rm -rf "${dist}" "${work}"
    mkdir -p "${pub}" "${work}/hub" "${work}/worker" "${work}/ctl" "${work}/web/_app/immutable"
    for name in install.sh compose.yaml compose.grpc.yaml compose.sandbox.yaml compose.updater.yaml env.example; do
        printf 'x\n' >"${pub}/${name}"
    done
    printf 'default-src self\n' >"${pub}/canterlot-csp-${RVER}.txt"
    printf '#!/bin/sh\necho hub\n' >"${work}/hub/canterlot-hub"
    cp "${FAKE_WORKER_BIN}" "${work}/worker/canterlot-worker"
    cat >"${work}/ctl/canterlot" <<EOF
#!/bin/sh
CANTERLOT_FAKE_ROLE=worker exec "${FAKE_ROOT}/fake-bin/canterlot" "\$@"
EOF
    printf 'format=1\ncapabilities=exec_v1\nharnesses=codex opencode\n' >"${dist}/EXPECT"
    printf '<!doctype html>\n' >"${work}/web/200.html"
    printf '{"version":"%s"}\n' "${SOURCE_SHA12}" >"${work}/web/_app/version.json"
    printf '// new\n' >"${work}/web/_app/immutable/app.js"
    tar -czf "${pub}/canterlot-hub-${RVER}-x86_64-linux-gnu.tar.gz" -C "${work}/hub" canterlot-hub
    tar -czf "${pub}/canterlot-worker-${RVER}-x86_64-linux-gnu.tar.gz" -C "${work}/worker" canterlot-worker
    tar -czf "${pub}/canterlot-${RVER}-x86_64-linux.tar.gz" -C "${work}/ctl" canterlot
    tar -czf "${pub}/canterlot-web-${RVER}.tar.gz" -C "${work}/web" 200.html _app
    (
        cd "${pub}" || exit 1
        mapfile -t names < <(find . -mindepth 1 -maxdepth 1 -type f -printf '%f\n' | LC_ALL=C sort)
        sha256sum -- "${names[@]}" >SHA256SUMS
        { printf '%s\n' "${names[@]}"; printf 'SHA256SUMS\n'; } | LC_ALL=C sort >../assets.inventory
    )
    (
        cd "${dist}" || exit 1
        sha256sum EXPECT >SHA256SUMS
        for name in $(find publish -mindepth 1 -maxdepth 1 -type f -printf '%f\n' | LC_ALL=C sort); do
            printf '%s  publish/%s\n' "$(sha256sum "publish/${name}" | cut -d' ' -f1)" "${name}" >>SHA256SUMS
        done
        printf '%s  assets.inventory\n' "$(sha256sum assets.inventory | cut -d' ' -f1)" >>SHA256SUMS
    )
    DIST="${dist}"
}

run_installer() {
    local out="${FAKE_ROOT}/state/installer.out"
    IRC=0
    (cd "${WORKDIR}" && bash scripts/deploy/installer.sh "$@") >"${out}" 2>&1 || IRC=$?
    return 0
}
installer_fact() { sed -n "s/^$1=//p" "${FAKE_ROOT}/state/installer.out" | head -1; }
maintenance_state_stage() {
    python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1],encoding="utf-8")).get("stage",""))' "$1"
}
maint_calls() { grep '^maintenance ' "${FAKE_ROOT}/state/calls.log" || true; }
installer_calls() { grep '^canterlot ' "${FAKE_ROOT}/state/calls.log" || true; }
set_maint() {
    python3 - "${FAKE_ROOT}/state/maintenance-rpc.json" "$1" <<'PY'
import json, sys
path, pair = sys.argv[1:3]
value = json.load(open(path, encoding="utf-8"))
key, _, raw = pair.partition("=")
value[key] = int(raw) if raw.lstrip("-").isdigit() else (None if raw == "null" else raw)
json.dump(value, open(path, "w", encoding="utf-8"))
PY
}
maint_get() {
    python3 - "${FAKE_ROOT}/state/maintenance-rpc.json" "$1" <<'PY'
import json, sys
value = json.load(open(sys.argv[1], encoding="utf-8"))
print(value.get(sys.argv[2], ""))
PY
}
fresh_case() { setup_case "$1"; }

prepare_managed() {
    fresh_case "maint-$1"
    make_repo
    make_fake_cargo
    make_site
    make_dist
    run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
    assert_eq "${IRC}" "0" "prepare compat-build"
    COMPAT="$(installer_fact compat_sha256)"
    run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${COMPAT}"
    assert_eq "${IRC}" "0" "prepare stable"
    STABLE="$(installer_fact stable_sha256)"
    run_installer stable-payload --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
        --origin "${ORIGIN}" --compat-sha256 "${COMPAT}" --stable-sha256 "${STABLE}"
    assert_eq "${IRC}" "0" "prepare stable-payload: $(tail -2 "${FAKE_ROOT}/state/installer.out")"
    run_installer stage --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}"
    assert_eq "${IRC}" "0" "prepare stage: $(tail -2 "${FAKE_ROOT}/state/installer.out")"
}
run_window() {
    run_installer window --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
        --origin "${ORIGIN}" --compat-sha256 "${COMPAT}" --stable-sha256 "${STABLE}" "$@"
}
run_hub() {
    run_installer hub --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
        --origin "${ORIGIN}" "$@"
}

case_begin "A=1.82.0 to B=1.83.0 stays legacy without maintenance RPC"
PREV_VERSION=1.82.0 RVER=1.83.0
prepare_managed legacy
run_window --with-backup
assert_eq "${IRC}" "0" "legacy window with backup exits 0"
assert_eq "$(maint_calls | wc -l)" "0" "legacy path made no maintenance RPC call"
[ ! -e "${SESSION}/maintenance-prepare.json" ] && case_ok "legacy path has no managed state" || case_fail "unexpected managed state"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "legacy took one backup"
teardown_case
case_end

case_begin "B=1.83.0 to C=1.83.1 managed: waiting then one snapshot, pin and handoff"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed managed
set_maint prepare_waits=2
run_window --with-backup
assert_eq "${IRC}" "0" "managed window exits 0"
assert_contains "${FAKE_ROOT}/state/calls.log" "maintenance prepare_pbs_snapshot" "window used maintenance preparation"
assert_eq "$(grep -c '^maintenance open$' "${FAKE_ROOT}/state/calls.log")" "1" "one managed open across waits"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "one managed vzdump"
assert_eq "$(grep -c '^maintenance dispatch_handoff$' "${FAKE_ROOT}/state/calls.log")" "0" "window never consumes handoff"
assert_eq "$(maint_get dispatch_count)" "0" "no dispatch during window"
[ -f "${SESSION}/snapshot.json" ] && case_ok "window has snapshot record" || case_fail "no snapshot record"
[ -f "${SESSION}/maintenance-prepare.json" ] && case_ok "managed state persisted" || case_fail "no managed state"
WINDOW_SHA="$(installer_fact window_sha256)"
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "0" "managed hub exits 0"
assert_eq "$(grep -c '^maintenance dispatch_handoff$' "${FAKE_ROOT}/state/calls.log")" "1" "one dispatch"
assert_eq "$(maint_get dispatch_count)" "1" "fake hub dispatched once"
assert_eq "$(installer_calls | grep -c '^canterlot hub update ' || true)" "1" "one hub update"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "hub took no second backup"
teardown_case
case_end

case_begin "managed refusal before handoff is rc2 with no marker and no update"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed refusal
run_window --with-backup
assert_eq "${IRC}" "0" "window ready"
WINDOW_SHA="$(installer_fact window_sha256)"
set_maint verify_refused=coordinator_handoff_stale_proof
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "2" "stale pin before handoff is refusal rc2"
assert_not_contains "${FAKE_ROOT}/state/installer.out" "dispatched=yes" "no dispatch marker on refusal"
assert_eq "$(maint_get dispatch_count)" "0" "no dispatch rpc on refusal"
assert_eq "$(installer_calls | wc -l)" "0" "no hub update on refusal"
set_maint verify_refused=null
set_maint verify_lost=true
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "3" "lost verify reply is nonretryable rc3"
assert_not_contains "${FAKE_ROOT}/state/installer.out" "dispatched=yes" "no marker on lost verify"
assert_eq "$(maint_get dispatch_count)" "0" "no dispatch on lost verify"
assert_eq "$(installer_calls | wc -l)" "0" "no update on lost verify"
teardown_case
case_end

case_begin "lost reply after dispatch intent is rc3, no update, no replay or second backup"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed lost
run_window --with-backup
assert_eq "${IRC}" "0" "window ready"
WINDOW_SHA="$(installer_fact window_sha256)"
set_maint dispatch_lost_after_commit=true
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "3" "lost dispatch reply is rc3"
assert_not_contains "${FAKE_ROOT}/state/installer.out" "dispatched=yes" "no marker on lost dispatch"
assert_eq "$(installer_calls | wc -l)" "0" "no update on lost dispatch"
assert_eq "$(maint_get dispatch_count)" "1" "one dispatch attempted"
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "3" "replay after intent is nonretryable rc3"
assert_eq "$(maint_get dispatch_count)" "1" "replay sent no second dispatch"
assert_eq "$(installer_calls | wc -l)" "0" "replay sent no update"
run_window --with-backup
assert_eq "${IRC}" "2" "window retry after intent refused"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "no second backup after intent"
teardown_case
case_end

case_begin "mismatched dispatched pin is nonretryable without update"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed mismatch
run_window --with-backup
assert_eq "${IRC}" "0" "window ready"
WINDOW_SHA="$(installer_fact window_sha256)"
set_maint dispatch_mismatch=01900000-0000-7000-8000-0000000000ff
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "3" "mismatched dispatched reply is rc3"
assert_not_contains "${FAKE_ROOT}/state/installer.out" "dispatched=yes" "no marker on mismatch"
assert_eq "$(installer_calls | wc -l)" "0" "no update on mismatch"
assert_eq "$(maint_get dispatch_count)" "1" "one dispatch attempted on mismatch"
teardown_case
case_end

case_begin "job arrival during backup prevents window pin and next window reuses same pin without capture"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed churn
hook="${FAKE_ROOT}/state/churn.sh"
cat >"${hook}" <<'EOF'
set -eu
cp /usr/bin/yes "${INSTALLER_WORKER_HOME}/churn-job"
chmod 700 "${INSTALLER_WORKER_HOME}/churn-job"
setsid "${INSTALLER_WORKER_HOME}/churn-job" job-shim >/dev/null 2>&1 &
printf '%s\n' "$!" >"${FAKE_ROOT}/state/churn.pid"
EOF
chmod 755 "${hook}"
FAKE_SSH_AFTER_CMD=vzdump FAKE_SSH_AFTER_HOOK="${hook}" run_window --with-backup
assert_eq "${IRC}" "2" "job arrival during backup refuses window"
[ -f "${SESSION}/window.facts" ] && case_fail "window facts pinned despite job arrival" || case_ok "no window facts after job arrival"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "one backup before refusal"
pid="$(cat "${FAKE_ROOT}/state/churn.pid")"
[[ -n ${pid} ]] && kill "${pid}" 2>/dev/null || true
rm -f -- "${INSTALLER_WORKER_HOME}/churn-job"
run_window --with-backup
assert_eq "${IRC}" "0" "retry window reuses verified pin"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "retry did not take second backup"
assert_eq "$(grep -c '^maintenance verify_pbs_continuity$' "${FAKE_ROOT}/state/calls.log")" "1" "retry freshly verified pin"
teardown_case
case_end

case_begin "foreign activity before backup is refused with zero vzdump and no second prepare"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed foreign
cp /usr/bin/yes "${INSTALLER_WORKER_HOME}/churn-job"
chmod 700 "${INSTALLER_WORKER_HOME}/churn-job"
setsid "${INSTALLER_WORKER_HOME}/churn-job" supervise "${INSTALLER_WORKER_HOME}/data/executions/01900000-0000-7000-8000-0000000000ff" >/dev/null 2>&1 &
foreign_pid=$!
run_window --with-backup
assert_eq "${IRC}" "2" "foreign supervisor before backup refuses window"
[ -f "${SESSION}/window.facts" ] && case_fail "window facts pinned despite foreign activity" || case_ok "no window facts with foreign activity"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "0" "foreign activity took zero vzdump"
assert_eq "$(grep -c '^maintenance open$' "${FAKE_ROOT}/state/calls.log")" "1" "admission closed before local guard"
kill "${foreign_pid}" 2>/dev/null || true
rm -f -- "${INSTALLER_WORKER_HOME}/churn-job"
run_window --with-backup
assert_eq "${IRC}" "0" "retry after foreign activity exits 0"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "retry captured exactly once"
assert_eq "$(grep -c '^maintenance open$' "${FAKE_ROOT}/state/calls.log")" "1" "retry did not reopen admission"
teardown_case
case_end

case_begin "split-style distinct window dirs reuse one carrier pin without second capture"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed split-windows
maint="${FAKE_ROOT}/state/maintenance"
win2="${FAKE_ROOT}/state/window2"
mkdir -m 700 "${maint}"
mkdir -m 700 "${win2}"
for name in stable.facts preflight.facts spec-compat.facts spec-compat.bin payload.manifest; do
    cp -p "${SESSION}/${name}" "${win2}/"
done
run_installer window --with-backup --session "${SESSION}" --maintenance-dir "${maint}" --dist "${DIST}"     --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"     --compat-sha256 "${COMPAT}" --stable-sha256 "${STABLE}"
assert_eq "${IRC}" "0" "first split-style window exits 0"
sha1="$(installer_fact window_sha256)"
[[ ${sha1} =~ ^[0-9a-f]{64}$ ]] && case_ok "first window SHA is pinned" || case_fail "first window SHA missing"
run_installer window --with-backup --session "${win2}" --maintenance-dir "${maint}" --previous-window "${SESSION}"     --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"     --compat-sha256 "${COMPAT}" --stable-sha256 "${STABLE}"
assert_eq "${IRC}" "0" "second distinct window exits 0"
sha2="$(installer_fact window_sha256)"
[[ ${sha2} =~ ^[0-9a-f]{64}$ ]] && case_ok "second window SHA is pinned" || case_fail "second window SHA missing"
assert_eq "$(sha256sum "${SESSION}/window.facts" | cut -d' ' -f1)" "${sha1}" "first window facts hash matches"
assert_eq "$(sha256sum "${win2}/window.facts" | cut -d' ' -f1)" "${sha2}" "second window facts hash matches"
cmp -s "${SESSION}/snapshot.json" "${win2}/snapshot.json" && case_ok "both windows share exact snapshot record" || case_fail "snapshot records differ"
assert_eq "$(grep -c '^maintenance open$' "${FAKE_ROOT}/state/calls.log")" "1" "one managed operation across windows"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "one capture across windows"
assert_eq "$(grep -c '^maintenance verify_pbs_continuity$' "${FAKE_ROOT}/state/calls.log")" "1" "new window re-verified continuity"
run_installer hub --session "${win2}" --maintenance-dir "${maint}" --window-sha256 "${sha2}"     --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
assert_eq "${IRC}" "0" "second window hands off once"
assert_eq "$(maint_get dispatch_count)" "1" "split-style handoff dispatched once"
assert_eq "$(installer_calls | grep -c '^canterlot hub update ' || true)" "1" "split-style hub update once"
teardown_case
case_end

case_begin "interruption between hub and carrier worker keeps the hold without a reconcile or second dispatch"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed hub-before-worker
run_window --with-backup
assert_eq "${IRC}" "0" "window ready"
WINDOW_SHA="$(installer_fact window_sha256)"
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "0" "managed hub update exits 0"
assert_eq "$(maint_get dispatch_count)" "1" "one dispatch after the hub update"
HUB_RECORD="$(installer_fact hub_record)"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${FAKE_ROOT}/state/calls.log")" "0" "hub update alone never reconciles the hold"
state_hash="$(sha256sum "${SESSION}/maintenance-prepare.json" | cut -d' ' -f1)"
run_installer reconcile --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}" --hub-record "${HUB_RECORD}"
[ "${IRC}" != "0" ] && case_ok "reconcile refuses while the carrier worker is not verified" || case_fail "reconcile succeeded before the worker update"
assert_eq "$(grep -c '^maintenance reconcile_handoff$' "${FAKE_ROOT}/state/calls.log")" "0" "no reconcile RPC before the worker is verified"
assert_eq "$(maint_get dispatch_count)" "1" "no second dispatch"
assert_eq "$(maintenance_state_stage "${SESSION}/maintenance-prepare.json")" "handoff_dispatched" "the hold stays at handoff dispatch"
assert_eq "$(sha256sum "${SESSION}/maintenance-prepare.json" | cut -d' ' -f1)" "${state_hash}" "the local hold evidence is unchanged"
teardown_case
case_end

case_begin "status already at handoff intent and competing dispatch are uncertain, never retryable"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed intent-status
run_window --with-backup
assert_eq "${IRC}" "0" "window ready"
WINDOW_SHA="$(installer_fact window_sha256)"
python3 - "${FAKE_ROOT}/state/maintenance-rpc.json" <<'PY'
import json, sys
path = sys.argv[1]
value = json.load(open(path, encoding="utf-8"))
value["active"]["phase"] = "handoff_intent"
json.dump(value, open(path, "w", encoding="utf-8"))
PY
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "3" "existing hub handoff intent is uncertain rc3"
assert_not_contains "${FAKE_ROOT}/state/installer.out" "dispatched=yes" "no dispatch marker on intent status"
assert_eq "$(maint_get dispatch_count)" "0" "intent status sends no dispatch"
assert_eq "$(installer_calls | wc -l)" "0" "intent status sends no update"
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "3" "replay intent status stays uncertain rc3"
assert_eq "$(maint_get dispatch_count)" "0" "replay intent status sends no dispatch"
assert_eq "$(installer_calls | wc -l)" "0" "replay intent status sends no update"
teardown_case
case_end

case_begin "competing handoff refusal is uncertain with no update or second dispatch"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed competing
run_window --with-backup
assert_eq "${IRC}" "0" "window ready"
WINDOW_SHA="$(installer_fact window_sha256)"
set_maint verify_refused=coordinator_handoff_intent_recorded
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "3" "verify handoff-intent refusal is uncertain rc3"
assert_not_contains "${FAKE_ROOT}/state/installer.out" "dispatched=yes" "no marker on competing refusal"
assert_eq "$(maint_get dispatch_count)" "0" "competing verify refusal sends no dispatch"
assert_eq "$(installer_calls | wc -l)" "0" "competing verify refusal sends no update"
set_maint verify_refused=null
set_maint dispatch_refused=coordinator_handoff_intent_recorded
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "3" "dispatch intent-recorded refusal is uncertain rc3"
assert_eq "$(maint_get dispatch_count)" "1" "one dispatch attempted"
assert_eq "$(installer_calls | wc -l)" "0" "dispatch refusal sends no update"
run_hub --window-sha256 "${WINDOW_SHA}"
assert_eq "${IRC}" "3" "replay after intent refusal stays uncertain rc3"
assert_eq "$(maint_get dispatch_count)" "1" "replay after intent refusal sends no second dispatch"
assert_eq "$(installer_calls | wc -l)" "0" "replay after intent refusal sends no update"
teardown_case
case_end

case_begin "competing handoff holding the session lock is uncertain and mutates nothing"
PREV_VERSION=1.83.0 RVER=1.83.1
prepare_managed lock-busy
run_window --with-backup
assert_eq "${IRC}" "0" "window ready"
WINDOW_SHA="$(installer_fact window_sha256)"
state_hash="$(sha256sum "${SESSION}/maintenance-prepare.json" | cut -d' ' -f1)"
snapshot_hash="$(sha256sum "${SESSION}/snapshot.json" | cut -d' ' -f1)"
window_hash="$(sha256sum "${SESSION}/window.facts" | cut -d' ' -f1)"
maint_before="$(maint_calls | wc -l)"
lock_file="${SESSION}/.maintenance-prepare.lock"
exec 9>>"${lock_file}"
flock -x 9
run_hub --window-sha256 "${WINDOW_SHA}"
exec 9>&-
assert_eq "${IRC}" "3" "locked competing handoff is uncertain rc3"
assert_not_contains "${FAKE_ROOT}/state/installer.out" "dispatched=yes" "no dispatch marker while lock held"
assert_not_contains "${FAKE_ROOT}/state/installer.out" "REFUSED:" "locked handoff is not a retryable refusal"
assert_eq "$(maint_get dispatch_count)" "0" "locked handoff sends no dispatch"
assert_eq "$(installer_calls | wc -l)" "0" "locked handoff sends no update"
assert_eq "$(sha256sum "${SESSION}/maintenance-prepare.json" | cut -d' ' -f1)" "${state_hash}" "locked handoff does not mutate maintenance state"
assert_eq "$(sha256sum "${SESSION}/snapshot.json" | cut -d' ' -f1)" "${snapshot_hash}" "locked handoff does not mutate snapshot"
assert_eq "$(sha256sum "${SESSION}/window.facts" | cut -d' ' -f1)" "${window_hash}" "locked handoff does not mutate window facts"
assert_eq "$(maint_calls | wc -l)" "${maint_before}" "locked handoff sends no maintenance RPC"
teardown_case
case_end

if [ "${FAIL_COUNT}" = "0" ]; then
    printf 'PASS: maintenance handoff cases\n'
else
    printf 'FAIL: %s maintenance handoff check(s) failed\n' "${FAIL_COUNT}" >&2
fi
[ "${FAIL_COUNT}" = "0" ]
