#!/usr/bin/env bash
# shellcheck disable=SC2034 # Переменные читает подключённая библиотека.
# Только внутри sandbox.sh. Берём функции, но не точку входа выпуска.
set -euo pipefail
[[ $PWD == /work && -f /driver/scripts/deploy/release-split.sh && -f imported ]]
exec 3>&1 1>&2
# shellcheck disable=SC1090,SC1091
source <(sed -n '94,98p;275,305p' /driver/scripts/release.sh)
# shellcheck disable=SC1091
source /driver/scripts/deploy/release-split.sh
SPLIT_CMD=$1 ATTEMPT=$2 PREPARE_ID=$3 fault=$4
VER=1.78.1 TAG=v1.78.1 SHA12=${SHA:0:12} PREVIOUS_TAG=v1.78.0
STATE_DIR=/work STATE=/work/state JOURNAL=/work/journal LOG=/work/log DIST_ROOT=/work/dist
RESULT=/work/result ATTEMPT_RESULT=/work/result.$ATTEMPT CURRENT_PHASE=entry CONTINUE=0
STARTED_AT=$(ts)
SPLIT_FROM_JOB=00000000-0000-0000-0000-000000000001
SPLIT_UPDATER_JOB=00000000-0000-0000-0000-000000000002
if [[ $fault == wrong-job ]]; then SPLIT_FROM_JOB+=-2; fi
if [[ $fault == result-loss ]]; then ATTEMPT_RESULT=''; fi
if [[ $fault == resume ]]; then CONTINUE=1; fi

# Граница получателя — канал вне доступного этому процессу каталога.
event() { printf '%s\n' "$1" >&3; }
log() {
    if [[ $1 == 'split phase proof: done' ]]; then event proof; fi
    printf '%s\n' "$*"
}
print_owner_checklist() { :; }
split_origin() { :; }
split_check_checkout() { [[ $(git -C /product rev-parse HEAD) == "$SHA" ]]; }
split_check_dist_root() { :; }
split_check_publication() { :; }
split_check_registry_login() { :; }
split_check_gate() {
    if ! grep -Fxq 'test_seams=dispatch' imported || ! grep -Fxq "sha=$SHA" imported; then
        split_refuse 'not a dispatch input'
    fi
    [[ $(state_get gate_sha256) == "$(sha256sum imported | cut -d' ' -f1)" ]] || split_refuse 'changed dispatch input'
}
split_prebuild_preconditions() {
    mkdir "$(split_dir)" scripts scripts/compose-e2e
    cp /tests/runner.sh scripts/compose-e2e/runner.sh
    chmod +x scripts/compose-e2e/runner.sh
    state_set_many mode split format 2 backend installer version "$VER" tag "$TAG" sha "$SHA" \
        preparation_id "$PREPARE_ID" gate_sha256 "$(sha256sum imported | cut -d' ' -f1)" dist_root "$DIST_ROOT" \
        origin_fetch_fingerprint mock origin_push_fingerprint mock github_repo mock registry mock mirror_registry mock site_origin mock
    split_check_gate
}

# Инвентарь и результаты сборок синтетические; проверка целостности и привязка
# сохранённого отчёта к входу, двум попыткам и образам остаются штатными.
pin() {
    printf 'synthetic %s %s\n' "$1" "$SHA" >"$1.mock"
    split_store "$1" "$1.mock"
}
split_phase_build() {
    if [[ -f cache/manifest ]]; then event hit; else event miss; fi
    cp /product/cli/cli-manifest.json cache/manifest
    event build
}
split_phase_inventory() { pin dist_original; event inventory; }
split_phase_images() { split_store images_ids /work/images.json; event images; }
split_phase_scan() {
    printf 'synthetic\n' >scan.log
    state_set log_scan scan.log
    printf 'sha=%s\nversion=%s\nimages_sha256=%s\nlog_sha256=%s\n' "$SHA" "$VER" \
        "$(state_get evidence_images_ids_sha256)" "$(sha256sum scan.log | cut -d' ' -f1)" >scan
    split_store scan scan
    event scan
}
split_phase_previous() { split_store images_previous /work/previous.json; event previous; }
split_phase_compat() { pin compat; event compat; }
split_phase_stable() { pin stable; event stable; }
split_phase_recheck() { event recheck; }
split_phase_tag() { event tag; }
split_phase_push() { event push; }
split_phase_push_images() { event registry-a; event registry-b; }
split_phase_stage_assets() { pin images_final; pin final_dist_inventory; event assets; }
split_phase_payload() { pin preflight; event payload; }
split_phase_stage_installer() { pin stage; event stage-installer; }
split_verify_preflight_files() { :; }
split_restore_window() { :; }
split_phase_activate_prechecks() { event prechecks; }
split_phase_window() { event window; }
phase_hub_update() { event hub; }
phase_worker_update() { event worker; }
phase_proxy() { event proxy; }
phase_publish() { event publish-a; event publish-b; state_set phase_publish 'done'; }
phase_promote() { event latest-a; event latest-b; }

case $SPLIT_CMD in
    prebuild) split_prebuild ;;
    validate) export fault; split_validate ;;
    stage) split_stage ;;
    activate) split_activate ;;
    *) exit 2 ;;
esac
