#!/usr/bin/env bash
# Стенд новой ветки установки: compat-build, stable, stable-payload и window.
# Синтетический хост в FAKE_ROOT, подменённые ssh/docker/psql, фейковый cargo,
# который отдаёт один Cargo JSON с исполняемым тестом. Настоящие cargo, ssh,
# docker и systemctl не запускаются.
# shellcheck disable=SC2015 # assert pattern: both branches always exit 0
HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${HARNESS_DIR}/../../.." && pwd)"
# shellcheck source-path=SCRIPTDIR
# shellcheck source=lib-harness.sh
# shellcheck disable=SC1091 # общая обвязка лежит рядом и не входит в этот файл
source "${HARNESS_DIR}/lib-harness.sh"
unset -f cargo

ORIGIN="https://hub.canterlot.test"
INSTALLATION_ID="00000000-0000-7000-8000-000000000001"
RESTORE_ID="00000000-0000-7000-8000-000000000002"
OWNER_ID="00000000-0000-7000-8000-000000000003"
SYSTEM_ID="7000000000000000001"
DATABASE_OID=16384
SOURCE_SHA=""
SOURCE_SHA12=""
RVER="1.1.0"
SESSION=""
WORKDIR=""

# Запись Adopt: тот же набор полей, что пишет canterlot-ctl.
write_adopt() {
    local dir="$1"
    mkdir -p "${dir}"
    python3 - "${dir}" "${INSTALLATION_ID}" "${RESTORE_ID}" "${OWNER_ID}" "${SYSTEM_ID}" "${DATABASE_OID}" <<'PY'
import datetime, json, os, sys
out, installation, restore, owner, system, oid = sys.argv[1:7]
now = datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z")
record = {
    "id": "01900000-0000-7000-8000-000000000001",
    "kind": "Adopt",
    "target": "1.0.0",
    "previous": None,
    "db_identity": {
        "system_identifier": system,
        "database_oid": int(oid),
        "installation_id": installation,
        "restore_generation": restore,
        "owner_id": owner,
    },
    "dump": None,
    "phase": "done",
    "traffic": "Admitted",
    "history": [[now, "begin"], [now, "done"]],
    "result": "Done",
    "workers": [],
    "details": {"migrations": [], "tables": 12, "reason": None, "warnings": [], "manual": [], "created_paths": [], "adopt": {}},
}
with open(os.path.join(out, record["id"] + ".json"), "w", encoding="utf-8") as file:
    json.dump(record, file, indent=2)
    file.write("\n")
PY
}

# Запись прежней операции воркера: стабильный снимок обязан её закрепить, а свежее
# чтение — увидеть её исчезновение, а не старый наложенный файл.
write_worker_record() {
    local dir="$1"
    mkdir -p "${dir}"
    python3 - "${dir}" <<'PY'
import datetime, json, os, sys
out = sys.argv[1]
now = datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z")
record = {
    "id": "01900000-0000-7000-8000-000000000010",
    "kind": "Update",
    "target": "1.0.0",
    "previous": None,
    "db_identity": None,
    "dump": None,
    "phase": "done",
    "traffic": "Admitted",
    "history": [[now, "begin"], [now, "done"]],
    "result": "Done",
    "workers": [],
    "details": {"migrations": [], "tables": 12, "reason": None, "warnings": [], "manual": [], "created_paths": [], "adopt": {}},
}
with open(os.path.join(out, record["id"] + ".json"), "w", encoding="utf-8") as file:
    json.dump(record, file, indent=2)
    file.write("\n")
PY
}

# Прежняя успешная операция хаба: нужна, чтобы удаление одной записи во время PBS
# оставляло читаемый набор, но меняло его отпечаток.
write_hub_record() {
    local dir="$1"
    mkdir -p "${dir}"
    python3 - "${dir}" "${INSTALLATION_ID}" "${RESTORE_ID}" "${OWNER_ID}" "${SYSTEM_ID}" "${DATABASE_OID}" <<'PY'
import datetime, json, os, sys
out, installation, restore, owner, system, oid = sys.argv[1:7]
now = datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z")
record = {
    "id": "01900000-0000-7000-8000-000000000011",
    "kind": "Update",
    "target": "1.0.0",
    "previous": None,
    "db_identity": {
        "system_identifier": system,
        "database_oid": int(oid),
        "installation_id": installation,
        "restore_generation": restore,
        "owner_id": owner,
    },
    "dump": None,
    "phase": "done",
    "traffic": "Admitted",
    "history": [[now, "begin"], [now, "done"]],
    "result": "Done",
    "workers": [],
    "details": {"migrations": [], "tables": 12, "reason": None, "warnings": [], "manual": [], "created_paths": [], "adopt": {}},
}
with open(os.path.join(out, record["id"] + ".json"), "w", encoding="utf-8") as file:
    json.dump(record, file, indent=2)
    file.write("\n")
PY
}

make_repo() {
    WORKDIR="${FAKE_ROOT}/repo"
    mkdir -p "${WORKDIR}/scripts/deploy" "${WORKDIR}/crates/canterlot-worker/tests/it"
    cp "${REPO_ROOT}/scripts/deploy/installer.sh" "${REPO_ROOT}/scripts/deploy/installer-maintenance.py" "${REPO_ROOT}/scripts/deploy/installer-evidence.py" \
        "${REPO_ROOT}/scripts/deploy/installer-payload.py" "${REPO_ROOT}/scripts/deploy/expectations.py" \
        "${REPO_ROOT}/scripts/deploy/deploy.conf" "${REPO_ROOT}/scripts/deploy/lib.sh" \
        "${REPO_ROOT}/scripts/deploy/traps.sh" "${WORKDIR}/scripts/deploy/"
    chmod +x "${WORKDIR}"/scripts/deploy/installer*.py
    (
        cd "${WORKDIR}" || exit 1
        export GIT_CONFIG_GLOBAL="${FAKE_ROOT}/gitconfig" GIT_CONFIG_NOSYSTEM=1
        git config --file "${GIT_CONFIG_GLOBAL}" user.name Fixture
        git config --file "${GIT_CONFIG_GLOBAL}" user.email fixture@canterlot.invalid
        git init -q
        git add -A
        git commit -q -m "Начало"
    )
    SOURCE_SHA="$(GIT_CONFIG_GLOBAL="${FAKE_ROOT}/gitconfig" GIT_CONFIG_NOSYSTEM=1 git -C "${WORKDIR}" rev-parse HEAD)"
    SOURCE_SHA12="${SOURCE_SHA:0:12}"
    SESSION="${FAKE_ROOT}/state/session"
}

make_fake_cargo() {
    cat >"${FAKE_ROOT}/fake-bin/cargo" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
printf 'cargo %s\n' "$*" >>"${FAKE_ROOT}/state/calls.log"
mode="$(cat "${FAKE_ROOT}/state/cargo-mode" 2>/dev/null || echo single)"
case " $* " in
    *" --no-run "*) ;;
    *) echo "fake-cargo: only --no-run is allowed" >&2; exit 91 ;;
esac
case "${mode}" in
    none) printf '{"reason":"compiler-artifact","target":{"kind":["test"],"name":"it"},"executable":null}\n' ;;
    two)
        printf '{"reason":"compiler-artifact","target":{"kind":["test"],"name":"it"},"executable":"%s/state/spec-compat-test"}\n' "${FAKE_ROOT}"
        printf '{"reason":"compiler-artifact","target":{"kind":["test"],"name":"it"},"executable":"%s/state/spec-compat-test-2"}\n' "${FAKE_ROOT}"
        ;;
    bad) printf 'not json\n' ;;
    *) printf '{"reason":"compiler-artifact","target":{"kind":["test"],"name":"it"},"executable":"%s/state/spec-compat-test"}\n' "${FAKE_ROOT}" ;;
esac
SH
    chmod 0755 "${FAKE_ROOT}/fake-bin/cargo"
    cat >"${FAKE_ROOT}/state/spec-compat-test" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
mode="$(cat "${FAKE_ROOT}/state/compat-mode" 2>/dev/null || echo ok)"
case " $* " in
    *" --list "*)
        printf 'spec_compat::new_control_side_speaks_to_the_old_release_binary: test\n'
        exit 0 ;;
esac
[ -n "${CANTERLOT_OLD_RELEASE_BIN:-}" ] || { echo "old release binary is not set" >&2; exit 21; }
case "${mode}" in
    skip)
        printf 'running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s\n'
        exit 0 ;;
    ignore)
        printf 'running 1 test\ntest spec_compat::new_control_side_speaks_to_the_old_release_binary ... ignored\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n'
        exit 0 ;;
    fail) echo "compat failure (fixture)" >&2; exit 1 ;;
esac
printf 'compat %s\n' "${CANTERLOT_OLD_RELEASE_BIN}" >>"${FAKE_ROOT}/state/calls.log"
printf 'running 1 test\ntest spec_compat::new_control_side_speaks_to_the_old_release_binary ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n'
SH
    chmod 0755 "${FAKE_ROOT}/state/spec-compat-test"
    cp "${FAKE_ROOT}/state/spec-compat-test" "${FAKE_ROOT}/state/spec-compat-test-2"
}

make_site() {
    local hub="${INSTALLER_HUB_ROOT}" worker="${INSTALLER_WORKER_HOME}"
    local ops="${hub}/var/lib/canterlot/ops" rel="${hub}/opt/canterlot/hub/releases/1.0.0"
    mkdir -p "${hub}/etc/canterlot" "${hub}/etc/canterlot/manifest" "${hub}/usr/local/bin" \
        "${hub}/opt/canterlot/ctl/1.0.0" "${rel}/bin" "${hub}/opt/canterlot/web/releases/1.0.0/_app/immutable" \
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
    ln -sfn releases/1.0.0 "${hub}/opt/canterlot/hub/current"
    printf '<!doctype html>\n' >"${hub}/opt/canterlot/web/releases/1.0.0/200.html"
    printf '{"version":"111111111111"}\n' >"${hub}/opt/canterlot/web/releases/1.0.0/_app/version.json"
    printf '// old\n' >"${hub}/opt/canterlot/web/releases/1.0.0/_app/old.js"
    printf '// old chunk\n' >"${hub}/opt/canterlot/web/releases/1.0.0/_app/immutable/old.js"
    ln -sfn releases/1.0.0 "${hub}/opt/canterlot/web/build"
    # Установленная утилита — подмена canterlot: успешное обновление хаба пишет
    # настоящую запись операции и раскладку, которую затем проверяет драйвер.
    cat >"${hub}/opt/canterlot/ctl/1.0.0/canterlot" <<SH
#!/bin/sh
CANTERLOT_FAKE_ROLE=hub exec /bin/bash "${REPO_ROOT}/scripts/deploy/tests/fake-bin/canterlot" "\$@"
SH
    chmod 0755 "${hub}/opt/canterlot/ctl/1.0.0/canterlot"
    ln -sfn "${hub}/opt/canterlot/ctl/1.0.0/canterlot" "${hub}/usr/local/bin/canterlot"
    write_adopt "${ops}"
    write_hub_record "${ops}"
    printf '%s|%s|%s|%s|%s\n' "${SYSTEM_ID}" "${DATABASE_OID}" "${INSTALLATION_ID}" "${RESTORE_ID}" "${OWNER_ID}" \
        >"${FAKE_ROOT}/state/db-identity.txt"
    export INSTALLER_CTL_SHA256
    INSTALLER_CTL_SHA256="$(sha256sum "${hub}/opt/canterlot/ctl/1.0.0/canterlot" | cut -d' ' -f1)"

    mkdir -p "${worker}/.local/opt/canterlot/releases/111111111111/bin" \
        "${worker}/.local/opt/canterlot/releases/222222222222/bin" \
        "${worker}/.config/canterlot" "${worker}/.local/state/canterlot-ctl/ops"
    write_worker_record "${worker}/.local/state/canterlot-ctl/ops"
    cp "${FAKE_WORKER_BIN}" "${worker}/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker"
    cp "${FAKE_WORKER_BIN}" "${worker}/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker"
    chmod 0755 "${worker}/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker" \
        "${worker}/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker"
    ln -sfn "releases/111111111111" "${worker}/.local/opt/canterlot/current"
    printf '[machine]\nname = "workstation"\nmachine_id = "00000000-0000-7000-8000-0000000000ab"\n[codex]\n[opencode]\n' \
        >"${worker}/.config/canterlot/worker.toml"
    # Управляющая служба воркера: живой MainPID из выбранного релиза, KillMode=process
    # и живой журнал. Окно обязано проверить это до фиксации набора исполнений.
    "${worker}/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker" run \
        --config "${worker}/.config/canterlot/worker.toml" >/dev/null 2>&1 &
    printf '%s\n' "$!" >"${FAKE_ROOT}/state/unit-local-canterlot-worker.pid"
    printf '1\n' >"${FAKE_ROOT}/state/unit-local-canterlot-worker.active"
    date -u +%Y-%m-%dT%H:%M:%SZ >"${FAKE_ROOT}/state/unit-local-canterlot-worker.since"
    printf '/user.slice/fake/session.scope\n' >"${FAKE_ROOT}/state/unit-local-canterlot-worker.cgroup"
    printf 'available:0\n' >"${FAKE_ROOT}/state/installer-machine.txt"
    printf 'exec_v1\n' >"${FAKE_ROOT}/state/installer-machine-caps.txt"
    printf 'codex,opencode\n' >"${FAKE_ROOT}/state/installer-machine-harnesses.txt"
    python3 - "${FAKE_ROOT}/state/worker-status.json" "${worker}" <<'PY'
import json, sys
path, home = sys.argv[1:3]
status = {
    "version": "1.0.0",
    "connected": True,
    "connected_since": "2026-01-01T00:00:00Z",
    "hub_version": "1.0.0",
    "executions": [
        {"id": "01900000-0000-7000-8000-0000000000aa", "attached": True,
         "supervisor_exe": home + "/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker"},
        {"id": "01900000-0000-7000-8000-0000000000bb", "attached": True,
         "supervisor_exe": home + "/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker"},
        {"id": "01900000-0000-7000-8000-0000000000cc", "attached": True,
         "supervisor_exe": home + "/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker"},
    ],
}
json.dump(status, open(path, "w", encoding="utf-8"))
PY
}

make_dist() {
    local dist="${FAKE_ROOT}/dist/${SOURCE_SHA12}" pub="${FAKE_ROOT}/dist/${SOURCE_SHA12}/publish"
    local work="${FAKE_ROOT}/tmp/distwork"
    rm -rf "${dist}" "${work}"
    mkdir -p "${pub}" "${work}/hub" "${work}/worker" "${work}/ctl" "${work}/web/_app/immutable"
    printf '#!/bin/sh\necho install\n' >"${pub}/install.sh"
    printf 'default-src self\n' >"${pub}/canterlot-csp-${RVER}.txt"
    printf 'env\n' >"${pub}/env.example"
    printf 'compose\n' >"${pub}/compose.yaml"
    printf 'compose\n' >"${pub}/compose.grpc.yaml"
    printf 'compose\n' >"${pub}/compose.sandbox.yaml"
    printf 'compose\n' >"${pub}/compose.updater.yaml"
    printf '#!/bin/sh\necho hub\n' >"${work}/hub/canterlot-hub"
    cp "$FAKE_WORKER_BIN" "${work}/worker/canterlot-worker"
    cat >"${work}/ctl/canterlot" <<'SH'
#!/bin/sh
CANTERLOT_FAKE_ROLE=worker exec "$FAKE_ROOT/fake-bin/canterlot" "$@"
SH
    printf 'format=1\ncapabilities=exec_v1\nharnesses=codex opencode\n' >"$dist/EXPECT"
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
        cd "${FAKE_ROOT}/dist/${SOURCE_SHA12}" || exit 1
        sha256sum EXPECT >SHA256SUMS
        for name in $(find publish -mindepth 1 -maxdepth 1 -type f -printf '%f\n' | LC_ALL=C sort); do
            printf '%s  publish/%s\n' "$(sha256sum "publish/${name}" | cut -d' ' -f1)" "${name}" >>SHA256SUMS
        done
        printf '%s  assets.inventory\n' "$(sha256sum assets.inventory | cut -d' ' -f1)" >>SHA256SUMS
    )
    DIST="${FAKE_ROOT}/dist/${SOURCE_SHA12}"
}

run_installer() {
    local out="${FAKE_ROOT}/state/installer.out"
    IRC=0
    (cd "${WORKDIR}" && bash scripts/deploy/installer.sh "$@") >"${out}" 2>&1 || IRC=$?
    return 0
}
installer_out() { cat "${FAKE_ROOT}/state/installer.out"; }
installer_fact() { sed -n "s/^$1=//p" "${FAKE_ROOT}/state/installer.out" | head -1; }
calls() { cat "${FAKE_ROOT}/state/calls.log"; }
installer_calls() { grep '^canterlot ' "${FAKE_ROOT}/state/calls.log" || true; }
cargo_calls() { grep -c '^cargo ' "${FAKE_ROOT}/state/calls.log" || true; }
compat_runs() { grep -c '^compat ' "${FAKE_ROOT}/state/calls.log" || true; }

fresh_case() {
    setup_case "installer-window-$1"
    make_repo
    make_fake_cargo
    make_site
}

# --- pbs-state ------------------------------------------------------------------------

case_begin "pbs-state requires the exact canonical archive, storage and CT when volid is known"
setup_case pbs-state
PBS_FILE="${FAKE_ROOT}/state/pbs.json"
pbs_state() {
    PBRC=0
    python3 -I "${REPO_ROOT}/scripts/deploy/installer-evidence.py" pbs-state --file "${PBS_FILE}" \
        --started 1000 --vmid 101 --storage backup_storage "$@" >"${FAKE_ROOT}/state/pbs.out" 2>&1 || PBRC=$?
    if ((PBRC != 0)); then case_fail "pbs-state exited ${PBRC}: $(cat "${FAKE_ROOT}/state/pbs.out")"; fi
}
pbs_value() { sed -n "s/^pbs_state=//p" "${FAKE_ROOT}/state/pbs.out" | head -1; }
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":2000,"volid":"backup_storage:backup/ct/101/right","notes":"pre-new","verification":{"state":"ok"}},
 {"vmid":101,"ctime":2000,"volid":"backup_storage:backup/ct/101/other","notes":"pre-new","verification":{"state":"ok"}}]
EOF
pbs_state --volid ct/101/missing --notes pre-new
assert_eq "$(pbs_value)" "missing" "a note match alone does not prove the named archive"
pbs_state --volid ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "ok" "a bare canonical archive matches the real storage form"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":2000,"volid":"other:backup/ct/101/right","notes":"pre-new","verification":{"state":"ok"}}]
EOF
pbs_state --volid backup_storage:backup/ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "missing" "a snapshot in another storage is not accepted"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":2000,"volid":"backup_storage:backup/ct/101/right-extra","notes":"pre-new","verification":{"state":"ok"}}]
EOF
pbs_state --volid backup_storage:backup/ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "missing" "a same-suffix longer path is not the named archive"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":2000,"volid":"backup_storage:foo/ct/101/right","notes":"pre-new","verification":{"state":"ok"}}]
EOF
pbs_state --volid backup_storage:backup/ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "missing" "a wrong prefix inside the same storage is not accepted"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":2000,"volid":"backup_storage:ct/101/right","notes":"pre-new","verification":{"state":"ok"}}]
EOF
pbs_state --volid ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "ok" "the legacy storage:ct archive form still matches"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":2000,"volid":"backup_storage:backup/ct/102/right","notes":"pre-new","verification":{"state":"ok"}}]
EOF
pbs_state --volid backup_storage:backup/ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "missing" "another CT archive is not accepted"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":102,"ctime":2000,"volid":"backup_storage:backup/ct/101/right","notes":"pre-new","verification":{"state":"ok"}}]
EOF
pbs_state --volid backup_storage:backup/ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "failed" "a row for another CT with the same archive is refused"
pbs_state --volid backup_storage:foo
assert_eq "$(pbs_value)" "failed" "a malformed named archive is refused instead of falling back to notes"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":100,"volid":"backup_storage:backup/ct/101/right","notes":"pre-new","verification":{"state":"ok"}}]
EOF
pbs_state --volid backup_storage:backup/ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "missing" "an old snapshot is not fresh"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":2000,"volid":"backup_storage:backup/ct/101/right","notes":"pre-new","verification":{"state":"failed"}}]
EOF
pbs_state --volid backup_storage:backup/ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "failed" "a failed verification is refused"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":2000,"volid":"backup_storage:backup/ct/101/right","notes":"pre-new","verification":{"state":"pending"}}]
EOF
pbs_state --volid backup_storage:backup/ct/101/right --notes pre-new
assert_eq "$(pbs_value)" "pending" "a pending verification is neither success nor failure"
cat >"${PBS_FILE}" <<'EOF'
[{"vmid":101,"ctime":2000,"volid":"backup_storage:backup/ct/101/right","notes":"pre-new","verification":{"state":"ok"}}]
EOF
pbs_state --notes pre-new
assert_eq "$(pbs_value)" "ok" "a legacy note-only record still works when no volid was named"
teardown_case
case_end

# --- compat-build ---------------------------------------------------------------------

case_begin "compat-build pins exactly one Cargo test executable and repeats without cargo"
fresh_case compat
run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
assert_eq "${IRC}" "0" "compat-build exits 0"
hash="$(installer_fact compat_sha256)"
[[ ${hash} =~ ^[0-9a-f]{64}$ ]] && case_ok "compat_sha256 is a sha256" || case_fail "compat_sha256 [${hash}]"
assert_eq "$(sha256sum "${SESSION}/spec-compat.bin" | cut -d' ' -f1)" "${hash}" "the pinned binary matches the hash"
assert_eq "$(installer_fact compat_test)" "spec_compat::new_control_side_speaks_to_the_old_release_binary" "the single test is pinned"
assert_eq "$(cargo_calls)" "1" "cargo ran once"
run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
assert_eq "${IRC}" "0" "a repeat exits 0"
assert_eq "$(installer_fact compat_sha256)" "${hash}" "a repeat returns the same hash"
assert_eq "$(cargo_calls)" "1" "a repeat does not rebuild"
printf 'tampered\n' >>"${SESSION}/spec-compat.bin"
run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "a changed pinned binary is refused"
assert_eq "$(cargo_calls)" "1" "a changed pin is not silently rebuilt"
teardown_case
case_end

case_begin "compat-build refuses a tree that is not the named HEAD"
fresh_case dirty
printf 'changed\n' >>"${WORKDIR}/scripts/deploy/installer.sh"
run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "a dirty tracked tree is refused"
assert_eq "$(cargo_calls)" "0" "cargo did not run"
teardown_case
case_end

case_begin "compat-build refuses an absent, duplicated or malformed executable"
for mode in none two bad; do
    fresh_case "cargo-${mode}"
    printf '%s\n' "${mode}" >"${FAKE_ROOT}/state/cargo-mode"
    run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
    assert_eq "${IRC}" "2" "${mode}: refused"
    [ ! -f "${SESSION}/spec-compat.bin" ] && case_ok "${mode}: no binary pinned" || case_fail "${mode}: a binary was pinned"
    teardown_case
done
case_end

case_begin "compat-build refuses an untracked tree"
fresh_case compat-untracked
printf 'extra\n' >"${WORKDIR}/untracked.txt"
run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "an untracked file is refused"
assert_eq "$(cargo_calls)" "0" "cargo did not run"
teardown_case
case_end

case_begin "compat evidence is a private regular file from the current HEAD"
fresh_case compat-security
run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
compat="$(installer_fact compat_sha256)"
mv "${SESSION}/spec-compat.facts" "${SESSION}/spec-compat.facts.real"
ln -s spec-compat.facts.real "${SESSION}/spec-compat.facts"
run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${compat}"
assert_eq "${IRC}" "2" "a symlinked facts file is refused"
rm -f "${SESSION}/spec-compat.facts"
mv "${SESSION}/spec-compat.facts.real" "${SESSION}/spec-compat.facts"
chmod 0644 "${SESSION}/spec-compat.facts"
run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${compat}"
assert_eq "${IRC}" "2" "facts readable by group or others are refused"
chmod 0600 "${SESSION}/spec-compat.facts"
chmod 0755 "${SESSION}/spec-compat.bin"
run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${compat}"
assert_eq "${IRC}" "2" "a binary readable by group or others is refused"
chmod 0700 "${SESSION}/spec-compat.bin"
GIT_CONFIG_GLOBAL="${FAKE_ROOT}/gitconfig" GIT_CONFIG_NOSYSTEM=1 \
    git -C "${WORKDIR}" commit -q --allow-empty -m "Другой коммит"
run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${compat}"
assert_eq "${IRC}" "2" "a pinned test from another HEAD is refused"
teardown_case
case_end

# --- stable ---------------------------------------------------------------------------

case_begin "stable snapshots the host, operations, DB and every current supervisor without cargo"
fresh_case stable
run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
compat="$(installer_fact compat_sha256)"
run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${compat}"
assert_eq "${IRC}" "0" "stable exits 0"
stable="$(installer_fact stable_sha256)"
assert_eq "${stable}" "$(sha256sum "${SESSION}/stable.facts" | cut -d' ' -f1)" "stable_sha256 is the facts hash"
assert_contains "${SESSION}/stable.facts" "hub_previous=1.0.0" "the live hub version is pinned"
assert_contains "${SESSION}/stable.facts" "worker_previous_link=releases/111111111111" "the worker current link is pinned"
assert_contains "${SESSION}/stable.facts" "ops_digest=" "the hub operation digest is pinned"
assert_contains "${SESSION}/stable.facts" "db_identity=ok" "the live database identity is checked"
[ ! -f "${SESSION}/worker-executions.json" ] && case_ok "stable writes no live execution snapshot" || case_fail "stable wrote worker-executions.json"
assert_eq "$(cargo_calls)" "1" "stable used the pinned test, not cargo"
assert_eq "$(compat_runs)" "2" "compat ran against each distinct supervisor binary"
inode="$(stat -c %i "${SESSION}/stable.facts")"
run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${compat}"
assert_eq "${IRC}" "0" "a repeat exits 0"
assert_eq "$(installer_fact stable_sha256)" "${stable}" "a repeat returns the same stable hash"
assert_eq "$(stat -c %i "${SESSION}/stable.facts")" "${inode}" "the stable snapshot was not rewritten"
ln -sfn releases/1.0.0 "${INSTALLER_HUB_ROOT}/opt/canterlot/hub/current"
printf '{"version":"deadbeefdead"}\n' >"${INSTALLER_HUB_ROOT}/opt/canterlot/web/releases/1.0.0/_app/version.json"
run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${compat}"
assert_eq "${IRC}" "2" "a changed host is refused"
teardown_case
case_end

case_begin "stable still checks the current worker when there are no live executions"
fresh_case stable-empty
python3 - "${FAKE_ROOT}/state/worker-status.json" <<'PY'
import json, sys
path = sys.argv[1]
status = json.load(open(path, encoding="utf-8"))
status["executions"] = []
json.dump(status, open(path, "w", encoding="utf-8"))
PY
run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
compat="$(installer_fact compat_sha256)"
run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${compat}"
assert_eq "${IRC}" "0" "stable exits 0"
assert_eq "$(compat_runs)" "1" "the current worker binary is always checked"
teardown_case
case_end

# --- stable-payload and standard verify/stage ------------------------------------------

case_begin "stable-payload pins the payload once and standard verify and stage use the same session"
fresh_case payload
make_dist
run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
compat="$(installer_fact compat_sha256)"
run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${compat}"
stable="$(installer_fact stable_sha256)"
run_installer stable-payload --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}" --compat-sha256 "${compat}" --stable-sha256 "${stable}"
assert_eq "${IRC}" "0" "stable-payload exits 0"
preflight_hash="$(installer_fact preflight_sha256)"
assert_eq "${preflight_hash}" "$(sha256sum "${SESSION}/preflight.facts" | cut -d' ' -f1)" "preflight_sha256 is the facts hash"
assert_contains "${SESSION}/preflight.facts" "payload_manifest_sha256=" "the payload manifest is pinned"
assert_contains "${SESSION}/preflight.facts" "stage_dir=" "the staging path is pinned"
assert_contains "${SESSION}/preflight.facts" "worker_previous_link=releases/111111111111" "session_load fields are present"
assert_not_contains "${SESSION}/preflight.facts" "worker_execution_ids" "preflight facts contain no live executions"
assert_eq "$(installer_fact payload_files)" "12" "exactly 12 files are pinned"
inode="$(stat -c %i "${SESSION}/preflight.facts")"
run_installer stable-payload --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}" --compat-sha256 "${compat}" --stable-sha256 "${stable}"
assert_eq "${IRC}" "0" "a repeat exits 0"
assert_eq "$(installer_fact preflight_sha256)" "${preflight_hash}" "a repeat returns the same preflight hash"
assert_eq "$(stat -c %i "${SESSION}/preflight.facts")" "${inode}" "preflight.facts was not rewritten"
run_installer verify --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}"
assert_eq "${IRC}" "0" "standard verify works on the same session"
run_installer stage --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}"
assert_eq "${IRC}" "0" "standard stage works on the same session"
assert_eq "$(find "${INSTALLER_HUB_ROOT}/var/lib/canterlot/staging/installer-${SOURCE_SHA12}" -maxdepth 1 -type f | wc -l)" "12" "the host staging holds 12 files"
run_installer stable-payload --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}" --compat-sha256 "${compat}" --stable-sha256 "$(printf '%064d' 0)"
assert_eq "${IRC}" "2" "a wrong stable hash is refused"
rm -rf "${INSTALLER_HUB_ROOT}/var/lib/canterlot/staging/installer-${SOURCE_SHA12}"
teardown_case
case_end

# --- window ---------------------------------------------------------------------------

run_window_case() {
    run_installer window --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
        --origin "${ORIGIN}" --compat-sha256 "${COMPAT}" --stable-sha256 "${STABLE}" "$@"
}

prepare_window() {
    fresh_case "$1"
    make_dist
    run_installer compat-build --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
    COMPAT="$(installer_fact compat_sha256)"
    run_installer stable --session "${SESSION}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}" --compat-sha256 "${COMPAT}"
    STABLE="$(installer_fact stable_sha256)"
    run_installer stable-payload --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
        --origin "${ORIGIN}" --compat-sha256 "${COMPAT}" --stable-sha256 "${STABLE}"
    run_installer stage --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}"
}

run_hub_case() {
    run_installer hub --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
        --origin "${ORIGIN}" "$@"
}

case_begin "the dispatch snapshot follows attached execution churn during the verified backup"
for change in replace add remove; do
    prepare_window "pbs-${change}"
    new_bin="${INSTALLER_WORKER_HOME}/.local/opt/canterlot/releases/333333333333/bin/canterlot-worker"
    mkdir -p "${new_bin%/*}"
    cp "${FAKE_WORKER_BIN}" "${new_bin}"
    hook="${FAKE_ROOT}/state/change-set.sh"
    cat >"${hook}" <<'SH'
set -eu
status="${FAKE_ROOT}/state/worker-status.json"
jq --arg change "$CHANGE" --arg bin "$NEW_BIN" '
    if $change != "add" then .executions |= .[1:] else . end |
    if $change != "remove" then .executions += [
        {id:"00000000-0000-7000-8000-0000000000dd",attached:true,supervisor_exe:$bin}
    ] else . end' "$status" >"$status.new"
mv "$status.new" "$status"
SH
    CHANGE=$change NEW_BIN=$new_bin FAKE_SSH_AFTER_CMD=vzdump FAKE_SSH_AFTER_HOOK="${hook}" run_window_case --with-backup
    assert_eq "${IRC}" "0" "${change}: the verified window opens"
    run_hub_case --window-sha256 "$(installer_fact window_sha256)"
    assert_eq "${IRC}" "0" "${change}: the hub accepts the verified current set"
    assert_eq "$(installer_calls | wc -l)" "1" "${change}: one dispatch"
    assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "${change}: one backup"
    assert_eq "$(jq -c '[.executions[].id]' "${SESSION}/worker-executions.json")" \
        "$(jq -c '[.executions[].id]' "${FAKE_ROOT}/state/worker-status.json")" "${change}: the final set is pinned"
    if [[ $change != remove ]]; then
        assert_contains "${FAKE_ROOT}/state/calls.log" "compat ${new_bin}" "${change}: compat ran on the new supervisor"
    fi
    if [[ $change == replace ]]; then
        run_installer worker --session "$SESSION" --dist "$DIST" --version "$RVER" --sha12 "$SOURCE_SHA12" \
            --origin "$ORIGIN" --hub-record "$(installer_fact hub_record)"
        assert_eq "$IRC" "0" "worker post-state matches the replacement set"
        sed -i 's/0000000000dd/0000000000ee/' "$FAKE_ROOT/state/worker-status.json"
        run_installer worker-verify --session "$SESSION" --dist "$DIST" --version "$RVER" --sha12 "$SOURCE_SHA12" --origin "$ORIGIN"
        assert_contains "$FAKE_ROOT/state/installer.out" "executions missing" "worker verification rejects later churn"
    fi
    teardown_case
done
case_end

case_begin "losing the attached caller during PBS refuses the new window"
prepare_window lost-caller
cat >"${INSTALLER_WORKER_HOME}/caller" <<'SH'
#!/bin/bash
bash scripts/deploy/installer.sh window "${@:4}"
SH
chmod 700 "${INSTALLER_WORKER_HOME}/caller"
hook="${FAKE_ROOT}/state/drop-caller.sh"
cat >"$hook" <<'SH'
sed -i "s/0000000000aa/0000000000dd/" "$FAKE_ROOT/state/worker-status.json"
SH
IRC=0
(cd "$WORKDIR" && FAKE_SSH_AFTER_CMD=vzdump FAKE_SSH_AFTER_HOOK="$hook" \
    "$INSTALLER_WORKER_HOME/caller" supervise --exec-dir "$INSTALLER_WORKER_HOME/data/executions/01900000-0000-7000-8000-0000000000aa" \
    --with-backup --session "$SESSION" --dist "$DIST" --version "$RVER" --sha12 "$SOURCE_SHA12" \
    --origin "$ORIGIN" --compat-sha256 "$COMPAT" --stable-sha256 "$STABLE") >"$FAKE_ROOT/state/installer.out" 2>&1 || IRC=$?
assert_eq "$IRC" "2" "the caller no longer belongs to the current set"
assert_contains "$FAKE_ROOT/state/installer.out" "foreign" "the post-backup caller check ran"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "the caller passed before PBS"
teardown_case
case_end

case_begin "late pinning refuses retained binary drift and invalid post-backup evidence"
prepare_window late-guards
status="${FAKE_ROOT}/state/worker-status.json"
cp "$status" "$status.orig"
hook="${FAKE_ROOT}/state/late.sh"
cat >"$hook" <<'SH'
set -eu
status="${FAKE_ROOT}/state/worker-status.json"
case $CHANGE in
    path) sed -i 's/222222222222/111111111111/' "$status" ;;
    hash) printf 'drift\n' >>"${INSTALLER_WORKER_HOME}/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker" ;;
    detached) sed -i 's/"attached": true/"attached": false/' "$status" ;;
    skip) echo skip >"${FAKE_ROOT}/state/compat-mode" ;;
    host) echo '# drift' >>"${INSTALLER_HUB_ROOT}/etc/canterlot/install.toml" ;;
esac
SH
for change in path hash detached skip host; do
    CHANGE=$change FAKE_SSH_AFTER_CMD=/content FAKE_SSH_AFTER_HOOK=$hook run_window_case --with-backup
    assert_eq "$IRC" "2" "$change: post-backup drift refused"
    [[ ! -e $SESSION/window.facts ]] && case_ok "no pin" || case_fail "$change: invalid window pinned"
    cp "$status.orig" "$status"
    cp "${FAKE_WORKER_BIN}" "${INSTALLER_WORKER_HOME}/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker"
    rm -f "${FAKE_ROOT}/state/compat-mode"
done
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "fresh backup reverified on retry"
assert_eq "$(installer_calls | wc -l)" "0" "no dispatch"
teardown_case
case_end

case_begin "a final race refuses dispatch and renewal still checks retained executions"
prepare_window late-race
run_window_case --with-backup
assert_eq "$IRC" "0" "a verified window is ready"
prior=$SESSION
sha256sum "$prior"/{worker-executions.json,window.facts,window.manifest,snapshot.json} >"${FAKE_ROOT}/old.sha256"
run_hub_case --window-sha256 "$(printf '%064d' 0)"
assert_eq "$IRC" "2" "another window hash cannot authorize dispatch"
cp "$SESSION/snapshot.json" "$SESSION/snapshot.orig"
printf '\n' >>"$SESSION/snapshot.json"
run_hub_case
assert_eq "$IRC" "2" "a changed PBS record is refused"
mv "$SESSION/snapshot.orig" "$SESSION/snapshot.json"
status="${FAKE_ROOT}/state/worker-status.json"
sed -i 's/0000000000aa/0000000000dd/' "$status"
run_hub_case
assert_eq "$IRC" "2" "last-moment churn stops the hub"
assert_eq "$(installer_calls | wc -l)" "0" "nothing dispatched"
SESSION=$(mktemp -d "${FAKE_ROOT}/state/next.XXXXXX")
cp -p "$prior"/{preflight.facts,stable.facts,spec-compat.bin,spec-compat.facts,payload.manifest,snapshot.json} "$SESSION/"
cp "$status" "$status.good"
sed -i 's/222222222222/111111111111/' "$status"
run_window_case --with-backup --previous-window "$prior"
assert_eq "$IRC" "2" "retained path drift since the refused window fails"
cp "$status.good" "$status"
run_window_case --with-backup --previous-window "$prior"
assert_eq "$IRC" "0" "new generation accepts the new execution"
run_hub_case
assert_eq "$IRC" "0" "new generation dispatches"
assert_eq "$(installer_calls | wc -l)" "1" "one dispatch overall"
assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "verified backup reused"
sha256sum -c --quiet "${FAKE_ROOT}/old.sha256" && case_ok "old window intact" || case_fail "prior window changed"
teardown_case
case_end

case_begin "window pins the current executions and the baseline set, then a repeat does not replace them"
prepare_window window
run_window_case
assert_eq "${IRC}" "0" "window exits 0"
window_hash="$(installer_fact window_sha256)"
baseline_hash="$(installer_fact baseline_sha256)"
assert_eq "${window_hash}" "$(sha256sum "${SESSION}/window.facts" | cut -d' ' -f1)" "window_sha256 is the evidence hash"
assert_eq "${baseline_hash}" "$(sha256sum "${SESSION}/window.manifest" | cut -d' ' -f1)" "baseline_sha256 is the manifest hash"
[ -f "${SESSION}/identity.facts" ] && case_ok "identity facts are written" || case_fail "identity facts are missing"
[ -f "${SESSION}/worker-executions.json" ] && case_ok "the execution snapshot is written" || case_fail "the execution snapshot is missing"
[ -f "${SESSION}/hub-baseline.json" ] && case_ok "the hub baseline is written" || case_fail "the hub baseline is missing"
[ -f "${SESSION}/worker-baseline.json" ] && case_ok "the worker baseline is written" || case_fail "the worker baseline is missing"
assert_eq "$(cargo_calls)" "1" "window used the pinned test, not cargo"
before="$(compat_runs)"
run_window_case
assert_eq "${IRC}" "0" "a repeat exits 0"
assert_eq "$(installer_fact window_sha256)" "${window_hash}" "a repeat returns the same window hash"
assert_eq "$(compat_runs)" "$((before + 2))" "a repeat re-runs compat against each distinct supervisor"
snapshot_inode="$(stat -c %i "${SESSION}/worker-executions.json")"
identity_inode="$(stat -c %i "${SESSION}/identity.facts")"
python3 - "${FAKE_ROOT}/state/worker-status.json" <<'PY'
import json, sys
path = sys.argv[1]
status = json.load(open(path, encoding="utf-8"))
status["connected_since"] = "2026-02-02T00:00:00Z"
status["executions"] = list(reversed(status["executions"]))
json.dump(status, open(path, "w", encoding="utf-8"))
PY
run_window_case
assert_eq "${IRC}" "0" "reconnection and list order alone do not block a retry"
assert_eq "$(installer_fact window_sha256)" "${window_hash}" "the retry keeps the window hash"
assert_eq "$(stat -c %i "${SESSION}/worker-executions.json")" "${snapshot_inode}" "the snapshot is not rewritten on a retry"
assert_eq "$(stat -c %i "${SESSION}/identity.facts")" "${identity_inode}" "identity.facts is not rewritten on a retry"
python3 - "${FAKE_ROOT}/state/worker-status.json" <<'PY'
import json, sys
path = sys.argv[1]
status = json.load(open(path, encoding="utf-8"))
status["executions"][0]["supervisor_exe"] = status["executions"][0]["supervisor_exe"].replace("111111111111", "222222222222")
json.dump(status, open(path, "w", encoding="utf-8"))
PY
run_window_case
assert_eq "${IRC}" "2" "a changed supervisor path is refused"
assert_eq "$(stat -c %i "${SESSION}/worker-executions.json")" "${snapshot_inode}" "a changed path does not replace the snapshot"
python3 - "${FAKE_ROOT}/state/worker-status.json" <<'PY'
import json, sys
path = sys.argv[1]
status = json.load(open(path, encoding="utf-8"))
status["executions"][0]["supervisor_exe"] = status["executions"][0]["supervisor_exe"].replace("222222222222", "111111111111")
json.dump(status, open(path, "w", encoding="utf-8"))
PY
printf 'changed\n' >>"${INSTALLER_WORKER_HOME}/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker"
run_window_case
assert_eq "${IRC}" "2" "a changed supervisor digest is refused"
assert_eq "$(stat -c %i "${SESSION}/worker-executions.json")" "${snapshot_inode}" "a changed digest does not replace the snapshot"
cp "${FAKE_WORKER_BIN}" "${INSTALLER_WORKER_HOME}/.local/opt/canterlot/releases/222222222222/bin/canterlot-worker"
python3 - "${FAKE_ROOT}/state/worker-status.json" <<'PY'
import json, sys
path = sys.argv[1]
status = json.load(open(path, encoding="utf-8"))
status["executions"][0]["id"] = "01900000-0000-7000-8000-0000000000ee"
json.dump(status, open(path, "w", encoding="utf-8"))
PY
run_window_case
assert_eq "${IRC}" "2" "a changed execution id is refused"
assert_eq "$(stat -c %i "${SESSION}/worker-executions.json")" "${snapshot_inode}" "a changed id does not replace the snapshot"
assert_eq "$(stat -c %i "${SESSION}/identity.facts")" "${identity_inode}" "a rejected retry does not rewrite identity.facts"
python3 - "${FAKE_ROOT}/state/worker-status.json" <<'PY'
import json, sys
path = sys.argv[1]
status = json.load(open(path, encoding="utf-8"))
status["executions"] = status["executions"][:-1]
json.dump(status, open(path, "w", encoding="utf-8"))
PY
run_window_case
assert_eq "${IRC}" "2" "a changed execution set is refused"
assert_eq "$(stat -c %i "${SESSION}/worker-executions.json")" "${snapshot_inode}" "the pinned execution snapshot is not replaced"
teardown_case
case_end

case_begin "a busy window leaves no pins and a later retry succeeds"
prepare_window window-busy
shim="${INSTALLER_WORKER_HOME}/.local/opt/canterlot/releases/111111111111/bin/canterlot-worker"
"${shim}" job-shim >/dev/null 2>&1 &
shim_pid=$!
for _ in $(seq 1 200); do
    tr '\0' '\n' <"/proc/${shim_pid}/cmdline" 2>/dev/null | grep -qx 'job-shim' && break
done
run_window_case
assert_eq "${IRC}" "2" "a job-shim blocks the window before pins"
[ ! -f "${SESSION}/worker-executions.json" ] && case_ok "no execution snapshot is pinned while busy" || case_fail "an execution snapshot was pinned while busy"
[ ! -f "${SESSION}/window.manifest" ] && case_ok "no window manifest is pinned while busy" || case_fail "a window manifest was pinned while busy"
[ ! -f "${SESSION}/window.facts" ] && case_ok "no window evidence is pinned while busy" || case_fail "window evidence was pinned while busy"
kill "${shim_pid}" 2>/dev/null || true
wait "${shim_pid}" 2>/dev/null || true
run_window_case
assert_eq "${IRC}" "0" "a retry after the busy process ends succeeds"
teardown_case
case_end

case_begin "window refuses skipped, ignored or failed pinned tests and a drifted stable snapshot"
prepare_window window-compat
printf 'skip\n' >"${FAKE_ROOT}/state/compat-mode"
run_window_case
assert_eq "${IRC}" "2" "a skipped test is refused"
[ ! -f "${SESSION}/window.manifest" ] && case_ok "no baseline is pinned after a skipped test" || case_fail "a baseline was pinned despite the skip"
printf 'ignore\n' >"${FAKE_ROOT}/state/compat-mode"
run_window_case
assert_eq "${IRC}" "2" "an ignored test is refused"
rm -f "${FAKE_ROOT}/state/compat-mode"
printf 'fail\n' >"${FAKE_ROOT}/state/compat-mode"
run_window_case
assert_eq "${IRC}" "2" "a failed test is refused"
rm -f "${FAKE_ROOT}/state/compat-mode"
rm -f "${INSTALLER_HUB_ROOT}/opt/canterlot/backups/keep"
run_window_case
assert_eq "${IRC}" "0" "a healthy window then passes"
printf 'drift\n' >>"${SESSION}/stable.facts"
run_window_case
assert_eq "${IRC}" "2" "a changed stable snapshot is refused"
teardown_case
case_end

case_begin "window refuses a missing stage, a foreign execution snapshot and lost baseline evidence"
prepare_window window-guards
rm -rf "${INSTALLER_HUB_ROOT}/var/lib/canterlot/staging/installer-${SOURCE_SHA12}"
run_window_case
assert_eq "${IRC}" "2" "a missing staged payload is refused before the baseline"
[ ! -f "${SESSION}/worker-executions.json" ] && case_ok "no execution baseline was written" || case_fail "an execution baseline was written"
run_installer stage --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}"
printf '{"executions":[]}\n' >"${SESSION}/worker-executions.json"
run_window_case
assert_eq "${IRC}" "2" "an unpinned foreign execution snapshot is refused"
rm -f "${SESSION}/worker-executions.json"
run_window_case
assert_eq "${IRC}" "0" "a fresh window passes"
snapshot_inode="$(stat -c %i "${SESSION}/worker-executions.json")"
identity_inode="$(stat -c %i "${SESSION}/identity.facts")"
rm -f "${SESSION}/window.manifest" "${SESSION}/window.facts"
run_window_case
assert_eq "${IRC}" "0" "a completed retry restores only the missing window evidence"
assert_eq "$(stat -c %i "${SESSION}/worker-executions.json")" "${snapshot_inode}" "the recovered snapshot was not rewritten"
assert_eq "$(stat -c %i "${SESSION}/identity.facts")" "${identity_inode}" "the recovered identity was not rewritten"
rm -f "${SESSION}/window.manifest" "${SESSION}/window.facts" \
    "${SESSION}/worker-executions.json" "${SESSION}/identity.facts"
run_window_case
assert_eq "${IRC}" "0" "a fresh window passes again"
rm -f "${SESSION}/hub-baseline.json"
run_window_case
assert_eq "${IRC}" "2" "a missing baseline file is refused"
teardown_case
case_end

case_begin "the new branch fails closed when the window evidence is gone"
prepare_window window-missing-window
run_window_case
assert_eq "${IRC}" "0" "the window is pinned first"
rm -f "${SESSION}/window.manifest" "${SESSION}/window.facts"
run_installer hub --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "hub refuses without window evidence"
assert_contains "${FAKE_ROOT}/state/installer.out" "window" "the refusal names the missing window evidence"
assert_eq "$(installer_calls | wc -l)" "0" "no update was dispatched"
teardown_case
case_end

case_begin "a successful hub update is accepted only as exactly one expected operation"
prepare_window hub-success
run_window_case
assert_eq "${IRC}" "0" "the window is pinned first"
run_hub_case
assert_eq "${IRC}" "0" "the hub update exits 0"
assert_eq "$(installer_fact hub_update_exit)" "0" "the operation is recorded as successful"
record="$(installer_fact hub_record)"
[[ -n ${record} ]] && case_ok "the successful operation has a record id" || case_fail "no record id"
assert_eq "$(readlink "${INSTALLER_HUB_ROOT}/opt/canterlot/hub/current")" "releases/${RVER}" "the hub current points at the target"
assert_eq "$(installer_calls | wc -l)" "1" "the hub was updated once"
# Вторая, незапрошенная операция после успеха — не «ещё одно доказательство».
python3 - "${INSTALLER_HUB_ROOT}/var/lib/canterlot/ops" <<'PY'
import glob, json, os, sys, uuid
directory = sys.argv[1]
path = sorted(glob.glob(os.path.join(directory, "*.json")))[-1]
record = json.load(open(path, encoding="utf-8"))
record["id"] = "019" + uuid.uuid4().hex[:29]
with open(os.path.join(directory, record["id"] + ".json"), "w", encoding="utf-8") as file:
    json.dump(record, file, indent=2)
    file.write("\n")
PY
run_installer hub-verify --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}"
assert_eq "${IRC}" "1" "an unexpected extra operation is refused"
assert_contains "${FAKE_ROOT}/state/installer.out" "expected exactly one new operation" "the refusal names the operation count"
run_installer worker --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "the worker dispatch is refused before any update"
assert_eq "$(installer_calls | grep -c '^canterlot worker ' || true)" "0" "no worker update was dispatched"
teardown_case
case_end

case_begin "a manifest identity changed after the hub update is refused before the worker"
prepare_window hub-manifest
run_window_case
assert_eq "${IRC}" "0" "the window is pinned first"
run_hub_case
assert_eq "${IRC}" "0" "the hub update exits 0"
python3 - "${INSTALLER_HUB_ROOT}/etc/canterlot/manifest/installation.toml" <<'PY'
import sys
path = sys.argv[1]
text = open(path, encoding="utf-8").read()
text = text.replace(
    'installation_id = "00000000-0000-7000-8000-000000000001"',
    'installation_id = "00000000-0000-7000-8000-0000000000fe"',
)
open(path, "w", encoding="utf-8").write(text)
PY
run_installer worker --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "a changed installation identity is refused"
assert_eq "$(installer_calls | grep -c '^canterlot worker ' || true)" "0" "no worker update was dispatched"
assert_contains "${FAKE_ROOT}/state/installer.out" "manifest" "the refusal names the manifest"
teardown_case
case_end

case_begin "lost window proofs after the hub update are refused before the worker"
prepare_window hub-window
run_window_case
assert_eq "${IRC}" "0" "the window is pinned first"
run_hub_case
assert_eq "${IRC}" "0" "the hub update exits 0"
rm -f "${SESSION}/window.manifest" "${SESSION}/window.facts"
run_installer worker --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "a missing window baseline is refused"
assert_eq "$(installer_calls | grep -c '^canterlot worker ' || true)" "0" "no worker update was dispatched"
assert_contains "${FAKE_ROOT}/state/installer.out" "window" "the refusal names the window evidence"
run_installer worker-verify --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "the standalone worker verification refuses too"
assert_contains "${FAKE_ROOT}/state/installer.out" "window" "the verification refusal names the window evidence"
teardown_case
case_end

case_begin "an operation removed during PBS is not masked by the earlier fetch"
for role in hub worker; do
    prepare_window "pbs-drop-${role}"
    run_window_case
    assert_eq "${IRC}" "0" "the window is pinned first"
    hook="${FAKE_ROOT}/state/drop-${role}-op.sh"
    if [[ ${role} == hub ]]; then
        cat >"${hook}" <<'SH'
#!/usr/bin/env bash
rm -f -- "${INSTALLER_HUB_ROOT}/var/lib/canterlot/ops/01900000-0000-7000-8000-000000000011.json"
SH
    else
        cat >"${hook}" <<'SH'
#!/usr/bin/env bash
rm -f -- "${INSTALLER_WORKER_HOME}/.local/state/canterlot-ctl/ops/01900000-0000-7000-8000-000000000010.json"
SH
    fi
    chmod 0755 "${hook}"
    FAKE_SSH_AFTER_CMD=vzdump FAKE_SSH_AFTER_HOOK="${hook}" run_hub_case
    assert_eq "${IRC}" "2" "${role}: the removed operation is refused"
    assert_eq "$(installer_calls | wc -l)" "0" "${role}: no update was dispatched"
    assert_eq "$(grep -c '^vzdump ' "${FAKE_ROOT}/state/calls.log")" "1" "${role}: the PBS step ran once"
    assert_contains "${FAKE_ROOT}/state/installer.out" "${role} operation records changed" \
        "${role}: the refusal names the drift"
    teardown_case
done
case_end

case_begin "a repeated post-hub disk check includes the worker destination"
prepare_window hub-disk
run_window_case
assert_eq "${IRC}" "0" "the window is pinned first"
run_hub_case
assert_eq "${IRC}" "0" "the hub update exits 0"
cat >"${FAKE_ROOT}/fake-bin/df" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
args=()
low=0
for arg in "$@"; do
    case "${arg}" in
        -*) ;;
        *) args+=("${arg}")
           case "${arg}" in */.local/*) low=1 ;; esac ;;
    esac
done
if [ "${low}" = "1" ] && [ -f "${FAKE_ROOT}/state/worker-disk-low" ]; then
    printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
    for _ in "${args[@]}"; do printf '/dev/fake 100000 99000 1024 99%% /worker\n'; done
    exit 0
fi
exec /bin/df "$@"
SH
chmod 0755 "${FAKE_ROOT}/fake-bin/df"
: >"${FAKE_ROOT}/state/worker-disk-low"
run_installer worker --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" \
    --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "a full worker destination is refused"
assert_eq "$(installer_calls | grep -c '^canterlot worker ' || true)" "0" "no worker update was dispatched"
assert_contains "${FAKE_ROOT}/state/installer.out" "free on the worker" "the refusal names the worker destination"
teardown_case
case_end

case_begin "pre-dispatch pins refuse stable host and worker operation drift"
prepare_window window-pins
run_window_case
assert_eq "${IRC}" "0" "the window is pinned first"
cp "${INSTALLER_HUB_ROOT}/etc/canterlot/install.toml" "${FAKE_ROOT}/state/install.toml.orig"
printf '\n# drift\n' >>"${INSTALLER_HUB_ROOT}/etc/canterlot/install.toml"
run_installer hub --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "a changed install.toml is refused"
assert_contains "${FAKE_ROOT}/state/installer.out" "install.toml changed" "the refusal names install.toml"
assert_eq "$(installer_calls | wc -l)" "0" "no update was dispatched"
cp "${FAKE_ROOT}/state/install.toml.orig" "${INSTALLER_HUB_ROOT}/etc/canterlot/install.toml"
python3 - "${INSTALLER_WORKER_HOME}/.local/state/canterlot-ctl/ops" <<'PY'
import datetime, json, os, sys
out = sys.argv[1]
now = datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z")
record = {
    "id": "01900000-0000-7000-8000-0000000000dd",
    "kind": "Update",
    "target": "1.0.0",
    "previous": None,
    "db_identity": None,
    "dump": None,
    "phase": "done",
    "traffic": "Admitted",
    "history": [[now, "begin"], [now, "done"]],
    "result": "Done",
    "workers": [],
    "details": {"migrations": [], "tables": 1, "reason": None, "warnings": [], "manual": [], "created_paths": [], "adopt": {}},
}
with open(os.path.join(out, record["id"] + ".json"), "w", encoding="utf-8") as file:
    json.dump(record, file, indent=2)
    file.write("\n")
PY
run_installer hub --session "${SESSION}" --dist "${DIST}" --version "${RVER}" --sha12 "${SOURCE_SHA12}" --origin "${ORIGIN}"
assert_eq "${IRC}" "2" "changed worker operation records are refused before dispatch"
assert_contains "${FAKE_ROOT}/state/installer.out" "worker operation records changed" "the refusal names the worker operation drift"
assert_eq "$(installer_calls | wc -l)" "0" "no update was dispatched after the worker operation drift"
teardown_case
case_end

if [ "${FAIL_COUNT}" = "0" ]; then
    printf 'PASS: all installer window cases\n'
else
    printf 'FAIL: %s installer window check(s) failed\n' "${FAIL_COUNT}" >&2
fi
[ "${FAIL_COUNT}" = "0" ]
