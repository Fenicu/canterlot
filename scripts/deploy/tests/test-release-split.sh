#!/usr/bin/env bash
# Раздельный выпуск scripts/release.sh: prebuild, validate, stage, activate.
# Настоящий release.sh работает на синтетическом чекауте с origin; build-release,
# installer.sh и compose-e2e/runner.sh подменены так, что ни docker, ни ssh, ни
# настоящий установщик не запускаются. Проверяются переходы состояния, неизменяемые
# доказательства, запрет публикации в prebuild/validate, тег и образы только на
# stage, окно и переключение только на activate, resume и отказ в закрытую сторону.
# shellcheck disable=SC2015 # assert pattern: both branches always exit 0
# shellcheck disable=SC2016 # образцы вызовов — литеральный текст
HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source-path=SCRIPTDIR
# shellcheck disable=SC1091 # общая обвязка лежит рядом
# shellcheck source=lib-harness.sh
source "${HARNESS_DIR}/lib-harness.sh"
# shellcheck source-path=SCRIPTDIR
# shellcheck disable=SC1091 # стенд cutover лежит рядом
# shellcheck source=cutover-fixture.sh
source "${HARNESS_DIR}/cutover-fixture.sh"
# shellcheck source-path=SCRIPTDIR
# shellcheck disable=SC1091 # стенд выпуска лежит рядом
# shellcheck source=release-fixture.sh
source "${HARNESS_DIR}/release-fixture.sh"
unset -f cargo

RVER=1.1.0
JOB="01900000-0000-7000-8000-0000000000aa"
UPDATER_JOB="01900000-0000-7000-8000-0000000000bb"

# Прежний опубликованный выпуск: compose.yaml с digest и updater с SHA256SUMS.
previous_compose() {
    local dir="${FAKE_ROOT}/state/gh-previous/$1" n i=0 k
    mkdir -p "${dir}"
    {
        echo 'services:'
        for n in hub web worker speech hub; do
            i=$((i + 1))
            k=1
            [ "${n}" != web ] || k=2
            [ "${n}" != worker ] || k=3
            [ "${n}" != speech ] || k=4
            printf '  s%s:\n    image: ${CANTERLOT_REGISTRY:-ghcr.io/fenicu}/canterlot-%s@sha256:%s%063d\n' "${i}" "${n}" "$2" "${k}"
        done
        printf '  speech-model:\n    image: ${CANTERLOT_REGISTRY:-ghcr.io/fenicu}/canterlot-speech-model:${CANTERLOT_SPEECH_MODEL:-gigaam-ml2-int8}\n'
    } >"${dir}/compose.yaml"
}
previous_updater() {
    local dir="${FAKE_ROOT}/state/gh-previous/$1"
    mkdir -p "${dir}"
    printf 'services:\n  updater:\n    image: ${CANTERLOT_REGISTRY:-ghcr.io/fenicu}/canterlot-updater@%s\n' "$2" \
        >"${dir}/compose.updater.yaml"
    (cd "${dir}" && sha256sum compose.yaml compose.updater.yaml >SHA256SUMS)
}
gh_releases() {
    local spec out='[]'
    for spec in "$@"; do
        out="$(jq -c --arg tag "${spec%%:*}" --arg kind "${spec#*:}" '. + [{tag_name: $tag, draft: ($kind == "draft"), prerelease: ($kind == "pre"),
            assets: (if $kind == "plain" then [{name: "install.sh"}] else [{name: "install.sh"}, {name: "compose.yaml"}] end)}]' <<<"${out}")"
    done
    printf '%s\n' "${out}" >"${FAKE_ROOT}/state/gh-releases.json"
}

# Подменённый драйвер установщика: тот же CLI, но без ssh, docker и хоста.
write_fake_installer() {
    cat >"${RREPO}/scripts/deploy/installer.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "installer $*" >>"${FAKE_ROOT}/state/calls.log"
if [[ ${1:-} == --prepared-here ]]; then shift; fi
cmd="${1:-}"
shift || true
session="" dist="" ver="" sha12="" compat="" stable="" updater="" backup=no previous="" window_hash=""
while (($#)); do
    case "$1" in
        --session) session="$2"; shift 2 ;;
        --dist) dist="$2"; shift 2 ;;
        --version) ver="$2"; shift 2 ;;
        --sha12) sha12="$2"; shift 2 ;;
        --compat-sha256) compat="$2"; shift 2 ;;
        --stable-sha256) stable="$2"; shift 2 ;;
        --with-backup) backup=yes; shift ;;
        --previous-window) previous=$2; shift 2 ;;
        --window-sha256) window_hash=$2; shift 2 ;;
        --origin | --hub-record | --worker-record) shift 2 ;;
        *) shift ;;
    esac
done
mkdir -p "${FAKE_ROOT}/state"
case "${cmd}" in
    detect) echo "backend=installer" ;;
    compat-build)
        [[ ! -e "${FAKE_ROOT}/state/compat-fail" ]] || exit 2
        mkdir -p "${session}"
        if [[ ! -f "${session}/spec-compat.facts" ]]; then
            printf 'compat-test\n' >"${session}/spec-compat.bin"
            chmod 700 "${session}/spec-compat.bin"
            printf 'format=1\nsource_sha=%s\nsha12=%s\nversion=%s\ntest_name=spec_compat::new_control_side_speaks_to_the_old_release_binary\ncompat_sha256=%s\n' \
                "$(git rev-parse HEAD)" "${sha12}" "${ver}" "$(sha256sum "${session}/spec-compat.bin" | cut -d' ' -f1)" >"${session}/spec-compat.facts"
        fi
        printf 'compat_sha256=%s\n' "$(sed -n 's/^compat_sha256=//p' "${session}/spec-compat.facts")"
        ;;
    stable)
        [[ "${compat:-}" =~ ^[0-9a-f]{64}$ ]] || exit 2
        [[ ! -e "${FAKE_ROOT}/state/stable-fail" ]] || exit 2
        if [[ ! -f "${session}/stable.facts" ]]; then
            printf 'format=1\nversion=%s\nsha12=%s\nhub_previous=%s\nworker_previous_link=releases/111111111111\nops_digest=%064d\ndb_identity=ok\ncompat_sha256=%s\n' \
                "${ver}" "${sha12}" "${FAKE_HUB_PREVIOUS:-1.0.0}" 1 "${compat}" >"${session}/stable.facts"
        fi
        [[ ! -e "${FAKE_ROOT}/state/stable-drift" ]] || echo 'drift=yes' >>"${session}/stable.facts"
        if [[ -e "${FAKE_ROOT}/state/hub-was-updated" ]]; then echo 'hub_updated=yes' >>"${session}/stable.facts"; fi
        printf 'stable_sha256=%s\n' "$(sha256sum "${session}/stable.facts" | cut -d' ' -f1)"
        ;;
    stable-payload)
        [[ -f "${session}/stable.facts" && -f "${session}/spec-compat.facts" ]] || exit 2
        [[ "$(sha256sum "${session}/stable.facts" | cut -d' ' -f1)" == "${stable}" ]] || exit 2
        [[ -d "${dist}/publish" ]] || exit 2
        [[ ! -e "${FAKE_ROOT}/state/payload-drift" ]] || exit 2
        if [[ ! -f "${session}/preflight.facts" ]]; then
            printf 'fixture\n' >"${session}/payload.manifest"
            {
                cat "${session}/stable.facts"
                printf 'stable_sha256=%s\ncompat_sha256=%s\n' "${stable}" "${compat}"
                printf 'payload_files=12\npayload_manifest_sha256=%064d\npayload_outer_sha256=%064d\npayload_inventory_sha256=%064d\n' 2 3 4
                printf 'stage_dir=%s/stubbed-stage/installer-%s\n' "${FAKE_ROOT}" "${sha12}"
            } >"${session}/preflight.facts"
        fi
        printf 'preflight_sha256=%s\npreflight_facts=%s\nstable_sha256=%s\ncompat_sha256=%s\npayload_files=12\nstage_dir=%s/stubbed-stage/installer-%s\n' \
            "$(sha256sum "${session}/preflight.facts" | cut -d' ' -f1)" "${session}/preflight.facts" "${stable}" "${compat}" "${FAKE_ROOT}" "${sha12}"
        ;;
    stage)
        [[ -f "${session}/preflight.facts" ]] || exit 2
        [[ ! -e "${FAKE_ROOT}/state/stage-fail" ]] || exit 2
        dir="${FAKE_ROOT}/stubbed-stage/installer-${sha12}"
        rm -rf "${dir}"
        mkdir -p "${dir}"
        cp "${dist}"/publish/* "${dir}/"
        printf 'stage_dir=%s\nstaged=yes\n' "${dir}"
        ;;
    window)
        [[ $backup == yes || -e $FAKE_ROOT/state/old-window ]] || exit 2
        [[ -z $previous || -s $previous/window.manifest ]] || exit 2
        [[ -f "${session}/preflight.facts" && -f "${session}/stable.facts" && -f "${session}/spec-compat.facts" ]] || exit 2
        [[ ! -e "${FAKE_ROOT}/state/window-drift" ]] || exit 2
        [[ "$(sed -n 's/^stable_sha256=//p' "${session}/preflight.facts")" == "${stable}" ]] || exit 2
        printf 'pinned\n' >>"${FAKE_ROOT}/state/compat-runs"
        if [[ -e $FAKE_ROOT/state/interrupt-window ]]; then
            echo partial >"$session/window.manifest"
            exit 143
        fi
        if [[ ! -f "${session}/window.facts" ]]; then
            : >"${session}/window.manifest"
            for name in stable.facts preflight.facts spec-compat.facts identity.facts hub-baseline.json worker-baseline.json worker-executions.json; do
                [[ -f "${session}/${name}" ]] || printf 'fixture\n' >"${session}/${name}"
                printf '%s  %s\n' "$(sha256sum "${session}/${name}" | cut -d' ' -f1)" "${name}" >>"${session}/window.manifest"
            done
            printf 'format=1\nstable_sha256=%s\npreflight_sha256=%s\nbaseline_sha256=%s\n' \
                "${stable}" "$(sha256sum "${session}/preflight.facts" | cut -d' ' -f1)" \
                "$(sha256sum "${session}/window.manifest" | cut -d' ' -f1)" >"${session}/window.facts"
            if [[ $backup == yes ]]; then
                echo '{"volid":"fixture"}' >"$session/snapshot.json"
                echo 'snapshot=fixture'
                printf 'pbs_sha256=%s\n' "$(sha256sum "$session/snapshot.json" | cut -d' ' -f1)" >>"$session/window.facts"
            fi
        fi
        printf 'window_sha256=%s\nwindow_facts=%s\nbaseline_sha256=%s\nwindow_manifest=%s\npreflight_sha256=%s\ncompat_sha256=%s\nstable_sha256=%s\n' \
            "$(sha256sum "${session}/window.facts" | cut -d' ' -f1)" "${session}/window.facts" \
            "$(sha256sum "${session}/window.manifest" | cut -d' ' -f1)" "${session}/window.manifest" \
            "$(sha256sum "${session}/preflight.facts" | cut -d' ' -f1)" "${compat}" "${stable}"
        ;;
    hub | worker)
        if [[ $cmd == hub ]]; then
            [[ $window_hash == "$(sha256sum "$session/window.facts" | cut -d' ' -f1)" ]] || exit 3
        fi
        if [[ $cmd == hub && -e $FAKE_ROOT/state/hub-refuse ]]; then
            echo 'REFUSED: worker set changed before dispatch' >&2
            exit 2
        fi
        if [[ $cmd == hub ]]; then echo "dispatch $session" >>"$FAKE_ROOT/state/calls.log"; fi
        if [ "${cmd}" = worker ] && [ -e "${FAKE_ROOT}/state/worker-refuse" ]; then exit 2; fi
        if [ -d "${CANTERLOT_RELEASE_SECRET_DIR:-/nonexistent}" ]; then
            printf '%s %s\n' "${cmd}" "$(find "${CANTERLOT_RELEASE_SECRET_DIR}" -mindepth 1 | wc -l)" >>"${FAKE_ROOT}/state/secrets-at-dispatch"
        else
            printf '%s 0\n' "${cmd}" >>"${FAKE_ROOT}/state/secrets-at-dispatch"
        fi
        echo 'dispatched=yes'
        if [[ -e "${FAKE_ROOT}/state/hub-lost" && "${cmd}" = hub ]]; then exit 3; fi
        if [[ -e "${FAKE_ROOT}/state/${cmd}-fail" ]]; then exit 1; fi
        if [[ -e "${FAKE_ROOT}/state/hub-hang" && "${cmd}" = hub ]]; then exit 3; fi
        if [[ "${cmd}" = hub ]]; then : >"${FAKE_ROOT}/state/hub-was-updated"; fi
        printf '%s_record=record-%s\n%s_update_exit=0\n%s_current=releases/%s\n' "${cmd}" "${cmd}" "${cmd}" "${cmd}" "${ver}"
        ;;
    hub-verify | worker-verify)
        printf '%s_record=record-%s\n' "${cmd%-verify}" "${cmd%-verify}"
        ;;
    reconcile)
        echo "reconcile $session ${window_hash:-}" >>"${FAKE_ROOT}/state/calls.log"
        [[ ! -e "${FAKE_ROOT}/state/reconcile-fail" ]] || exit 3
        printf 'reconciled=yes\nmaintenance_update=updated\n'
        ;;
    verify) [[ ! -e "${FAKE_ROOT}/state/payload-drift" ]] ;;
    live) echo 'live=ok' ;;
    *) echo "fake installer: unsupported ${cmd}" >&2; exit 99 ;;
esac
EOF
    chmod +x "${RREPO}/scripts/deploy/installer.sh"
}

# Подменённый раздельный стенд Compose: вход и сводка с тем же контрактом, без Docker.
write_fake_runner() {
    mkdir -p "${RREPO}/scripts/compose-e2e"
    cat >"${RREPO}/scripts/compose-e2e/runner.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "runner $*" >>"${FAKE_ROOT}/state/calls.log"
cmd="${1:-}"
shift || true
case "${cmd}" in
    input)
        sha="" ver="" pid="" images="" previous="" out=""
        while (($#)); do
            case "$1" in
                --sha) sha="$2"; shift 2 ;;
                --version) ver="$2"; shift 2 ;;
                --prepare-id) pid="$2"; shift 2 ;;
                --images) images="$2"; shift 2 ;;
                --previous-images) previous="$2"; shift 2 ;;
                --out) out="$2"; shift 2 ;;
                --rehearsal) exit 2 ;;
                *) exit 2 ;;
            esac
        done
        [[ -n "${sha}" && -n "${ver}" && -n "${pid}" && -n "${out}" ]] || exit 2
        [[ ! -e "${out}" ]] || exit 2
        matrix="$(python3 - <<'PY'
names = ["fresh_bootstrap", "restart", "speech", "update_between_releases",
         "update_retry_after_failure", "updater_between_releases",
         "updater_restores_on_init_failure", "updater_no_restore_after_migrations",
         "updater_cross_version"] + [f"case_{i:02d}" for i in range(15)]
print("\n".join(names))
PY
)"
        python3 - "${out}" "${sha}" "${ver}" "${pid}" "${images}" "${previous}" "${matrix}" <<'PY'
import json, sys
out, sha, ver, pid, images, previous, matrix = sys.argv[1:8]
names = matrix.splitlines()
def ids(path):
    data = json.load(open(path, encoding="utf-8"))
    return {k: {"id": v["id"]} for k, v in data.items() if k != "_updater"}
doc = {"format": 1, "kind": "compose-e2e-input", "sha": sha, "version": ver,
       "prepare_id": pid, "rehearsal": False, "matrix": names,
       "images": ids(images), "previous_images": ids(previous)}
open(out, "w", encoding="utf-8").write(json.dumps(doc, separators=(",", ":")) + "\n")
PY
        ;;
    verify)
        input="" job="" updater="" out=""
        while (($#)); do
            case "$1" in
                --input) input="$2"; shift 2 ;;
                --from-job) job="$2"; shift 2 ;;
                --updater-job) updater="$2"; shift 2 ;;
                --out) out="$2"; shift 2 ;;
                --rehearsal) exit 2 ;;
                *) exit 2 ;;
            esac
        done
        [[ -f "${input}" && -n "${job}" && -n "${out}" ]] || exit 2
        [[ ! -e "${FAKE_ROOT}/state/verify-fail" ]] || exit 1
        python3 - "${input}" "${job}" "${updater}" "${out}" "${FAKE_ROOT}" <<'PY'
import json, os, sys
input_path, job, updater, out, root = sys.argv[1:6]
doc = json.load(open(input_path, encoding="utf-8"))
sha = doc["sha"]
if os.path.exists(os.path.join(root, "state/verify-other-sha")):
    sha = "0" * 40
mode = "split" if updater else "all"
cases = [{"name": n, "status": "passed"} for n in doc["matrix"]]
if os.path.exists(os.path.join(root, "state/verify-skip")):
    cases[-1]["status"] = "skipped"
jobs = {("core" if mode == "split" else "all"): {"exit_code": 0, "temp_clean": True, "part": "core" if mode == "split" else "all"}}
if mode == "split":
    jobs["updater"] = {"exit_code": 0, "temp_clean": True, "part": "updater"}
summary = {"format": 1, "kind": "compose-e2e-verified", "release_eligible": True,
           "rehearsal": False, "sha": sha, "version": doc["version"],
           "prepare_id": doc["prepare_id"],
           "input_sha256": __import__("hashlib").sha256(open(input_path, "rb").read()).hexdigest(),
           "mode": mode,
           "matrix": {"list": doc["matrix"],
                      "core": [n for n in doc["matrix"] if not n.startswith("updater_")],
                      "updater": [n for n in doc["matrix"] if n.startswith("updater_")]},
           "jobs": jobs, "cases": cases, "not_applicable": [],
           "images": {"candidate": doc["images"], "previous": doc["previous_images"]}}
open(out, "w", encoding="utf-8").write(json.dumps(summary, indent=1) + "\n")
PY
        ;;
    *) exit 2 ;;
esac
EOF
    chmod +x "${RREPO}/scripts/compose-e2e/runner.sh"
}

setup_split() {
    setup_case "release-split-$1"
    make_release_repo
    gh_releases "v1.0.5:compose"
    previous_compose v1.0.5 5
    previous_updater v1.0.5 "sha256:$(printf '7%063d' 7)"
    export INSTALLER_CTL_SHA256
    INSTALLER_CTL_SHA256="$(printf '9%063d' 9)"
    write_fake_installer
    write_fake_runner
    git -C "${RREPO}" add -A
    git -C "${RREPO}" commit -qm "Подмены раздельного стенда"
    attest_head
    : >"${FAKE_ROOT}/state/calls.log"
    : >"${FAKE_ROOT}/state/compat-runs"
}

run_split() {
    RREL_RC=0
    (cd "${RREPO}" && bash scripts/release.sh "$@") >"${FAKE_ROOT}/release.out" 2>&1 || RREL_RC=$?
}
rres() { sed -n "s/^$1=//p" "${RDIR}/release-${RVER}.result" 2>/dev/null | head -1; }
rstate() { sed -n "s/^$1=//p" "${RDIR}/release-${RVER}.state" 2>/dev/null | head -1 | awk '{print $1}'; }
calls_count() { grep -c -- "$1" "${FAKE_ROOT}/state/calls.log" || true; }
journal() { printf '%s' "${RDIR}/pilot-deploy-log.md"; }

case_begin "prebuild builds a private candidate, pins immutable evidence and stays awaiting_compose"
setup_split prebuild
run_split prebuild "${RVER}"
assert_eq "${RREL_RC}" "0" "prebuild exits 0"
[ "${RREL_RC}" = "0" ] || tail -25 "${FAKE_ROOT}/release.out"
assert_eq "$(rres status)/$(rres published)" "awaiting_compose/no" "result: awaiting_compose, nothing published"
assert_eq "$(rstate format)/$(rstate mode)" "2/split" "state format 2 and split mode"
[[ "$(rstate preparation_id)" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]] \
    && case_ok "a preparation UUID is pinned" || case_fail "no preparation UUID"
for p in build inventory images scan previous compat stable input; do
    assert_eq "$(rstate "split_phase_${p}")" "done" "phase ${p} is done"
done
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
[ -d "${RDIR}/dist/${sha12}" ] && case_ok "the candidate dist is kept" || case_fail "no candidate dist"
[ -f "${RDIR}/split-${RVER}/compose-input.json" ] && case_ok "the compose input is pinned" || case_fail "no compose input"
[ -f "${RDIR}/split-${RVER}/images.previous.json" ] && case_ok "the previous images are pinned separately" || case_fail "no previous images"
[ -f "${RDIR}/split-${RVER}/compat.facts" ] && case_ok "compatibility is prepared early" || case_fail "no compat facts"
[ -f "${RDIR}/split-${RVER}/stable.facts" ] && case_ok "the stable snapshot is prepared early" || case_fail "no stable facts"
assert_eq "$(calls_count 'git tag')$(calls_count 'git push')$(calls_count 'docker local push')$(calls_count 'publish-release')" "0000" "no tag, push, image publication or release"
assert_contains "${FAKE_ROOT}/release.out" "release AWAITING_COMPOSE" "the success is awaiting_compose, not PASS"
assert_not_contains "${FAKE_ROOT}/release.out" "release PASS" "no release PASS"
assert_contains "$(journal)" "Split release ${RVER}" "the journal has a split section"
teardown_case
case_end

case_begin "prebuild --continue resumes after a interrupted build without reusing an unverified dist"
setup_split prebuild-resume
: >"${FAKE_ROOT}/state/build-fail"
run_split prebuild "${RVER}"
assert_eq "${RREL_RC}" "1" "the first prebuild stops at the build"
assert_eq "$(rres status)" "prebuild_failed" "result: prebuild_failed"
[ ! -d "${RDIR}/dist/$(git -C "${RREPO}" rev-parse --short=12 HEAD)" ] && case_ok "no partial dist was left" || case_fail "a partial dist exists"
rm -f "${FAKE_ROOT}/state/build-fail"
run_split prebuild "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "the resume exits 0"
[ "${RREL_RC}" = "0" ] || tail -25 "${FAKE_ROOT}/release.out"
assert_eq "$(rres status)" "awaiting_compose" "the resume reaches awaiting_compose"
assert_eq "$(rstate split_phase_input)" "done" "the input is pinned"
teardown_case
case_end

case_begin "validate accepts a complete report and changes nothing public"
setup_split validate
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "0" "validate exits 0"
[ "${RREL_RC}" = "0" ] || tail -25 "${FAKE_ROOT}/release.out"
assert_eq "$(rres status)" "awaiting_compose" "validate keeps awaiting_compose"
[ -f "${RDIR}/split-${RVER}/verified.json" ] && case_ok "the verified report is pinned" || case_fail "no verified report"
assert_eq "$(calls_count 'git tag')$(calls_count 'git push')$(calls_count 'docker local push')$(calls_count 'publish-release')" "0000" "validate publishes nothing"
assert_contains "${FAKE_ROOT}/state/calls.log" "runner verify --input" "the runner verified job outputs"
teardown_case
case_end

case_begin "validate refuses a skipped, failed or foreign report before any public step"
for mode in skip fail foreign; do
    setup_split "validate-${mode}"
    run_split prebuild "${RVER}"
    case "${mode}" in
        skip) : >"${FAKE_ROOT}/state/verify-skip" ;;
        fail) : >"${FAKE_ROOT}/state/verify-fail" ;;
        foreign) : >"${FAKE_ROOT}/state/verify-other-sha" ;;
    esac
    run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
    assert_eq "${RREL_RC}" "2" "${mode}: validate refuses"
    assert_eq "$(rres status)" "refused" "${mode}: status refused"
    assert_eq "$(calls_count 'git tag')$(calls_count 'docker local push')" "00" "${mode}: no public step"
    teardown_case
done
case_end

case_begin "stage tags, pushes images and stages exactly 12 files, and never publishes or installs"
setup_split stage
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "0" "stage exits 0"
[ "${RREL_RC}" = "0" ] || tail -30 "${FAKE_ROOT}/release.out"
assert_eq "$(rres status)/$(rres published)" "prepared/no" "result: prepared, nothing published"
assert_eq "$(rstate prepared_marker)" "yes" "the prepared marker is pinned"
assert_eq "$(git -C "${RREPO}" rev-parse "v${RVER}^{commit}")" "$(git -C "${RREPO}" rev-parse HEAD)" "the signed tag names the prepared commit"
assert_eq "$(git --git-dir="${FAKE_ROOT}/origin.git" rev-parse "v${RVER}^{commit}")" "$(git -C "${RREPO}" rev-parse HEAD)" "the tag is pushed"
assert_eq "$(calls_count 'docker local push git.fenicu.com/fenicu/canterlot-')" "5" "five versioned images are pushed"
assert_eq "$(calls_count 'regctl image copy ')" "5" "five manifests are mirrored"
stage="$(sed -n 's/^stage_dir=//p' "${RDIR}/split-${RVER}/stage.facts" | head -1)"
assert_eq "$(find "${stage}" -maxdepth 1 -type f | wc -l)" "12" "exactly 12 payload files are staged on the hub"
assert_eq "$(calls_count 'publish-release')$(calls_count 'gh release create')$(calls_count 'installer hub ')$(calls_count 'installer window ')" "0000" "no release, no latest, no update, no window"
assert_contains "$(journal)" "Release, latest and activation are not changed" "the journal says prepared only"
assert_contains "$(journal)" "release.sh stage" "the journal names the stage command"
teardown_case
case_end

case_begin "stage refuses a changed verified report before the tag"
setup_split stage-tamper
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
printf 'tampered\n' >>"${RDIR}/split-${RVER}/verified.json"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "stage stops"
assert_eq "$(rstate split_phase_tag)" "" "no tag phase"
assert_eq "$(calls_count 'git tag')" "0" "the tag was not created"
assert_contains "${FAKE_ROOT}/release.out" "evidence verified changed" "the refusal names the changed evidence"
teardown_case
case_end

case_begin "stage resumes after a push failure without a second tag object"
setup_split stage-resume
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/push-fail"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
rm -f "${FAKE_ROOT}/state/push-fail"
assert_eq "${RREL_RC}" "1" "the first stage stops at the push"
assert_eq "$(rstate split_phase_tag)" "done" "the tag is already done"
assert_eq "$(rstate split_phase_push)" "" "the push is not done"
tag_calls="$(calls_count 'git tag -s')"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}" --continue
assert_eq "${RREL_RC}" "0" "the resume exits 0"
[ "${RREL_RC}" = "0" ] || tail -25 "${FAKE_ROOT}/release.out"
assert_eq "$(calls_count 'git tag -s')" "${tag_calls}" "no second tag object is created"
assert_eq "$(rres status)" "prepared" "the resume reaches prepared"
teardown_case
case_end

case_begin "activate opens the window, updates hub then worker, and publishes with timings"
setup_split activate
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/calls.log"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "0" "activate exits 0"
[ "${RREL_RC}" = "0" ] || tail -30 "${FAKE_ROOT}/release.out"
assert_eq "$(rres status)/$(rres published)" "done/yes" "result: done, published"
assert_eq "$(calls_count 'installer window ')$(calls_count 'installer hub ')$(calls_count 'installer worker ')" "111" "window, hub and worker ran once each"
in_order "${FAKE_ROOT}/state/calls.log" "installer window" "installer hub " "installer worker " "check-proxy" "publish-release" "canterlot-hub:latest" \
    && case_ok "window -> hub -> worker -> proxy -> publish -> latest" || case_fail "activate order differs"
assert_eq "$(calls_count 'build-release')$(calls_count 'compose-e2e')$(calls_count 'docker local build')" "000" "activate never builds or runs E2E"
for key in timing_worker_s timing_publish_s timing_total_s; do
    [[ "$(rres "$key")" =~ ^[0-9]+$ ]] && case_ok "$key is measured" || case_fail "$key is missing"
done
assert_contains "$(journal)" "timing: worker+proxy" "the journal records the measured window"
assert_eq "$(calls_count 'installer validate')" "0" "no stale validate"
teardown_case
case_end

case_begin "managed split activation reconciles after hub and worker and exact --continue finishes a held release"
export FAKE_HUB_PREVIOUS=1.83.0
setup_split activate-managed
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/calls.log"
: >"${FAKE_ROOT}/state/reconcile-fail"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "1" "partial reconciliation holds split publication"
assert_eq "$(rres status)/$(rres published)" "installer_unknown/no" "nothing is published before exact reconciliation"
assert_eq "$(calls_count 'installer window ')$(calls_count 'installer hub ')$(calls_count 'installer worker ')" "111" "split window and both updates ran once"
assert_eq "$(calls_count 'installer reconcile ')" "1" "split activation attempted reconciliation once"
assert_eq "$(calls_count 'publish-release')" "0" "no split publication under a partial release"
rm -f "${FAKE_ROOT}/state/reconcile-fail"
: >"${FAKE_ROOT}/state/calls.log"
run_split activate "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "exact split continuation completes"
[ "${RREL_RC}" = "0" ] || tail -30 "${FAKE_ROOT}/release.out"
assert_eq "$(rres status)/$(rres published)" "done/yes" "split release publishes after reconciliation"
assert_eq "$(calls_count 'installer window ')$(calls_count 'installer hub ')$(calls_count 'installer worker ')" "000" "split continuation repeats no window or update"
assert_eq "$(calls_count 'installer reconcile ')" "1" "split continuation repeats only reconciliation"
assert_eq "$(calls_count 'publish-release')" "1" "split publication runs once"
unset FAKE_HUB_PREVIOUS
teardown_case
case_end

case_begin "activate refuses window drift before the hub is dispatched"
setup_split activate-window
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/window-drift"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "1" "activate stops"
assert_eq "$(rres status)/$(rres published)" "activate_failed/no" "nothing is published"
assert_eq "$(calls_count 'installer hub ')" "0" "the hub was not dispatched"
assert_contains "${FAKE_ROOT}/release.out" "window refused" "the refusal names the window"
teardown_case
case_end

case_begin "an ambiguous hub outcome is never repeated by --continue"
setup_split activate-ambiguous
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/hub-lost"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "1" "activate stops as ambiguous"
assert_eq "$(rres status)/$(rres published)" "installer_unknown/no" "result: installer_unknown, nothing published"
assert_eq "$(calls_count 'installer hub ')" "1" "the hub was dispatched once"
rm -f "${FAKE_ROOT}/state/hub-lost"
run_split activate "${RVER}" --continue
assert_eq "${RREL_RC}" "1" "the resume refuses the ambiguous operation"
assert_eq "$(calls_count 'installer hub ')" "1" "the hub is not repeated"
assert_eq "$(calls_count 'publish-release')" "0" "nothing is published"
teardown_case
case_end

case_begin "a worker failure after a successful hub is reported as such, never as nothing changed"
setup_split worker-failure
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/worker-fail"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "1" "activate stops"
assert_eq "$(rres status)/$(rres published)" "installer_update_failed/no" "the worker failure is named and nothing is published"
assert_eq "$(calls_count 'installer hub ')$(calls_count 'installer worker ')" "11" "the hub succeeded, the worker was dispatched once"
assert_eq "$(calls_count 'publish-release')" "0" "nothing is published after the worker failure"
assert_contains "${RDIR}/release-${RVER}.result" "worker update failed" "the reason names the worker"
rm -f "${FAKE_ROOT}/state/worker-fail"
run_split activate "${RVER}" --continue
assert_eq "${RREL_RC}" "1" "a definite worker failure is never retried"
assert_eq "$(calls_count 'installer worker ')" "1" "the worker was dispatched once"
assert_eq "$(calls_count 'publish-release')" "0" "nothing is published"
teardown_case
case_end

case_begin "a worker pre-dispatch refusal after a successful hub is not reported as nothing changed"
setup_split worker-refuse
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/worker-refuse"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "1" "activate stops"
assert_eq "$(rres status)/$(rres published)" "activate_failed/no" "the result is activate_failed, not refused"
assert_contains "${RDIR}/release-${RVER}.result" "hub is already updated" "the reason says the hub was updated"
assert_eq "$(calls_count 'publish-release')" "0" "nothing is published"
teardown_case
case_end

case_begin "a failure after hub and worker resumes without reopening the window or rebuilding"
setup_split post-update-resume
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/proxy-fail"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "1" "activate stops at the proxy"
assert_eq "$(rres status)/$(rres published)" "stopped_before_publish/no" "the hub and worker applied, publication withheld"
assert_eq "$(calls_count 'installer window ')$(calls_count 'installer hub ')$(calls_count 'installer worker ')" "111" "the first activate did the window and both updates"
rm -f "${FAKE_ROOT}/state/proxy-fail"
: >"${FAKE_ROOT}/state/calls.log"
run_split activate "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "the resume exits 0"
[ "${RREL_RC}" = "0" ] || tail -30 "${FAKE_ROOT}/release.out"
assert_eq "$(rres status)/$(rres published)" "done/yes" "the resume reaches done"
assert_eq "$(calls_count 'installer window ')$(calls_count 'installer hub ')$(calls_count 'installer worker ')" "000" "the window and both updates are not repeated"
assert_eq "$(calls_count 'build-release')$(calls_count 'compose-e2e')" "00" "the resume never builds or reruns E2E"
assert_eq "$(calls_count 'publish-release')" "1" "publication runs once"
teardown_case
case_end

case_begin "legacy ship refuses a split state and the split path refuses a legacy state"
setup_split mixing
run_split prebuild "${RVER}"
run_split ship "${RVER}"
assert_eq "${RREL_RC}" "2" "legacy ship refuses the split state"
assert_contains "${FAKE_ROOT}/release.out" "belongs to the split" "the reason names the split state"
assert_eq "$(calls_count 'git tag')" "0" "legacy ship did not tag"
teardown_case
case_end

case_begin "prebuild refuses a version whose tag already exists and a native host"
setup_split preconditions
git -C "${RREPO}" tag -a "v${RVER}" -m "fixture"
run_split prebuild "${RVER}"
assert_eq "${RREL_RC}" "2" "an existing tag refuses the preparation"
assert_contains "${FAKE_ROOT}/release.out" "not free" "the reason names the busy version"
assert_eq "$(calls_count 'build-release')" "0" "nothing was built"
teardown_case
setup_split preconditions-native
cat >"${RREPO}/scripts/deploy/installer.sh" <<'EOF'
#!/usr/bin/env bash
echo "backend=native"
EOF
chmod +x "${RREPO}/scripts/deploy/installer.sh"
git -C "${RREPO}" add -A
git -C "${RREPO}" commit -qm "Нативный стенд"
attest_head
run_split prebuild "${RVER}"
assert_eq "${RREL_RC}" "2" "a native host refuses the split path"
assert_contains "${FAKE_ROOT}/release.out" "only for an adopted installer host" "the reason names the backend"
teardown_case
case_end

case_begin "the split gate check demands the full attestation and no test seams"
setup_split gate-fields
attestation="${RREPO}/.superpowers/gate/$(git -C "${RREPO}" rev-parse HEAD).ok"
for variant in missing-deploy seam missing-scroll partial-scroll; do
    cp "${attestation}" "${FAKE_ROOT}/gate.backup"
    case "${variant}" in
        missing-scroll) grep -v '^scroll_passed=' "${FAKE_ROOT}/gate.backup" >"${attestation}" ;;
        partial-scroll) sed 's/^scroll_passed=.*/scroll_passed=return-touch/' "${FAKE_ROOT}/gate.backup" >"${attestation}" ;;
        missing-deploy) grep -v '^deploy_exit=' "${FAKE_ROOT}/gate.backup" >"${attestation}" ;;
        seam) { cat "${FAKE_ROOT}/gate.backup"; printf 'test_seams=1\n'; } >"${attestation}" ;;
    esac
    run_split prebuild "${RVER}"
    assert_eq "${RREL_RC}" "2" "${variant}: prebuild refuses"
    assert_eq "$(calls_count 'build-release')" "0" "${variant}: nothing was built"
    cp "${FAKE_ROOT}/gate.backup" "${attestation}"
    rm -f "${RDIR}/release-${RVER}.state"
done
teardown_case
case_end

case_begin "build-release --candidate keeps a real dist, skips origin and refuses a second build"
setup_split candidate-build
cand="${FAKE_ROOT}/candidate"
mkdir -p "${cand}/scripts" "${cand}/docker/release-build"
cp "${REPO_ROOT}/scripts/build-release.sh" "${cand}/scripts/"
cp "${REPO_ROOT}/docker/release-build/Dockerfile" "${cand}/docker/release-build/Dockerfile" 2>/dev/null || printf 'FROM scratch\n' >"${cand}/docker/release-build/Dockerfile"
cp "${REPO_ROOT}/scripts/release-build/in-container.sh" "${cand}/scripts/release-build/in-container.sh" 2>/dev/null || {
    mkdir -p "${cand}/scripts/release-build"
    printf '#!/bin/sh\n' >"${cand}/scripts/release-build/in-container.sh"
}
printf 'channel = "stable"\n' >"${cand}/rust-toolchain.toml"
printf '[workspace]\n\n[workspace.package]\nversion = "1.1.0"\n' >"${cand}/Cargo.toml"
(
    cd "${cand}" || exit 1
    git init -q
    git add -A
    git commit -qm Начало
)
sha="$(git -C "${cand}" rev-parse HEAD)"
sha12="${sha:0:12}"
CANTERLOT_DOCKER=/bin/false
export CANTERLOT_DOCKER
rc=0
(cd "${cand}" && bash scripts/build-release.sh --candidate) >"${FAKE_ROOT}/candidate.out" 2>&1 || rc=$?
unset CANTERLOT_DOCKER
assert_eq "${rc}" "1" "a missing docker stops the candidate build"
assert_contains "${FAKE_ROOT}/candidate.out" "проверка тега на origin пропущена" "the candidate needs no origin tag"
assert_contains "${FAKE_ROOT}/candidate.out" "закрытая подготовка кандидата" "the candidate mode is named"
assert_eq "$(grep -c 'ls-remote' "${FAKE_ROOT}/candidate.out" || true)" "0" "origin is never asked for a tag"
mkdir -p "${cand}/.superpowers/deploy/dist/${sha12}"
rc=0
(cd "${cand}" && CANTERLOT_DOCKER=/bin/false bash scripts/build-release.sh --candidate) >"${FAKE_ROOT}/candidate2.out" 2>&1 || rc=$?
assert_eq "${rc}" "1" "an existing dist refuses a second candidate build"
assert_contains "${FAKE_ROOT}/candidate2.out" "уже существует" "the reason names the existing dist"
rc=0
(cd "${cand}" && bash scripts/build-release.sh --gate --candidate) >"${FAKE_ROOT}/candidate3.out" 2>&1 || rc=$?
assert_eq "${rc}" "2" "--gate and --candidate do not combine"
teardown_case
case_end

case_begin "the split path refuses a legacy state and a completed preparation is not activated by accident"
setup_split legacy-state
mkdir -p "${RDIR}"
printf 'format=1\nversion=%s\ntag=v%s\nsha=%s\nbackend=installer\n' "${RVER}" "${RVER}" \
    "$(git -C "${RREPO}" rev-parse HEAD)" >"${RDIR}/release-${RVER}.state"
run_split prebuild "${RVER}" --continue
assert_eq "${RREL_RC}" "2" "prebuild refuses a legacy state"
assert_contains "${FAKE_ROOT}/release.out" "not a split preparation" "the reason names the format mix"
rm -f "${RDIR}/release-${RVER}.state"
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "0" "the first activate passes"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "2" "a second activate without --continue is refused"
assert_contains "${FAKE_ROOT}/release.out" "activate already started" "the reason asks for --continue"
assert_eq "$(calls_count 'installer hub ')" "1" "the hub is not dispatched twice"
teardown_case
case_end

case_begin "an all-on-one-machine report is accepted with one job and pinned immutably"
setup_split all-mode
run_split prebuild "${RVER}"
run_split validate "${RVER}" --from-job "${JOB}"
assert_eq "${RREL_RC}" "0" "validate accepts an all-mode report"
sha_before="$(sha256sum "${RDIR}/split-${RVER}/compose-input.json" | cut -d' ' -f1)"
printf 'x\n' >>"${RDIR}/split-${RVER}/compose-input.json"
run_split validate "${RVER}" --from-job "${JOB}"
assert_eq "${RREL_RC}" "2" "a changed compose input is refused"
assert_contains "${FAKE_ROOT}/release.out" "pinned evidence compose_input changed" "the refusal names the input"
[ "${sha_before}" != "$(sha256sum "${RDIR}/split-${RVER}/compose-input.json" | cut -d' ' -f1)" ] && case_ok "the test really changed the input" || case_fail "the input did not change"
run_split stage "${RVER}" --from-job "${JOB}"
assert_eq "${RREL_RC}" "1" "stage refuses the changed input before the tag"
assert_eq "$(calls_count 'git tag')" "0" "no tag is created"
teardown_case
case_end


run_split_env() {
    local envs=$1
    shift
    RREL_RC=0
    # shellcheck disable=SC2086 # одна пара KEY=VALUE без пробелов
    (cd "${RREPO}" && env ${envs} bash scripts/release.sh "$@") >"${FAKE_ROOT}/release.out" 2>&1 || RREL_RC=$?
}

prepare_to_stage() {
    run_split prebuild "${RVER}"
    run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
}

case_begin "only a complete pre-dispatch refusal allows a new immutable activation window"
setup_split renew
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/hub-refuse"
run_split activate "${RVER}"
assert_eq "$(rstate phase_hub-update)/$(rstate hub_exit)/$(rstate hub_dispatched)" "refused/2/no" "the hub refused before dispatch"
assert_eq "$(calls_count 'publish-release')" "0" "a refusal never publishes"
old_receipt=$(rstate evidence_window)
old_log=$(rstate log_hub-update)
sha256sum "$old_receipt" "$old_log" >"${FAKE_ROOT}/proof.sha256"
rm -f "${FAKE_ROOT}/state/hub-refuse"
: >"${FAKE_ROOT}/state/interrupt-window"
run_split activate "${RVER}" --continue
assert_eq "$RREL_RC" "1" "interrupted renewal stops"
assert_eq "$(rstate evidence_window)" "$old_receipt" "a partial generation is never selected"
assert_eq "$(calls_count '^dispatch ')$(calls_count 'publish-release')" "00" "no dispatch or publication"
rm -f "${FAKE_ROOT}/state/interrupt-window"
run_split activate "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "a proven refusal can resume"
assert_eq "$(calls_count 'installer window ')" "3" "each retry opens a fresh window"
[[ "$(rstate evidence_window)" != "$old_receipt" ]] && case_ok "distinct receipt" || case_fail "old receipt reused"
sha256sum -c --quiet "${FAKE_ROOT}/proof.sha256" && case_ok "old proofs preserved" || case_fail "refusal proof overwritten"
assert_eq "$(calls_count '^dispatch ')$(calls_count 'installer worker ')$(calls_count 'publish-release')" "111" "one dispatch, worker and publication"
active="${RDIR}/installer-${RVER}/window-$(rstate window_generation)"
assert_contains "${FAKE_ROOT}/state/calls.log" "dispatch $active" "the new generation controls dispatch"
assert_eq "$(calls_count "^installer worker .*--session $active --origin")" "1" "the worker uses the final set"
teardown_case
case_end

case_begin "an incomplete or contradictory refusal never opens a new window"
setup_split refuse-unsafe
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/hub-refuse"
run_split activate "${RVER}"
rm -f "${FAKE_ROOT}/state/hub-refuse"
state="${RDIR}/release-${RVER}.state"
cp "$state" "$state.orig"
for edit in 's/^phase_hub-update=refused/phase_hub-update=started/' \
    's/^hub_dispatched=no/hub_dispatched=yes/' 's/^hub_update_exit=$/hub_update_exit=0/' \
    '/^hub_record=/d' '/^phase_hub-update=/d' '/^hub_exit=/d' \
    '$a phase_worker-update=started' 's/^window_sha256=./window_sha256=x/'; do
    sed "$edit" "$state.orig" >"$state"
    run_split activate "${RVER}" --continue
    assert_eq "$RREL_RC" "1" "$edit: refused"
done
cp "$state.orig" "$state"
orphan="$RDIR/installer-$RVER/window-9999"
mkdir -m 700 "$orphan"
echo dispatched=yes >"$orphan/hub-update.log"
run_split activate "${RVER}" --continue
assert_eq "$RREL_RC" "1" "an older refusal cannot override a later interrupted dispatch"
rm "$orphan/hub-update.log"
echo 'truncated' >"$(rstate log_hub-update)"
run_split activate "${RVER}" --continue
assert_eq "$RREL_RC" "1" "an altered refusal log is not evidence"
echo dispatched=yes >>"$(rstate log_hub-update)"
run_split activate "${RVER}" --continue
assert_eq "$RREL_RC" "1" "dispatch marker beats a refused state"
assert_eq "$(calls_count 'installer window ')$(calls_count '^dispatch ')$(calls_count 'publish-release')" "100" "no reopening, dispatch or publication"
teardown_case
case_end

case_begin "a corrected driver resumes a pre-generation refusal on the exact prepared checkout"
setup_split old-window
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
session="$RDIR/installer-$RVER"
receipt="$RDIR/split-$RVER/window.facts"
old_log="$RDIR/hub-update-$RVER.log"
: >"$FAKE_ROOT/state/old-window"
bash "$RREPO/scripts/deploy/installer.sh" window --session "$session" \
    --stable-sha256 "$(rstate stable_sha256)" --compat-sha256 "$(rstate compat_sha256)" >"$receipt"
rm -f "$FAKE_ROOT/state/old-window"
echo 'REFUSED: worker set changed before dispatch' >"$old_log"
echo '{"volid":"fixture"}' >"$session/snapshot.json"
cat >>"$RDIR/release-$RVER.state" <<EOF
split_phase_window=done 2026-01-01T00:00:00Z
split_phase_activate-prechecks=done 2026-01-01T00:00:00Z
evidence_window=$receipt
evidence_window_sha256=$(sha256sum "$receipt" | cut -d' ' -f1)
window_sha256=$(sha256sum "$session/window.facts" | cut -d' ' -f1)
baseline_sha256=$(sha256sum "$session/window.manifest" | cut -d' ' -f1)
log_hub-update=$old_log
phase_hub-update=refused 2026-01-01T00:00:01Z
hub_status=refused
hub_exit=2
hub_dispatched=no
hub_record=
hub_update_exit=
snapshot=fixture
EOF
sha256sum "$receipt" "$old_log" "$session"/{worker-executions.json,window.facts,window.manifest} >"$FAKE_ROOT/proof.sha256"
mkdir -p "$FAKE_ROOT/driver/scripts/deploy"
cp "$RREPO/scripts/release.sh" "$FAKE_ROOT/driver/scripts/"
cp "$RREPO/scripts/deploy/"{release-split.sh,installer.sh} "$FAKE_ROOT/driver/scripts/deploy/"
RREL_RC=0
(cd "$RREPO" && bash "$FAKE_ROOT/driver/scripts/release.sh" activate "$RVER" --continue --prepared-here) \
    >"$FAKE_ROOT/release.out" 2>&1 || RREL_RC=$?
assert_eq "$RREL_RC" "0" "the corrected driver accepts the old refusal"
assert_contains "$FAKE_ROOT/state/calls.log" "--previous-window $session " "the old baseline is used for retained executions"
assert_eq "$(calls_count '^dispatch ')" "1" "one dispatch"
sha256sum -c --quiet "$FAKE_ROOT/proof.sha256" && case_ok "old proofs preserved" || case_fail "prior proofs altered"
teardown_case
case_end

case_begin "a foreign local or remote tag at the same commit is refused before signing"
setup_split foreign-tag
prepare_to_stage
git -C "${RREPO}" tag -a "v${RVER}" -m "Чужой тег"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "a local foreign tag stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "foreign tag" "the refusal names the foreign tag"
assert_eq "$(calls_count 'git push')" "0" "nothing is pushed"
teardown_case

setup_split foreign-tag-remote
prepare_to_stage
git -C "${RREPO}" tag -a "v${RVER}" -m "Чужой тег"
git -C "${RREPO}" push -q origin "refs/tags/v${RVER}"
git -C "${RREPO}" tag -d "v${RVER}" >/dev/null
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "a remote foreign tag stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "foreign tag" "the refusal names the remote tag"
assert_eq "$(calls_count 'docker local push')" "0" "no image is published"
teardown_case
case_end

case_begin "stage refuses a dirty checkout, a moved origin or a concurrent main advance"
setup_split stage-pins
prepare_to_stage
printf 'dirty\n' >"${RREPO}/untracked-dirty"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "2" "an untracked file stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "worktree is dirty" "the refusal names the dirty tree"
rm -f "${RREPO}/untracked-dirty"
teardown_case

setup_split stage-origin
prepare_to_stage
git -C "${RREPO}" remote set-url origin "${FAKE_ROOT}/other-origin.git"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "2" "a changed origin stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "fetch destination changed" "the refusal names the origin pin"
teardown_case

setup_split stage-main-race
prepare_to_stage
head="$(git -C "${RREPO}" rev-parse HEAD)"
tree="$(git -C "${RREPO}" rev-parse "${head}^{tree}")"
other="$(git -C "${RREPO}" commit-tree "${tree}" -p "${head}" -m "чужой коммит")"
git -C "${RREPO}" push -q origin "${other}:refs/heads/main"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "a concurrent main advance stops the push"
assert_eq "$(git --git-dir="${FAKE_ROOT}/origin.git" rev-parse refs/heads/main)" "${other}" "main was not overwritten"
assert_eq "$(git --git-dir="${FAKE_ROOT}/origin.git" rev-parse -q --verify "refs/tags/v${RVER}" || true)" "" "the tag was not pushed atomically"
teardown_case
case_end

case_begin "stage refuses a changed DIST_ROOT and an unverified pre-existing dist"
setup_split stage-distroot
prepare_to_stage
run_split_env "CANTERLOT_DIST_ROOT=${FAKE_ROOT}/other-dist" stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "2" "a changed dist root stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "CANTERLOT_DIST_ROOT" "the refusal names the dist root"
teardown_case

setup_split unverified-dist
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
mkdir -p "${RDIR}/dist/${sha12}/publish"
printf 'self-consistent but unverified\n' >"${RDIR}/dist/${sha12}/RELEASE"
printf 'format=1\n' >"${RDIR}/dist/${sha12}/EXPECT"
(cd "${RDIR}/dist/${sha12}" && sha256sum RELEASE EXPECT >SHA256SUMS)
run_split prebuild "${RVER}"
assert_eq "${RREL_RC}" "1" "prebuild refuses a dist without a build receipt"
assert_contains "${FAKE_ROOT}/release.out" "without a build receipt" "the reason names the missing receipt"
teardown_case
case_end

case_begin "the verified Compose report survives job retention, is bound to the job pair and cannot be replaced"
setup_split proof-retention
prepare_to_stage
verifies="$(calls_count 'runner verify')"
: >"${FAKE_ROOT}/state/verify-fail"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "0" "stage uses the pinned report without job outputs"
assert_eq "$(calls_count 'runner verify')" "${verifies}" "the runner is not called again"
assert_eq "$(rres status)" "prepared" "the preparation reaches prepared"
teardown_case

setup_split proof-other-jobs
prepare_to_stage
run_split stage "${RVER}" --from-job "01900000-0000-7000-8000-0000000000cc" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "another job pair is refused"
assert_contains "${FAKE_ROOT}/release.out" "job pair" "the refusal names the job pair"
assert_eq "$(calls_count 'git tag')" "0" "no tag is created"
teardown_case

setup_split proof-after-stage
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split validate "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "2" "validate refuses after stage"
assert_contains "${FAKE_ROOT}/release.out" "validate only runs before stage" "the reason names the transition"
teardown_case
case_end

case_begin "activate refuses a changed installer preflight fact before the hub"
setup_split preflight-tamper
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
printf 'tampered=yes\n' >>"${RDIR}/installer-${RVER}/preflight.facts"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "1" "activate stops"
assert_eq "$(rres status)/$(rres published)" "activate_failed/no" "nothing is published"
assert_eq "$(calls_count 'installer hub ')" "0" "the hub is not dispatched"
assert_contains "${FAKE_ROOT}/release.out" "preflight facts differ" "the refusal names the preflight facts"
teardown_case
case_end

case_begin "a missing image evidence is a loud refusal, never an empty image loop"
setup_split missing-image-evidence
prepare_to_stage
rm -f "${RDIR}/split-${RVER}/images.ids.json"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "the stage stops"
assert_contains "${FAKE_ROOT}/release.out" "pinned evidence images_ids" "the refusal names the missing evidence"
assert_eq "$(calls_count 'git tag')" "0" "no tag is created"
teardown_case
case_end

case_begin "registry credentials are gone before hub and worker dispatch, including interruption"
setup_split registry-guard
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "0" "activate exits 0"
if grep -qE ' (1|[2-9][0-9]*)' "${FAKE_ROOT}/state/secrets-at-dispatch"; then
    case_fail "registry credentials were on disk at dispatch: $(cat "${FAKE_ROOT}/state/secrets-at-dispatch")"
else
    case_ok "no registry credentials at hub or worker dispatch"
fi
teardown_case

setup_split registry-interrupt
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
: >"${FAKE_ROOT}/state/hub-lost"
run_split activate "${RVER}"
assert_eq "$(rres status)" "installer_unknown" "the hub interruption is ambiguous"
if grep -qE ' (1|[2-9][0-9]*)' "${FAKE_ROOT}/state/secrets-at-dispatch"; then
    case_fail "registry credentials were on disk at the interrupted dispatch"
else
    case_ok "no registry credentials at the interrupted dispatch"
fi
teardown_case
case_end

case_begin "publication destinations are pinned, previous release is re-evaluated and duplicate gate fields refuse"
setup_split publication-empty
prepare_to_stage
run_split_env "CANTERLOT_GITHUB_REPO=" stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "2" "an empty GitHub repository stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "publication destinations" "the refusal names publication"
assert_eq "$(calls_count 'git tag')" "0" "no tag is created"
teardown_case

setup_split previous-moved
prepare_to_stage
gh_releases "v1.0.5:compose" "v1.0.9:compose"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "a newer previous release stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "previous published compose release moved" "the refusal names the move"
teardown_case

setup_split gate-duplicate
attestation="${RREPO}/.superpowers/gate/$(git -C "${RREPO}" rev-parse HEAD).ok"
printf 'sha=%s\n' "$(git -C "${RREPO}" rev-parse HEAD)" >>"${attestation}"
run_split prebuild "${RVER}"
assert_eq "${RREL_RC}" "2" "a duplicate gate sha refuses the preparation"
assert_contains "${FAKE_ROOT}/release.out" "repeats the key sha" "the refusal names the duplicate"
teardown_case
case_end

case_begin "a completed activation with --continue only reports and never publishes again"
setup_split activate-repeat
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
run_split activate "${RVER}"
assert_eq "${RREL_RC}" "0" "the first activation passes"
: >"${FAKE_ROOT}/state/calls.log"
run_split activate "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "the completed activation reports success"
assert_eq "$(calls_count 'installer window ')$(calls_count 'installer hub ')$(calls_count 'installer worker ')$(calls_count 'publish-release')$(calls_count 'canterlot-hub:latest')" "00000" "nothing is repeated"
assert_eq "$(rres status)/$(rres published)" "done/yes" "the result stays done and published"
teardown_case
case_end

case_begin "a journal write failure is reported as code 4, not as success"
setup_split journal-fail
mkdir -p "${RDIR}/pilot-deploy-log.md"
run_split prebuild "${RVER}"
assert_eq "${RREL_RC}" "4" "the run reports the journal failure"
assert_eq "$(rres status)" "reporting_failed" "the result does not claim awaiting_compose"
assert_not_contains "${FAKE_ROOT}/release.out" "release AWAITING_COMPOSE" "no success line is printed"
teardown_case
case_end

case_begin "a legacy phase_push-images mark does not replace the split enriched evidence"
setup_split legacy-push-phase
prepare_to_stage
printf 'phase_push-images=done 2026-01-01T00:00:00Z\n' >>"${RDIR}/release-${RVER}.state"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "0" "the stage still pushes the versioned images"
assert_eq "$(calls_count 'docker local push git.fenicu.com/fenicu/canterlot-')" "5" "all five images are pushed by the split phase"
assert_eq "$(rres status)" "prepared" "the split evidence is written"
teardown_case
case_end

case_begin "an interrupted stage-assets exchange restores the pinned original when only the backup remains"
setup_split assets-restore
prepare_to_stage
: >"${FAKE_ROOT}/state/payload-drift"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "$(rstate split_phase_stage-assets)" "done" "stage-assets completed"
rm -f "${FAKE_ROOT}/state/payload-drift"
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
backup="${RDIR}/split-${RVER}/dist-before-assets"
[ -d "${backup}" ] && case_ok "the private backup exists" || case_fail "no private backup"
python3 - "${RDIR}/release-${RVER}.state" <<'STATE_EOF'
import sys
path = sys.argv[1]
lines = open(path, encoding="utf-8").read().splitlines()
open(path, "w", encoding="utf-8").write("\n".join(
    "" if line.startswith("split_phase_stage-assets=") else line for line in lines) + "\n")
STATE_EOF
rm -rf "${RDIR}/dist/${sha12}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}" --continue
assert_eq "${RREL_RC}" "0" "the resume restores the original and finishes"
assert_eq "$(rres status)" "prepared" "the preparation reaches prepared"
[ -f "${RDIR}/dist/${sha12}/assets.inventory" ] && case_ok "the final dist is present" || case_fail "no final dist"
[ -d "${backup}" ] && case_ok "the restored original is kept as the private backup" || case_fail "the backup was lost"
teardown_case
case_end

case_begin "an interrupted stage-assets exchange stops on an ambiguous destination without deleting either copy"
setup_split assets-ambiguous
prepare_to_stage
: >"${FAKE_ROOT}/state/payload-drift"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "the stage stops at the payload"
assert_eq "$(rstate split_phase_stage-assets)" "done" "stage-assets itself completed"
rm -f "${FAKE_ROOT}/state/payload-drift"
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
backup="${RDIR}/split-${RVER}/dist-before-assets"
[ -d "${backup}" ] && case_ok "the private backup exists" || case_fail "no private backup"
python3 - "${RDIR}/release-${RVER}.state" <<'STATE_EOF'
import sys
path = sys.argv[1]
lines = open(path, encoding="utf-8").read().splitlines()
open(path, "w", encoding="utf-8").write("\n".join(
    "" if line.startswith("split_phase_stage-assets=") else line for line in lines) + "\n")
STATE_EOF
rm -rf "${RDIR}/dist/${sha12}"
mkdir -p "${RDIR}/dist/${sha12}/publish"
printf 'sentinel\n' >"${RDIR}/dist/${sha12}/SENTINEL"
printf 'published copy\n' >"${RDIR}/dist/${sha12}/publish/UNEXPECTED"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}" --continue
assert_eq "${RREL_RC}" "1" "the ambiguous layout stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "stage-assets changed an unexpected path" "the refusal names the unexpected change"
[ -f "${RDIR}/dist/${sha12}/SENTINEL" ] && case_ok "the destination sentinel was not deleted" || case_fail "the destination was deleted"
[ -d "${backup}" ] && case_ok "the private backup was not deleted" || case_fail "the backup was deleted"
teardown_case
case_end

case_begin "stage-assets refuses an extra file and never replaces the original dist"
setup_split assets-allowlist
cp "${REPO_ROOT}/scripts/compose/release-assets.sh" "${RREPO}/scripts/compose/release-assets.real"
cat >"${RREPO}/scripts/compose/release-assets.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
args=("$@")
bash "$(dirname "$0")/release-assets.real" "${args[@]}"
for ((i = 0; i < ${#args[@]}; i++)); do [ "${args[i]}" != --dist ] || printf 'extra\n' >"${args[i + 1]}/publish/UNEXPECTED"; done
EOF
chmod +x "${RREPO}/scripts/compose/release-assets.sh"
git -C "${RREPO}" add -A
git -C "${RREPO}" commit -qm "Подмена release-assets"
attest_head
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "an unexpected stage-assets file stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "unexpected path ./publish/UNEXPECTED" "the refusal names the extra path"
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
[ ! -e "${RDIR}/dist/${sha12}/publish/UNEXPECTED" ] && case_ok "the original dist was not replaced" || case_fail "the extra file reached the dist"
teardown_case
case_end

case_begin "the real gate format with repeated summary, runner, source, job and flaky lines is accepted"
setup_split gate-repeatable
attestation="${RREPO}/.superpowers/gate/$(git -C "${RREPO}" rev-parse HEAD).ok"
{
    printf 'summary=first summary line\n'
    printf 'summary=second summary line\n'
    printf 'summary=third summary line\n'
    printf 'runner=runner-a\n'
    printf 'source=job\n'
    printf 'job=%s\n' "${JOB}"
    printf 'flaky=test_one\n'
    printf 'flaky=test_two\n'
} >>"${attestation}"
run_split prebuild "${RVER}"
assert_eq "${RREL_RC}" "0" "the repeated non-authoritative gate keys are accepted"
assert_eq "$(rres status)" "awaiting_compose" "the preparation completes"
teardown_case
case_end

case_begin "an interrupted enriched images file resumes only when it exactly matches the checked ids and digests"
setup_split images-resume
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "0" "the first stage completes"
python3 - "${RDIR}/release-${RVER}.state" <<'STATE_EOF'
import sys
path = sys.argv[1]
lines = open(path, encoding="utf-8").read().splitlines()
open(path, "w", encoding="utf-8").write("\n".join(
    "" if line.startswith("split_phase_push-images=") else line for line in lines) + "\n")
STATE_EOF
: >"${FAKE_ROOT}/state/calls.log"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}" --continue
assert_eq "${RREL_RC}" "0" "an equivalent leftover is resumed"
assert_eq "$(rres status)" "prepared" "the preparation stays prepared"
assert_eq "$(calls_count 'docker local push git.fenicu.com/fenicu/canterlot-')" "0" "already pushed images are not re-pushed"
teardown_case

setup_split images-mismatch
prepare_to_stage
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
python3 - "${RDIR}/release-${RVER}.state" <<'STATE_EOF'
import sys
path = sys.argv[1]
lines = open(path, encoding="utf-8").read().splitlines()
open(path, "w", encoding="utf-8").write("\n".join(
    "" if line.startswith("split_phase_push-images=") else line for line in lines) + "\n")
STATE_EOF
final="${RDIR}/split-${RVER}/images.final.json"
python3 - "${final}" <<'STATE_EOF'
import json, sys
path = sys.argv[1]
doc = json.load(open(path, encoding="utf-8"))
doc["hub"]["id"] = "sha256:" + "0" * 64
open(path, "w", encoding="utf-8").write(json.dumps(doc) + "\n")
STATE_EOF
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}" --continue
assert_eq "${RREL_RC}" "1" "a mismatched leftover is refused"
assert_contains "${FAKE_ROOT}/release.out" "differs from the checked images" "the refusal names the mismatch"
teardown_case
case_end

case_begin "the scan receipt and log are re-verified on stage before the tag"
setup_split scan-stage
prepare_to_stage
printf 'tampered\n' >>"${RDIR}/split-${RVER}/scan.receipt"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "a changed scan receipt stops the stage"
assert_eq "$(calls_count 'git tag')" "0" "no tag is created"
assert_contains "${FAKE_ROOT}/release.out" "pinned evidence scan changed" "the refusal names the scan evidence"
teardown_case
case_end

case_begin "a stray dist backup cannot bypass the original inventory before the first public step"
setup_split stray-backup
prepare_to_stage
sha12="$(git -C "${RREPO}" rev-parse --short=12 HEAD)"
cp -a "${RDIR}/dist/${sha12}" "${RDIR}/split-${RVER}/dist-before-assets"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "the duplicate original backup stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "both exist" "the refusal names the ambiguous layout"
assert_eq "$(calls_count 'git tag')" "0" "no tag is created"
teardown_case
case_end

case_begin "a tag that appeared after the intent without a pinned object requires manual review"
setup_split tag-unpinned
prepare_to_stage
intent="${RDIR}/split-${RVER}/tag-intent"
sha="$(git -C "${RREPO}" rev-parse HEAD)"
printf 'format=1\ntag=v%s\nsha=%s\nversion=%s\npreparation_id=%s\n' "${RVER}" "${sha}" "${RVER}" "$(rstate preparation_id)" >"${intent}"
printf 'evidence_tag_intent=%s\nevidence_tag_intent_sha256=%s\n' "${intent}" "$(sha256sum "${intent}" | cut -d' ' -f1)" >>"${RDIR}/release-${RVER}.state"
git -C "${RREPO}" tag -a "v${RVER}" "${sha}" -m "Версия ${RVER}"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "1" "an unpinned tag object stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "never pinned" "the refusal asks for manual review"
teardown_case
case_end

case_begin "origin push destination is pinned by fingerprint and never echoed raw"
setup_split origin-push
prepare_to_stage
origin_url="$(git -C "${RREPO}" remote get-url origin)"
git -C "${RREPO}" remote set-url --push origin "${FAKE_ROOT}/other-push.git"
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "2" "a changed push destination stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "push destination changed" "the refusal names the push pin"
if grep -RqsF "${origin_url}" "${RDIR}/release-${RVER}.state" "${RDIR}/release-${RVER}.log"; then
    case_fail "the raw origin URL was written to state or log"
else
    case_ok "the raw origin URL is not written to state or log"
fi
teardown_case
case_end

case_begin "missing publication pins on resume are a loud refusal"
setup_split missing-publication-pin
prepare_to_stage
python3 - "${RDIR}/release-${RVER}.state" <<'STATE_EOF'
import sys
path = sys.argv[1]
lines = open(path, encoding="utf-8").read().splitlines()
open(path, "w", encoding="utf-8").write("\n".join(
    "" if line.startswith("github_repo=") else line for line in lines) + "\n")
STATE_EOF
run_split stage "${RVER}" --from-job "${JOB}" --updater-job "${UPDATER_JOB}"
assert_eq "${RREL_RC}" "2" "a missing publication pin stops the stage"
assert_contains "${FAKE_ROOT}/release.out" "split state is incomplete" "the reason names the pin"
teardown_case
case_end

printf '\nrelease-split: %s passed, %s failed\n' "${PASS_COUNT}" "${FAIL_COUNT}"
[ "${FAIL_COUNT}" = "0" ]
