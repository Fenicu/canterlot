# shellcheck shell=bash
# shellcheck disable=SC2016,SC2034,SC2154,SC2015
# Раздельный выпуск: prebuild/validate/stage/activate для принятого хоста
# установщика (docs/deploy/pilot.md, «Раздельная подготовка»). Подключается
# scripts/release.sh после общих помощников состояния; не исполняемый файл.
#
# Почему отдельная библиотека: общий ship остаётся однопроходным и неизменным,
# а раздельный путь добавляет неизменяемые доказательства подготовки и короткое
# окно переключения. Оба пути делят release.lock, состояние версии и попытки.

SPLIT=0
SPLIT_CMD=""
SPLIT_DIR=""
PREPARE_ID=""
SPLIT_FROM_JOB=""
SPLIT_UPDATER_JOB=""
SPLIT_STARTED_EPOCH=0
SPLIT_ACTIVATE_EPOCH=0
PREVIOUS_TAG=""

split_usage() {
    cat >&2 <<'EOF'
Использование:
  scripts/release.sh prebuild X.Y.Z [--continue]
  scripts/release.sh validate X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
  scripts/release.sh stage X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
  scripts/release.sh activate X.Y.Z [--continue]
EOF
    exit 2
}

split_dir() { printf '%s/split-%s' "$STATE_DIR" "$VER"; }
split_ev() { printf '%s/%s' "$(split_dir)" "$1"; }
split_now() { printf '%s' "$SECONDS"; }
split_elapsed() { printf '%s' "$(( $(split_now) - $1 ))"; }

# --- неизменяемые доказательства ---------------------------------------------------

# Запоминает путь и sha256 файла доказательства. Только обычный файл: ссылка не
# становится доказательством.
split_store() {
    local key=$1 file=$2 hash
    [[ -f $file && ! -L $file ]] || split_fail "the evidence file $file is missing or is a symlink"
    hash=$(sha256sum "$file" | cut -d' ' -f1)
    [[ $hash =~ ^[0-9a-f]{64}$ ]] || split_fail "cannot hash the evidence file $file"
    state_set_many "evidence_${key}" "$file" "evidence_${key}_sha256" "$hash" \
        || split_fail "cannot record the evidence $key in $STATE"
}

split_require() {
    local key=$1 path hash actual
    path=$(state_get "evidence_$key")
    hash=$(state_get "evidence_${key}_sha256")
    [[ -n $path && -f $path && ! -L $path ]] \
        || split_fail "the pinned evidence $key is missing from $path; refusing to reconstruct it"
    actual=$(sha256sum "$path" | cut -d' ' -f1)
    [[ $actual == "$hash" ]] \
        || split_fail "the pinned evidence $key changed ($actual, pinned $hash); a preparation must not be altered"
    printf '%s' "$path"
}

# Полный перечень dist с sha256 (включая EXPECT) — так проверяется неизменность
# исходного dist до и после stage-assets.
split_inventory() {
    local dir=$1 out=$2
    [[ -d $dir ]] || split_fail "the dist directory $dir is missing"
    (cd "$dir" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum) >"$out" \
        || split_fail "cannot inventory $dir"
    [[ -s $out ]] || split_fail "the inventory of $dir is empty"
}

# --- состояние и итог ---------------------------------------------------------------

split_phase() {
    local value
    value=$(state_get "split_phase_$1")
    [[ -n $value ]] || value=$(state_get "phase_$1")
    printf '%s\n' "$value" | awk '{print $1}'
}
split_phase_set() {
    state_set "split_phase_$1" "$2 $(ts)" || split_fail "cannot record split phase $1"
    log "split phase $1: $2"
}

split_require_mode() {
    [[ $(state_get mode) == split && $(state_get format) == 2 ]] \
        || split_refuse "the saved state $STATE is not a split release state; start with prebuild"
}

split_gate_hash() {
    local file=$GATE_DIR/$SHA.ok hash
    [[ -f $file ]] || split_refuse "no gate attestation for $SHA ($file): run scripts/gate.sh"
    [[ $(kv "$file" sha) == "$SHA" ]] || split_refuse "the gate attestation $file belongs to another commit"
    hash=$(sha256sum "$file" | cut -d' ' -f1)
    [[ $hash =~ ^[0-9a-f]{64}$ ]] || split_refuse "cannot hash the gate attestation $file"
    SPLIT_GATE_HASH=$hash
    printf '%s' "$hash"
}

# Гейт проверяется по полям, а не по одному факту наличия файла. В этом выпуске
# меняется обвязка выката, поэтому deploy_exit обязан быть 0; stress допускается
# пропущенным по правилам гейта, release_build_exit может отсутствовать у
# настоящего результата раннера.
split_check_gate() {
    local file="$GATE_DIR/$SHA.ok" key value seen=0
    local -A have=()
    [[ -f $file ]] || split_refuse "no gate attestation for $SHA ($file): run scripts/gate.sh"
    while IFS='=' read -r key value; do
        case "$key" in
            sha) seen=1; have[sha]=1; [[ $value == "$SHA" ]] || split_refuse "the gate attestation was written for $value, not $SHA" ;;
            test_seams | *_seam*) split_refuse "the gate attestation records a test seam ($key=$value): run a real gate" ;;
            npm_ci_exit | check_exit | web_exit | deploy_exit)
                have[$key]=1
                [[ $value == 0 ]] || split_refuse "the gate attestation records $key=$value" ;;
            stress_exit)
                have[$key]=1
                case "$value" in 0 | skipped) ;; *) split_refuse "the gate attestation records $key=$value" ;; esac ;;
            release_build_exit)
                case "$value" in 0 | skipped) ;; *) split_refuse "the gate attestation records $key=$value" ;; esac ;;
            *_exit)
                [[ $value == 0 ]] || split_refuse "the gate attestation records $key=$value" ;;
        esac
    done <"$file"
    ((seen == 1)) || split_refuse "the gate attestation has no sha line"
    for key in npm_ci_exit check_exit web_exit deploy_exit stress_exit; do
        [[ -n ${have[$key]:-} ]] || split_refuse "the gate attestation has no $key field"
    done
    split_gate_hash >/dev/null
    [[ -z $(state_get gate_sha256) || $(state_get gate_sha256) == "$SPLIT_GATE_HASH" ]] \
        || split_refuse "the gate attestation changed since the preparation was pinned"
}

split_write_result() {
    local status=$1 code=$2 reason=$3 tmp link pending
    [[ -n $ATTEMPT_RESULT ]] || return 1
    case "$status" in
        awaiting_compose) pending="run the compose matrix through job_run, then validate and stage; nothing is public" ;;
        prepared) pending="owner word required: scripts/release.sh activate $VER (tag and versioned images are already public; the installation is not switched)" ;;
        done) pending="EXPECTED_LOGIN=<owner login> scripts/check-proxy.sh ${SITE_ORIGIN_EFF:-<origin>} --positive --installer (orchestrator); owner checklist (authenticated checks)" ;;
        *) pending="stopped: $reason" ;;
    esac
    tmp="$ATTEMPT_RESULT.tmp.$$"
    {
        printf '%s=%s\n' \
            format 2 \
            mode split \
            command "$SPLIT_CMD" \
            attempt "$ATTEMPT" \
            version "$VER" \
            tag "$TAG" \
            sha "$SHA" \
            backend "${BACKEND:-installer}" \
            preparation_id "$PREPARE_ID" \
            status "$status" \
            exit_code "$code" \
            reason "$(one_line "$reason")" \
            phase "$CURRENT_PHASE" \
            continued "$([[ $CONTINUE == 1 ]] && echo yes || echo no)" \
            started_at "$STARTED_AT" \
            finished_at "$(ts)" \
            published "${PUBLISHED:-no}" \
            pending "$pending" \
            gate_sha256 "$(state_get gate_sha256)" \
            compose_input "$(state_get evidence_compose_input)" \
            compose_input_sha256 "$(state_get evidence_compose_input_sha256)" \
            compose_summary "$(state_get evidence_verified)" \
            compose_summary_sha256 "$(state_get evidence_verified_sha256)" \
            compose_job "$SPLIT_FROM_JOB" \
            compose_updater_job "$SPLIT_UPDATER_JOB" \
            previous_tag "$(state_get previous_tag)" \
            previous_version "$(state_get previous_version)" \
            dist "$DIST_ROOT/$SHA12" \
            final_dist_inventory "$(state_get evidence_final_dist_inventory)" \
            compat_sha256 "$(state_get compat_sha256)" \
            stable_sha256 "$(state_get stable_sha256)" \
            preflight_sha256 "$(state_get preflight_sha256)" \
            window_sha256 "$(state_get window_sha256)" \
            baseline_sha256 "$(state_get baseline_sha256)" \
            stage_dir "$(state_get stage_dir)" \
            installer_hub_record "$(state_get hub_record)" \
            installer_hub_update_exit "$(state_get hub_update_exit)" \
            installer_worker_record "$(state_get worker_record)" \
            installer_worker_update_exit "$(state_get worker_update_exit)" \
            timing_worker_s "$(state_get timing_worker_s)" \
            timing_publish_s "$(state_get timing_publish_s)" \
            timing_total_s "$(state_get timing_total_s)" \
            timing_command_s "$(state_get timing_command_s)" \
            log "$LOG" \
            state "$STATE" \
            journal "$JOURNAL"
    } >"$tmp" || return 1
    mv -f "$tmp" "$ATTEMPT_RESULT" || return 1
    link="$RESULT.tmp.$$"
    ln -sfn "${ATTEMPT_RESULT##*/}" "$link" || return 1
    mv -fT "$link" "$RESULT" || return 1
}

split_journal_brief() {
    local status=$1 code=$2 reason=$3
    printf '\n### release.sh %s %s attempt %s: %s (exit %s), %s UTC\n\n%s. Result `%s`, log `%s`.\n' \
        "$SPLIT_CMD" "$VER" "${ATTEMPT:-?}" "$status" "$code" "$(date -u '+%d.%m, %H:%M')" \
        "$(one_line "$reason")" "${ATTEMPT_RESULT:-$RESULT}" "$LOG" >>"$JOURNAL" 2>/dev/null || true
}

split_append_journal() {
    local status=$1 reason=$2 p
    {
        printf '\n## Split release %s (`%s`) by scripts/release.sh %s: %s, %s UTC\n\n' \
            "$VER" "$SHA12" "$SPLIT_CMD" "$status" "$(date -u '+%d.%m, %H:%M')"
        printf 'Release: `%s` (`%s`, tag `%s`); preparation `%s`; dist `%s`.\n\n' \
            "$SHA12" "$SHA" "$TAG" "${PREPARE_ID:-none}" "$DIST_ROOT/$SHA12"
        printf '**Result: %s: %s.**\n\n### Phases\n' "$status" "$reason"
        for p in "${PHASES[@]}"; do
            printf -- '- %s: %s\n' "$p" "$(state_get "split_phase_$p" || true)"
        done
        printf '\n### Evidence\n'
        printf -- '- compose input `%s` (`%s`)\n' "$(state_get evidence_compose_input)" "$(state_get evidence_compose_input_sha256)"
        printf -- '- verified report `%s` (`%s`), jobs `%s`/`%s`\n' \
            "$(state_get evidence_verified)" "$(state_get evidence_verified_sha256)" "$SPLIT_FROM_JOB" "$SPLIT_UPDATER_JOB"
        printf -- '- images `%s`; previous `%s` (`%s`)\n' \
            "$(state_get evidence_images_ids)" "$(state_get previous_tag)" "$(state_get evidence_images_previous)"
        printf -- '- compat `%s`; stable `%s`; preflight `%s`; window `%s`; baseline `%s`\n' \
            "$(state_get compat_sha256)" "$(state_get stable_sha256)" "$(state_get preflight_sha256)" \
            "$(state_get window_sha256)" "$(state_get baseline_sha256)"
        printf -- '- staging `%s`\n' "$(state_get stage_dir)"
        if [[ -n $(state_get timing_total_s) ]]; then
            printf -- '- timing: worker+proxy %s s, published %s s, total %s s\n' \
                "$(state_get timing_worker_s)" "$(state_get timing_publish_s)" "$(state_get timing_total_s)"
        elif [[ -n $(state_get timing_command_s) ]]; then
            printf -- '- timing: %s took %s s\n' "$SPLIT_CMD" "$(state_get timing_command_s)"
        fi
        printf '\n### Logs\n- release: `%s`; state `%s`; result `%s`\n' "$LOG" "$STATE" "$RESULT"
        for p in build images scan previous input verify push-images stage-assets; do
            printf -- '- %s: `%s`\n' "$p" "$(state_get "log_$p")"
        done
        printf '\n### Left for the owner\n'
        case "$status" in
            awaiting_compose) printf -- '- run the compose matrix through job_run, then `validate` and `stage`\n' ;;
            prepared) printf -- '- prepared only; no publication, no update. `activate` needs the owner word\n' ;;
            done) printf -- '- pending: `EXPECTED_LOGIN=<owner login> scripts/check-proxy.sh %s --positive --installer`\n' "${SITE_ORIGIN_EFF:-<origin>}" ;;
            *) printf -- '- stopped: %s\n' "$reason" ;;
        esac
    } >>"$JOURNAL" 2>/dev/null || true
}

split_record_attempt() {
    local status=$1 code=$2 reason=$3
    trap '' INT TERM
    FINISHED=1
    set +e
    split_journal_brief "$status" "$code" "$reason"
    split_write_result "$status" "$code" "$reason" || code=4
    FINISH_CODE=$code
}

split_finish_record() {
    local status=$1 code=$2 reason=$3
    trap '' INT TERM
    FINISHED=1
    set +e
    if [[ $SPLIT_CMD != activate && $SPLIT_STARTED_EPOCH -gt 0 ]]; then
        state_set timing_command_s "$(split_elapsed "$SPLIT_STARTED_EPOCH")"
    fi
    split_append_journal "$status" "$reason"
    state_set last_status "$status"
    split_write_result "$status" "$code" "$reason" || code=4
    FINISH_CODE=$code
    case "$status" in
        awaiting_compose)
            log "release AWAITING_COMPOSE: $VER ($SHA12) prepared privately; compose input $(state_get evidence_compose_input); published: no"
            ;;
        prepared)
            log "release PREPARED: $VER ($SHA12) tagged, images and payload staged; nothing published or installed; owner word is required for activate"
            ;;
        done)
            log "release PASS: $VER ($SHA12) activated and published; result $RESULT"
            print_owner_checklist
            ;;
        *)
            log "release STOP ($status): $reason; result $RESULT"
            ;;
    esac
}

split_finish() { split_finish_record "$1" "$2" "$3"; exit "$FINISH_CODE"; }
split_refuse() {
    printf '[%s] REFUSED: %s\n' "$(date -u +%H:%M:%S)" "$*" >&2
    split_record_attempt refused 2 "$*"
    exit "$FINISH_CODE"
}
split_fail() {
    printf '[%s] FAILED: %s\n' "$(date -u +%H:%M:%S)" "$*" >&2
    split_finish "${SPLIT_FAIL_STATUS:-failed}" "${SPLIT_FAIL_CODE:-1}" "$*"
}

# Статусы существующих фаз сохраняют смысл; общие «до боевого прогона» в раздельном
# пути означают отказ подготовки или stage, а не нативного выката.
split_map_status() {
    case "$1" in
        failed_before_cutover | failed_before_flip)
            case "$SPLIT_CMD" in
                prebuild) printf 'prebuild_failed' ;;
                stage) printf 'stage_failed' ;;
                *) printf 'activate_failed' ;;
            esac
            ;;
        *) printf '%s' "$1" ;;
    esac
}

split_interrupted_reason() {
    printf 'release.sh %s got SIG%s in phase %s; see the state, resume with --continue' "$SPLIT_CMD" "$SIGNALED" "$CURRENT_PHASE"
}

split_on_exit() {
    local rc=$1
    registry_close
    [[ -z ${PULL_CONFIG:-} ]] || rm -rf -- "$PULL_CONFIG"
    if [[ $FINISHED == 0 && $RUN_STARTED == 1 && -n $SIGNALED && ($rc == 130 || $rc == 143) ]]; then
        split_finish_record interrupted 1 "$(split_interrupted_reason)"
        rc=$FINISH_CODE
    elif [[ $FINISHED == 0 && $RUN_STARTED == 1 ]]; then
        split_finish_record error 1 "release.sh $SPLIT_CMD stopped unexpectedly (exit $rc) in phase $CURRENT_PHASE; see $LOG"
        rc=$FINISH_CODE
    elif [[ $FINISHED == 0 && -n $SIGNALED ]]; then
        split_record_attempt interrupted 1 "release.sh $SPLIT_CMD got SIG$SIGNALED before the run started; nothing ran"
        rc=$FINISH_CODE
    elif [[ $FINISHED == 0 && -n $ATTEMPT ]]; then
        split_record_attempt error 1 "release.sh $SPLIT_CMD stopped unexpectedly (exit $rc) before the run started; see $LOG"
        rc=$FINISH_CODE
    fi
    close_log_pipe
    [[ -z $TEE_PID ]] || wait "$TEE_PID" 2>/dev/null
    exit "$rc"
}

# --- предусловия --------------------------------------------------------------------

split_version_free() {
    local refs
    if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
        split_refuse "the local tag $TAG already exists; this version is not free"
    fi
    refs=$(git ls-remote --tags origin "refs/tags/$TAG" "refs/tags/$TAG^{}") \
        || split_refuse "cannot read the remote tags of origin: $refs"
    [[ -z $refs ]] || split_refuse "the remote tag $TAG already exists; this version is not free"
}

split_prebuild_preconditions() {
    local branch head ver ctl_sha dir free key value deny bad=()
    [[ $(git rev-parse --absolute-git-dir) == "$(cd "$(git rev-parse --git-common-dir)" && pwd)" ]] \
        || split_refuse "run from the main checkout, not from a linked worktree"
    branch=$(git symbolic-ref -q --short HEAD || true)
    [[ $branch == main ]] || split_refuse "the checkout is on ${branch:-a detached HEAD}, not on main"
    [[ -z $(git status --porcelain --untracked-files=normal) ]] \
        || split_refuse "the tree is dirty (git status --porcelain is not empty)"
    head=$(git rev-parse HEAD)
    [[ $head =~ ^[0-9a-f]{40}$ ]] || split_refuse "cannot read HEAD"
    ver=$(head_version) || split_refuse "cannot read [workspace.package] version from Cargo.toml"
    [[ $ver == "$VER" ]] || split_refuse "HEAD is version $ver, not $VER: run scripts/release.sh prepare $VER first"
    scripts/check-version.sh >/dev/null || split_refuse "scripts/check-version.sh failed"
    split_check_gate
    detect_backend
    [[ $BACKEND == installer ]] \
        || split_refuse "the split prebuild path is only for an adopted installer host; this host is $BACKEND"
    while IFS='=' read -r key value; do
        [[ $key == SITE_ORIGIN ]] && SITE_ORIGIN_EFF=$value
        for deny in "${EXAMPLE_DENYLIST[@]}"; do
            [[ $value != *"$deny"* ]] || bad+=("$key")
        done
    done < <(site_values)
    ((${#bad[@]} == 0)) \
        || split_refuse "effective site values are the neutral example (${bad[*]}): fill .superpowers/site.env"
    [[ $SITE_ORIGIN_EFF =~ ^https://[^/[:space:]]+$ ]] || split_refuse "effective SITE_ORIGIN is not an https origin"
    ctl_sha=$(installer_ctl_sha256)
    [[ $ctl_sha =~ ^[0-9a-f]{64}$ ]] \
        || split_refuse "no trusted SHA256 of the installed CLI (INSTALLER_CTL_SHA256 in site.env)"
    split_version_free
    PREVIOUS_TAG=$(previous_compose_tag) || split_refuse "cannot list the published releases of $GITHUB_REPO; the previous release is unknown"
    [[ -n $PREVIOUS_TAG ]] || split_refuse "no published compose release exists; the split updater matrix cannot run, use the usual release path"
    for dir in "$repo" "$HOME"; do
        free=$(df -Pk "$dir" | awk 'NR == 2 {print int($4 / 1024)}')
        ((free >= MIN_FREE_MB)) || split_refuse "only $free MB free on the file system of $dir (need $MIN_FREE_MB MB)"
    done
    for tool in docker jq python3 gh; do
        command -v "$tool" >/dev/null 2>&1 || split_refuse "tool missing: $tool"
    done
    [[ -n $GITHUB_REPO ]] || split_refuse "CANTERLOT_GITHUB_REPO is empty"
    state_set_many format 2 mode split command prebuild version "$VER" tag "$TAG" sha "$head" \
        backend installer preparation_id "$PREPARE_ID" started_at "$STARTED_AT" previous_tag "$PREVIOUS_TAG" \
        previous_version "${PREVIOUS_TAG#v}" gate_sha256 "$SPLIT_GATE_HASH" || split_refuse "cannot pin the split state $STATE"
    log "pinned split preparation $PREPARE_ID for $VER ($head), previous release $PREVIOUS_TAG; no tag, push or publication in prebuild"
}

split_origin() {
    SITE_ORIGIN_EFF=$(bash -c 'source "$1/scripts/deploy/deploy.conf"; printf "%s" "${SITE_ORIGIN}"' _ "$repo")
    [[ $SITE_ORIGIN_EFF =~ ^https://[^/[:space:]]+$ ]] || split_refuse "effective SITE_ORIGIN is not an https origin"
}

split_installer() {
    (cd "$repo" && bash scripts/deploy/installer.sh "$@")
}

# --- prebuild -----------------------------------------------------------------------

split_phase_build() {
    local d="$DIST_ROOT/$SHA12"
    if [[ -e $d ]]; then
        dist_ok || split_fail "$d exists but is not a complete build of $SHA12; remove it by hand only if it is not the candidate"
        log "candidate dist $d already exists and verifies"
    else
        log "build: scripts/build-release.sh --candidate (no tag, no origin)"
        state_set log_build "$STATE_DIR/build-candidate-$VER.log"
        CANTERLOT_DIST_ROOT="$DIST_ROOT" scripts/build-release.sh --candidate >"$STATE_DIR/build-candidate-$VER.log" 2>&1 \
            || split_fail "scripts/build-release.sh --candidate failed, see $STATE_DIR/build-candidate-$VER.log"
    fi
    dist_ok || split_fail "the candidate dist $d does not verify"
    split_phase_set build "done"
}

split_phase_inventory() {
    local inv
    inv=$(split_ev dist-original.sha256)
    mkdir -p "$(split_dir)"
    if [[ -f $inv ]]; then
        split_require dist_original >/dev/null
        split_inventory "$DIST_ROOT/$SHA12" "$STATE_DIR/dist-now.sha256"
        cmp -s "$STATE_DIR/dist-now.sha256" "$(split_require dist_original)" \
            || split_fail "the candidate dist changed since the inventory; remove the leftovers and repeat the preparation"
    else
        split_inventory "$DIST_ROOT/$SHA12" "$inv"
        split_store dist_original "$inv"
    fi
    split_phase_set inventory "done"
}

split_phase_images() {
    local built ids
    if [[ -f $(state_get evidence_images_ids) ]]; then
        split_require images_ids >/dev/null
    else
        phase_images
        write_images_json || split_fail "cannot write $STATE_DIR/images-$VER.json"
        ids=$(split_ev images.ids.json)
        cp "$STATE_DIR/images-$VER.json" "$ids" || split_fail "cannot save the candidate image ids"
        split_store images_ids "$ids"
    fi
    split_phase_set images "done"
}

split_phase_scan() {
    if [[ $(split_phase scan) == "done" ]]; then return 0; fi
    phase_scan
    split_phase_set scan "done"
}

# Прежний опубликованный выпуск: compose-файлы, SHA256SUMS и образы по digest.
# Раздельному пути нужен updater прежнего выпуска; без него пропусков не бывает,
# и выпуск идёт обычным путём.
split_phase_previous() {
    local tag dir out ids name digest pattern source have=0 ref id json='{}'
    if [[ -f $(state_get evidence_images_previous) ]]; then
        split_require images_previous >/dev/null
        split_phase_set previous "done"
        return 0
    fi
    tag=$(state_get previous_tag)
    [[ -n $tag ]] || split_fail "the state has no previous published release"
    dir=$(split_ev previous)
    state_set log_previous "$dir/download.log"
    mkdir -p "$dir"
    : >"$dir/download.log"
    gh release download "$tag" --repo "$GITHUB_REPO" --pattern compose.yaml --dir "$dir" >>"$dir/download.log" 2>&1 \
        || split_fail "cannot download compose.yaml of $tag, see $dir/download.log"
    gh release view "$tag" --repo "$GITHUB_REPO" --json assets --jq '.assets[].name' >"$dir/assets.txt" 2>>"$dir/download.log" \
        || split_fail "cannot list the assets of $tag, see $dir/download.log"
    grep -qx 'compose.updater.yaml' "$dir/assets.txt" \
        || split_fail "the previous release $tag has no updater image; the split matrix cannot run, use the usual release path"
    have=1
    gh release download "$tag" --repo "$GITHUB_REPO" --pattern compose.updater.yaml --dir "$dir" >>"$dir/download.log" 2>&1 \
        || split_fail "cannot download compose.updater.yaml of $tag"
    gh release download "$tag" --repo "$GITHUB_REPO" --pattern SHA256SUMS --dir "$dir" >>"$dir/download.log" 2>&1 \
        || split_fail "cannot download SHA256SUMS of $tag"
    (cd "$dir" && grep -E ' [ *]compose(\.updater)?\.yaml$' SHA256SUMS | sha256sum -c -) >>"$dir/download.log" 2>&1 \
        || split_fail "the compose files of $tag do not verify against SHA256SUMS"
    DOCKER_ENDPOINT=$(docker_endpoint)
    PULL_CONFIG=$(mktemp -d "${TMPDIR:-/tmp}/canterlot-pull.XXXXXX") \
        || split_fail "cannot create a temporary directory for anonymous pulls"
    printf '{"auths":{"%s":{}}}\n' "${MIRROR_REGISTRY%%/*}" >"$PULL_CONFIG/config.json"
    for name in "${IMAGE_NAMES[@]}"; do
        pattern='^[[:space:]]*image:[[:space:]]*\${CANTERLOT_REGISTRY:-[^}]*}/canterlot-'"$name"'@\(sha256:[0-9a-f]\{64\}\)[[:space:]]*$'
        source="$dir/compose.yaml"
        [[ $name != updater ]] || source="$dir/compose.updater.yaml"
        digest=$(sed -n "s|$pattern|\1|p" "$source" | sort -u)
        [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] \
            || split_fail "$source of $tag does not pin the $name image by one digest"
        ref="$(image_repo "$name" "$MIRROR_REGISTRY")@$digest"
        anonymous_docker pull "$ref" >>"$dir/download.log" 2>&1 \
            || split_fail "cannot pull $ref of $tag without a login, see $dir/download.log"
        id=$(anonymous_docker image inspect --format '{{.Id}}' "$ref") || id=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || split_fail "no local image id for $ref"
        json=$(jq --arg n "$name" --arg id "$id" --arg d "$digest" '.[$n] = { id: $id, digest: $d }' <<<"$json")
    done
    json=$(jq --argjson present "$have" '. + {_updater: ($present == 1)}' <<<"$json")
    out=$(split_ev images.previous.json)
    printf '%s\n' "$json" >"$out" || split_fail "cannot write $out"
    ids=$(split_ev images.previous.ids.json)
    jq 'with_entries(select(.key != "_updater"))' "$out" >"$ids" || split_fail "cannot write $ids"
    rm -rf -- "$PULL_CONFIG"
    PULL_CONFIG=""
    split_store images_previous "$out"
    split_store previous_compose "$dir/compose.yaml"
    split_store previous_updater_compose "$dir/compose.updater.yaml"
    split_store previous_sums "$dir/SHA256SUMS"
    split_phase_set previous "done"
}

split_phase_compat() {
    local out hash
    if [[ -f $(state_get evidence_compat) ]]; then
        split_require compat >/dev/null
    else
        out=$(split_ev compat.facts)
        split_installer compat-build --session "$INSTALLER_SESSION" --version "$VER" --sha12 "$SHA12" \
            --origin "$SITE_ORIGIN_EFF" >"$out" 2>&1 \
            || { tail -20 "$out"; split_fail "installer.sh compat-build failed, see $out"; }
        split_store compat "$out"
    fi
    hash=$(state_get compat_sha256)
    if [[ ! $hash =~ ^[0-9a-f]{64}$ ]]; then
        hash=$(sed -n 's/^compat_sha256=//p' "$(split_require compat)" | head -1)
        [[ $hash =~ ^[0-9a-f]{64}$ ]] || split_fail "compat-build reported no compat_sha256"
        state_set compat_sha256 "$hash"
    fi
    split_phase_set compat "done"
}

split_phase_stable() {
    local out hash
    if [[ -f $(state_get evidence_stable) ]]; then
        split_require stable >/dev/null
    else
        out=$(split_ev stable.facts)
        split_installer stable --session "$INSTALLER_SESSION" --version "$VER" --sha12 "$SHA12" \
            --origin "$SITE_ORIGIN_EFF" --compat-sha256 "$(state_get compat_sha256)" >"$out" 2>&1 \
            || { tail -20 "$out"; split_fail "installer.sh stable failed, see $out"; }
        split_store stable "$out"
    fi
    hash=$(state_get stable_sha256)
    if [[ ! $hash =~ ^[0-9a-f]{64}$ ]]; then
        hash=$(sed -n 's/^stable_sha256=//p' "$(split_require stable)" | head -1)
        [[ $hash =~ ^[0-9a-f]{64}$ ]] || split_fail "stable reported no stable_sha256"
        state_set stable_sha256 "$hash"
    fi
    split_phase_set stable "done"
}

split_phase_input() {
    local input hash harness
    harness=scripts/compose-e2e/runner.sh
    [[ -x $harness ]] || split_fail "$harness is missing or not executable"
    input=$(split_ev compose-input.json)
    state_set log_input "$STATE_DIR/compose-input-$VER.log"
    if [[ -f $input ]]; then
        [[ ! -L $input ]] || split_fail "the existing compose input is a symlink"
        jq -e --arg sha "$SHA" --arg ver "$VER" --arg id "$PREPARE_ID" \
            '.format == 1 and .kind == "compose-e2e-input" and .sha == $sha and .version == $ver and
             .prepare_id == $id and .rehearsal == false and (.matrix | length) == 24' "$input" >/dev/null \
            || split_fail "an existing compose input is not this preparation; it is never reused"
        log "the compose input already exists and matches the preparation"
    else
        bash "$harness" input --sha "$SHA" --version "$VER" --prepare-id "$PREPARE_ID" \
            --images "$(split_require images_ids)" --previous-images "$(split_require images_previous)" \
            --out "$input" >"$STATE_DIR/compose-input-$VER.log" 2>&1 \
            || { tail -20 "$STATE_DIR/compose-input-$VER.log"; split_fail "compose runner input failed; a previous release without updater or a dirty source cannot be used for the split path"; }
    fi
    jq -e --arg sha "$SHA" --arg ver "$VER" --arg id "$PREPARE_ID" \
        '.format == 1 and .kind == "compose-e2e-input" and .sha == $sha and .version == $ver and
         .prepare_id == $id and .rehearsal == false and (.matrix | length) == 24' "$input" >/dev/null \
        || split_fail "the compose input does not match the pinned release"
    hash=$(sha256sum "$input" | cut -d' ' -f1)
    split_store compose_input "$input"
    state_set compose_input_sha256 "$hash"
    split_phase_set input "done"
}

split_prebuild() {
    SPLIT_FAIL_STATUS=prebuild_failed
    SPLIT_FAIL_CODE=1
    case "$(state_get last_status)" in
        prepared | done) split_refuse "the preparation is already $(state_get last_status); prebuild never runs again after stage" ;;
    esac
    if [[ -n $(split_phase tag)$(split_phase push)$(split_phase push-images)$(split_phase stage-assets)$(split_phase payload)$(split_phase stage-installer) ]]; then
        split_refuse "stage already started; prebuild never runs again after a public tag or image push"
    fi
    PHASES=(build inventory images scan previous compat stable input)
    split_origin
    [[ -n $PREPARE_ID ]] || split_refuse "no preparation id"
    if [[ -f $STATE ]]; then
        split_require_mode
        [[ $(state_get sha) == "$SHA" ]] || split_refuse "the saved preparation is for $(state_get sha), not $SHA"
        [[ $(state_get version) == "$VER" ]] || split_refuse "the saved preparation is for another version"
        [[ $(state_get preparation_id) == "$PREPARE_ID" ]] || split_refuse "the saved preparation id differs"
        split_check_gate
    else
        split_prebuild_preconditions
    fi
    CURRENT_PHASE=build
    split_phase_build
    CURRENT_PHASE=inventory
    split_phase_inventory
    CURRENT_PHASE=images
    split_phase_images
    CURRENT_PHASE=scan
    split_phase_scan
    CURRENT_PHASE=previous
    split_phase_previous
    CURRENT_PHASE=compat
    split_phase_compat
    CURRENT_PHASE=stable
    split_phase_stable
    CURRENT_PHASE=input
    split_phase_input
    CURRENT_PHASE="done"
    [[ -n $(state_get previous_tag) ]] || state_set previous_tag "$PREVIOUS_TAG"
    split_finish_record awaiting_compose 0 \
        "private preparation is complete; compose matrix has not run, nothing is tagged, pushed or published"
}

# --- проверка отчёта ----------------------------------------------------------------

split_job_args() {
    [[ -n $SPLIT_FROM_JOB ]] || split_refuse "--from-job UUID is required"
    [[ $SPLIT_FROM_JOB =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(-[2-9][0-9]*)?$ ]] \
        || split_refuse "--from-job is not a job UUID"
    if [[ -n $SPLIT_UPDATER_JOB ]]; then
        [[ $SPLIT_UPDATER_JOB =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(-[2-9][0-9]*)?$ ]] \
            || split_refuse "--updater-job is not a job UUID"
    fi
}

split_verify_report() {
    local input out harness mode
    input=$(split_require compose_input)
    harness=scripts/compose-e2e/runner.sh
    out=$(split_ev verified.json)
    mode="all"
    state_set log_verify "$STATE_DIR/verify-$VER.log"
    [[ -z $SPLIT_UPDATER_JOB ]] || mode="split"
    rm -f -- "$out"
    if [[ $mode == split ]]; then
        bash "$harness" verify --input "$input" --from-job "$SPLIT_FROM_JOB" \
            --updater-job "$SPLIT_UPDATER_JOB" --out "$out" >"$STATE_DIR/verify-$VER.log" 2>&1
    else
        bash "$harness" verify --input "$input" --from-job "$SPLIT_FROM_JOB" \
            --out "$out" >"$STATE_DIR/verify-$VER.log" 2>&1
    fi || { tail -20 "$STATE_DIR/verify-$VER.log"; split_fail "compose runner verify refused the job outputs, see $STATE_DIR/verify-$VER.log"; }
    [[ -f $out && ! -L $out ]] || split_fail "the verified summary is missing or is a symlink"
    split_check_summary "$out" "$mode"
    split_store verified "$out"
    state_set compose_summary_sha256 "$(sha256sum "$out" | cut -d' ' -f1)"
}

split_check_summary() {
    local out=$1 mode=$2 matrix_json cases idx
    jq -e --arg sha "$SHA" --arg ver "$VER" --arg id "$PREPARE_ID" --arg mode "$mode" \
        --arg input_sha "$(sha256sum "$(split_require compose_input)" | cut -d' ' -f1)" '
        .format == 1 and .kind == "compose-e2e-verified" and .release_eligible == true and
        .rehearsal == false and .sha == $sha and .version == $ver and .prepare_id == $id and
        .input_sha256 == $input_sha and .mode == $mode and
        (.matrix.list | length) == 24 and (.matrix.core | length) == 20 and (.matrix.updater | length) == 4 and
        ((.matrix.core + .matrix.updater) | length) == 24 and
        (.cases | length) == 24 and
        ([.cases[].name] == .matrix.list) and
        ([.cases[] | select(.status != "passed" and .status != "not_applicable")] | length) == 0 and
        ([.cases[] | select(.status == "not_applicable")] | length) <= 1 and
        ([.cases[] | select(.status == "not_applicable") | .name] | all(. == "update_retry_after_failure")) and
        ([.cases[] | select(.skipped == true)] | length) == 0 and
        ((.jobs | keys | length) == (if $mode == "split" then 2 else 1 end)) and
        ([.jobs[].part] | sort) == (if $mode == "split" then ["core", "updater"] else ["all"] end) and
        (.images.candidate | to_entries | length) == 5 and
        (.images.previous | to_entries | length) == 5
    ' "$out" >/dev/null || split_fail "the verified summary has an unexpected shape, skips or test seams: $out"
    # not_applicable допускается только с доказанным отсутствием миграции и равными
    # положительными схемами; runner проверяет это сам, здесь проверяется форма.
    if jq -e '.not_applicable | length == 1' "$out" >/dev/null; then
        jq -e '.not_applicable[0] | .name == "update_retry_after_failure" and
            .justified_by.case == "update_between_releases" and
            .justified_by.migration == false and
            (.justified_by.from_schema | type == "number") and .justified_by.from_schema > 0 and
            .justified_by.from_schema == .justified_by.to_schema' "$out" >/dev/null \
            || split_fail "the not_applicable case is not proven by an equal-schema, no-migration update"
    fi
    jq -e --slurpfile ids "$(split_require images_ids)" --slurpfile prev "$(split_require images_previous)" '
        .images.candidate == ($ids[0] | with_entries(.value |= {id: .id})) and
        .images.previous == ($prev[0] | with_entries(select(.key != "_updater") | .value |= {id: .id}))
    ' "$out" >/dev/null || split_fail "the verified images do not match the pinned candidate or previous images"
}

split_validate() {
    SPLIT_FAIL_STATUS=refused
    SPLIT_FAIL_CODE=2
    [[ -f $STATE ]] || split_refuse "no preparation state $STATE; run prebuild first"
    split_require_mode
    [[ $(state_get sha) == "$SHA" ]] || split_refuse "the saved preparation is for another commit"
    split_check_gate
    split_require images_ids >/dev/null
    split_require images_previous >/dev/null
    split_require compose_input >/dev/null
    split_require compat >/dev/null
    split_require stable >/dev/null
    split_require dist_original >/dev/null
    split_job_args
    PHASES=(report)
    CURRENT_PHASE=report
    split_verify_report
    split_phase_set report "done"
    split_finish_record awaiting_compose 0 \
        "verified compose report for jobs $SPLIT_FROM_JOB${SPLIT_UPDATER_JOB:+/$SPLIT_UPDATER_JOB}; nothing is tagged, pushed or changed"
}

# --- stage --------------------------------------------------------------------------

split_tag_signed() {
    git tag -s "$TAG" -m "Версия $VER" >/dev/null 2>&1 || split_fail "git tag -s $TAG failed"
}

split_verify_tag() {
    local type commit
    type=$(git cat-file -t "refs/tags/$TAG" 2>/dev/null) || split_fail "tag $TAG is missing"
    [[ $type == tag ]] || split_fail "tag $TAG is not an annotated tag object"
    commit=$(git rev-parse "$TAG^{commit}") || split_fail "cannot peel tag $TAG"
    [[ $commit == "$SHA" ]] || split_fail "tag $TAG points to $commit, not $SHA"
    git tag -v "$TAG" >/dev/null 2>&1 || split_fail "tag $TAG has no valid signature; a signed tag is required"
}

split_tag_intent() {
    local file tmp
    file=$(split_ev tag-intent)
    if [[ -f $file ]]; then
        split_require tag_intent >/dev/null
        grep -qx "sha=$SHA" "$file" && grep -qx "tag=$TAG" "$file" \
            || split_fail "the tag intent names another commit or tag"
        return 0
    fi
    tmp="$file.tmp.$$"
    printf 'format=1\ntag=%s\nsha=%s\nversion=%s\npreparation_id=%s\n' "$TAG" "$SHA" "$VER" "$PREPARE_ID" >"$tmp" \
        || split_fail "cannot write the tag intent"
    if ! (set -C; : >"$file") 2>/dev/null; then
        rm -f "$tmp"
        split_fail "another process created the tag intent $file"
    fi
    mv -f "$tmp" "$file" || split_fail "cannot install the tag intent"
    split_store tag_intent "$file"
}

split_remote_sha() {
    local refs
    refs=$(git ls-remote origin "refs/heads/main" "refs/tags/$TAG" "refs/tags/$TAG^{}") || return 1
    grep -qx "$SHA	refs/heads/main" <<<"$refs" && grep -qx "$SHA	refs/tags/$TAG^{}" <<<"$refs"
}

split_phase_proof() {
    [[ $(split_phase proof) == "done" ]] && { split_require verified >/dev/null; return 0; }
    split_require images_ids >/dev/null
    split_require images_previous >/dev/null
    split_job_args
    split_verify_report
    split_phase_set proof "done"
}

split_phase_recheck() {
    local out
    # Стабильный снимок допустим на stage и не перезаписывается: он проверяет,
    # что хост с подготовки не изменился. Повтор stage тоже сверяет хост.
    out=$(split_ev stable-stage.facts)
    rm -f -- "$out"
    split_installer stable --session "$INSTALLER_SESSION" --version "$VER" --sha12 "$SHA12" \
        --origin "$SITE_ORIGIN_EFF" --compat-sha256 "$(state_get compat_sha256)" >"$out" 2>&1 \
        || { tail -20 "$out"; split_fail "the stable snapshot changed or cannot be rechecked, see $out"; }
    [[ $(sed -n 's/^stable_sha256=//p' "$out" | head -1) == "$(state_get stable_sha256)" ]] \
        || split_fail "the stable snapshot changed since prebuild; repeat the preparation"
    # Отпечаток прежнего опубликованного выпуска: те же файлы и та же SHA256SUMS.
    out=$(split_ev previous-stage)
    rm -rf -- "$out"
    mkdir -p "$out"
    gh release download "$(state_get previous_tag)" --repo "$GITHUB_REPO" --pattern compose.yaml --dir "$out" \
        >"$out/download.log" 2>&1 || split_fail "the previous release files cannot be downloaded again"
    gh release download "$(state_get previous_tag)" --repo "$GITHUB_REPO" --pattern compose.updater.yaml --dir "$out" \
        >>"$out/download.log" 2>&1 || split_fail "the previous updater compose cannot be downloaded again"
    gh release download "$(state_get previous_tag)" --repo "$GITHUB_REPO" --pattern SHA256SUMS --dir "$out" \
        >>"$out/download.log" 2>&1 || split_fail "the previous SHA256SUMS cannot be downloaded again"
    cmp -s "$out/compose.yaml" "$(split_require previous_compose)" \
        || split_fail "the previous release compose.yaml changed since prebuild"
    cmp -s "$out/compose.updater.yaml" "$(split_require previous_updater_compose)" \
        || split_fail "the previous release compose.updater.yaml changed since prebuild"
    cmp -s "$out/SHA256SUMS" "$(split_require previous_sums)" \
        || split_fail "the previous release SHA256SUMS changed since prebuild"
    local name id
    while IFS= read -r name; do
        id=$(jq -r --arg n "$name" '.[$n].id // empty' "$(split_require images_ids)") || id=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || split_fail "the candidate image $name has no pinned id"
        docker image inspect "$id" >/dev/null 2>&1 || split_fail "the candidate image $name ($id) is no longer local"
    done < <(jq -r 'keys[]' "$(split_require images_ids)")
    while IFS= read -r name; do
        id=$(jq -r --arg n "$name" '.[$n].id // empty' "$(split_require images_previous)") || id=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || split_fail "the previous image $name has no pinned id"
        docker image inspect "$id" >/dev/null 2>&1 || split_fail "the previous image $name ($id) is no longer local"
    done < <(jq -r 'keys[] | select(. != "_updater")' "$(split_require images_previous)")
    split_phase_set recheck "done"
}

split_phase_tag() {
    local st
    st=$(split_phase tag)
    if [[ $st == "done" ]]; then split_verify_tag; return 0; fi
    split_tag_intent
    if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
        split_verify_tag
    else
        split_tag_signed
        split_verify_tag
    fi
    split_phase_set tag "done"
}

split_phase_push() {
    if [[ $(split_phase push) == "done" ]]; then
        split_remote_sha || split_fail "origin no longer shows main and $TAG at $SHA"
        return 0
    fi
    split_tag_intent
    if split_remote_sha; then
        log "origin already has main and $TAG at $SHA12"
    else
        git push --atomic origin "refs/heads/main:refs/heads/main" "refs/tags/$TAG:refs/tags/$TAG" \
            || split_fail "git push --atomic of main and $TAG failed"
        split_remote_sha || split_fail "origin does not show main and $TAG at $SHA after the push"
    fi
    split_phase_set push "done"
}

split_phase_push_images() {
    local out
    if [[ $(split_phase push-images) == "done" ]]; then
        split_require images_final >/dev/null
        split_verify_registries
        return 0
    fi
    phase_push_images
    write_images_json || split_fail "cannot write the enriched images file"
    out=$(split_ev images.final.json)
    [[ -f $out ]] && split_fail "the enriched images file already exists at $out"
    cp "$STATE_DIR/images-$VER.json" "$out" || split_fail "cannot save the enriched images file"
    split_store images_final "$out"
    split_verify_registries
    split_phase_set push-images "done"
}

split_verify_registries() {
    local alog
    verify_remote_digests
    alog=$(split_ev anonymous-pull.log)
    : >"$alog"
    require_anonymous_pull "$alog" "$(speech_model_default)"
}

split_phase_stage_assets() {
    local src work backup inv
    if [[ $(split_phase stage-assets) == "done" ]]; then
        split_require final_dist_inventory >/dev/null
        split_inventory "$DIST_ROOT/$SHA12" "$STATE_DIR/dist-check.sha256"
        cmp -s "$STATE_DIR/dist-check.sha256" "$(split_require final_dist_inventory)" \
            || split_fail "the final dist changed since stage-assets"
        return 0
    fi
    src="$DIST_ROOT/$SHA12"
    work=$(split_ev dist-stage-assets)
    backup=$(split_ev dist-before-assets)
    # Прерывание между двумя rename: исходный каталог лежит в приватной резервной
    # копии. Незаконченная или уже подменённая копия источником не становится:
    # возвращаем исходный dist и повторяем stage-assets с начала.
    if [[ -d $backup ]]; then
        rm -rf -- "$src"
        mv "$backup" "$src" || split_fail "cannot restore the candidate dist from $backup"
    fi
    rm -rf -- "$work"
    cp -a "$src" "$work" || split_fail "cannot copy the candidate dist for stage-assets"
    # release-assets меняет только штатные compose-файлы и суммы; исходный dist
    # до подмены обязан совпасть с закреплённым перечнем.
    bash scripts/compose/release-assets.sh --dist "$work" --images "$(split_require images_final)" --version "$VER" \
        >"$STATE_DIR/stage-assets-$VER.log" 2>&1 \
        || { tail -20 "$STATE_DIR/stage-assets-$VER.log"; split_fail "scripts/compose/release-assets.sh failed on the private copy"; }
    split_inventory "$src" "$STATE_DIR/dist-now.sha256"
    cmp -s "$STATE_DIR/dist-now.sha256" "$(split_require dist_original)" \
        || split_fail "the candidate dist changed before the atomic placement; nothing is replaced"
    rm -rf -- "$backup"
    mv "$src" "$backup" || split_fail "cannot move the candidate dist aside"
    if ! mv "$work" "$src"; then
        mv "$backup" "$src" 2>/dev/null || true
        split_fail "cannot place the final dist; the candidate was restored"
    fi
    dist_ok || split_fail "the final dist does not verify (SHA256SUMS, RELEASE, EXPECT)"
    inv=$(split_ev final-dist.sha256)
    split_inventory "$src" "$inv"
    split_store final_dist_inventory "$inv"
    split_phase_set stage-assets "done"
}

split_phase_payload() {
    local out hash
    if [[ $(split_phase payload) == "done" ]]; then
        split_require preflight >/dev/null
        return 0
    fi
    out=$(split_ev preflight.facts)
    split_installer stable-payload --dist "$DIST_ROOT/$SHA12" --session "$INSTALLER_SESSION" \
        --version "$VER" --sha12 "$SHA12" --origin "$SITE_ORIGIN_EFF" \
        --compat-sha256 "$(state_get compat_sha256)" --stable-sha256 "$(state_get stable_sha256)" >"$out" 2>&1 \
        || { tail -20 "$out"; split_fail "installer.sh stable-payload failed, see $out"; }
    hash=$(sed -n 's/^preflight_sha256=//p' "$out" | head -1)
    [[ $hash =~ ^[0-9a-f]{64}$ ]] || split_fail "stable-payload reported no preflight_sha256"
    state_set preflight_sha256 "$hash"
    split_store preflight "$out"
    split_phase_set payload "done"
}

split_phase_stage_installer() {
    local out
    out=$(split_ev stage.facts)
    split_installer stage --dist "$DIST_ROOT/$SHA12" --session "$INSTALLER_SESSION" \
        --version "$VER" --sha12 "$SHA12" >"$out" 2>&1 \
        || { tail -20 "$out"; split_fail "installer.sh stage failed, see $out"; }
    grep -qx 'staged=yes' "$out" || split_fail "installer.sh stage did not confirm staged=yes"
    local dir
    dir=$(sed -n 's/^stage_dir=//p' "$out" | head -1)
    [[ -n $dir ]] || split_fail "installer.sh stage named no staging directory"
    state_set_many stage_dir "$dir" staged yes
    split_store stage "$out"
    split_phase_set stage-installer "done"
}

split_stage() {
    SPLIT_FAIL_STATUS=stage_failed
    SPLIT_FAIL_CODE=1
    [[ $(state_get last_status) != "done" ]] || split_refuse "the release is already activated; stage never runs again"
    if [[ -n $(split_phase window)$(split_phase hub-update)$(split_phase worker-update) ]]; then
        split_refuse "activation already started; stage never runs again"
    fi
    split_require_mode
    [[ $(state_get sha) == "$SHA" ]] || split_refuse "the saved preparation is for another commit"
    split_check_gate
    split_require compose_input >/dev/null
    split_require verified >/dev/null
    split_require images_ids >/dev/null
    split_require images_previous >/dev/null
    split_require dist_original >/dev/null
    split_require compat >/dev/null
    split_require stable >/dev/null
    split_job_args
    PHASES=(proof recheck tag push push-images stage-assets payload stage-installer)
    split_origin
    CURRENT_PHASE=proof
    split_phase_proof
    CURRENT_PHASE=recheck
    split_phase_recheck
    CURRENT_PHASE=tag
    log "stage: the signed tag, main and versioned images become publicly visible now; GitHub/Forgejo Release and latest stay forbidden"
    split_phase_tag
    CURRENT_PHASE=push
    split_phase_push
    CURRENT_PHASE=push-images
    split_phase_push_images
    CURRENT_PHASE=stage-assets
    split_phase_stage_assets
    CURRENT_PHASE=payload
    split_phase_payload
    CURRENT_PHASE=stage-installer
    split_phase_stage_installer
    CURRENT_PHASE="done"
    state_set prepared_marker yes
    split_finish_record prepared 0 \
        "tag $TAG and versioned images are published, the 12 payload files are staged on the hub; the installation is not switched and nothing is released"
}

# --- activate -----------------------------------------------------------------------

split_phase_window() {
    local out hash baseline prior
    # После начатого обновления окно не переоткрывается: стабильные факты хоста
    # законно изменились, а закреплённый снимок исполнений нельзя подменять. До
    # первого dispatch (или после отказа до него) окно перепроверяется заново.
    if [[ $(split_phase window) == "done" ]] \
        && [[ -n $(split_phase hub-update)$(split_phase worker-update) ]]; then
        split_require window >/dev/null
        [[ $(state_get window_sha256) =~ ^[0-9a-f]{64}$ ]] \
            || split_fail "the pinned window hash is missing; the baseline is not replaced"
        return 0
    fi
    out=$(split_ev window.facts)
    prior=$(state_get window_sha256)
    # Окно перечитывается до первого обновления: стабильные факты, staging и
    # совместимость с текущими supervisor проверяются заново, а закреплённый
    # набор не подменяется.
    split_installer window --dist "$DIST_ROOT/$SHA12" --session "$INSTALLER_SESSION" \
        --version "$VER" --sha12 "$SHA12" --origin "$SITE_ORIGIN_EFF" \
        --compat-sha256 "$(state_get compat_sha256)" --stable-sha256 "$(state_get stable_sha256)" >"$out" 2>&1 \
        || { tail -30 "$out"; split_fail "installer.sh window refused the live executions, compatibility or staging, see $out"; }
    hash=$(sed -n 's/^window_sha256=//p' "$out" | head -1)
    baseline=$(sed -n 's/^baseline_sha256=//p' "$out" | head -1)
    [[ $hash =~ ^[0-9a-f]{64}$ && $baseline =~ ^[0-9a-f]{64}$ ]] \
        || split_fail "window reported no window_sha256/baseline_sha256"
    [[ -z $prior || $hash == "$prior" ]] \
        || split_fail "window evidence changed between activate attempts; the pinned executions are not replaced"
    [[ $(sed -n 's/^preflight_sha256=//p' "$out" | head -1) == "$(state_get preflight_sha256)" ]] \
        || split_fail "window does not describe the pinned preflight facts"
    state_set_many window_sha256 "$hash" baseline_sha256 "$baseline"
    split_store window "$out"
    split_phase_set window "done"
}

split_phase_activate_prechecks() {
    # Повторная проверка перед отправкой в hub: тег, реестры, dist и payload
    # сверяются заново на каждом входе, а не по отметке прошлой попытки.
    dist_ok || split_fail "the final dist no longer verifies"
    split_inventory "$DIST_ROOT/$SHA12" "$STATE_DIR/dist-activate.sha256"
    cmp -s "$STATE_DIR/dist-activate.sha256" "$(split_require final_dist_inventory)" \
        || split_fail "the final dist changed since stage"
    split_verify_tag
    split_remote_sha || split_fail "origin does not show main and $TAG at $SHA"
    split_verify_registries
    local name id
    while IFS= read -r name; do
        id=$(jq -r --arg n "$name" '.[$n].id // empty' "$(split_require images_final)") || id=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || split_fail "the final image $name has no pinned id"
        docker image inspect "$id" >/dev/null 2>&1 \
            || split_fail "the final image $name ($id) is no longer local; a rebuild would get another id"
    done < <(jq -r 'keys[]' "$(split_require images_final)")
    split_installer verify --dist "$DIST_ROOT/$SHA12" --version "$VER" --sha12 "$SHA12" \
        --session "$INSTALLER_SESSION" >"$STATE_DIR/verify-payload-$VER.log" 2>&1 \
        || { tail -20 "$STATE_DIR/verify-payload-$VER.log"; split_fail "the pinned payload no longer verifies"; }
    split_phase_set activate-prechecks "done"
}

split_activate() {
    SPLIT_FAIL_STATUS=activate_failed
    SPLIT_FAIL_CODE=1
    split_require_mode
    [[ $(state_get sha) == "$SHA" ]] || split_refuse "the saved preparation is for another commit"
    [[ $(state_get prepared_marker) == yes ]] || split_refuse "the preparation is not prepared; run stage first"
    split_check_gate
    split_require compose_input >/dev/null
    split_require verified >/dev/null
    split_require images_final >/dev/null
    split_require final_dist_inventory >/dev/null
    split_require preflight >/dev/null
    split_require stage >/dev/null
    split_origin
    PHASES=(window activate-prechecks hub-update worker-update proxy publish promote journal)
    SPLIT_ACTIVATE_EPOCH=$SECONDS
    CURRENT_PHASE=window
    split_phase_window
    CURRENT_PHASE=activate-prechecks
    split_phase_activate_prechecks
    # Перед переключением не строится и не проверяется ни один образ: только
    # повторные проверки живого хоста и затем существующие операции установщика.
    CURRENT_PHASE=hub-update
    phase_hub_update
    CURRENT_PHASE=worker-update
    phase_worker_update
    CURRENT_PHASE=proxy
    phase_proxy
    state_set timing_worker_s "$(split_elapsed "$SPLIT_ACTIVATE_EPOCH")"
    CURRENT_PHASE=publish
    phase_publish
    state_set timing_publish_s "$(split_elapsed "$SPLIT_ACTIVATE_EPOCH")"
    CURRENT_PHASE=promote
    phase_promote
    CURRENT_PHASE=journal
    state_set timing_total_s "$(split_elapsed "$SPLIT_ACTIVATE_EPOCH")"
    split_finish_record "done" 0 \
        "hub and worker on $VER, check-proxy passed, $TAG published, compose images $VER are latest; measured total $(state_get timing_total_s) s, publication at $(state_get timing_publish_s) s, worker+proxy at $(state_get timing_worker_s) s (a measurement, not a cutoff)"
}

# --- общий вход ---------------------------------------------------------------------

# Начало любой раздельной команды: свой лог, попытка, общая release.lock и проверка
# того, что сохранённое состояние принадлежит тому же режиму и подготовке.
split_enter() {
    local cmd=$1
    SPLIT=1
    SPLIT_CMD=$cmd
    TAG="v$VER"
    STATE="$STATE_DIR/release-$VER.state"
    RESULT="$STATE_DIR/release-$VER.result"
    JOURNAL="$STATE_DIR/pilot-deploy-log.md"
    INSTALLER_SESSION="$STATE_DIR/installer-$VER"
    SPLIT_DIR=$(split_dir)
    STARTED_AT=$(ts)
    SPLIT_STARTED_EPOCH=$SECONDS
    mkdir -p "$STATE_DIR" "$SPLIT_DIR"
    exec > >(trap '' INT TERM HUP; exec tee -a --output-error=warn "$LOG") 2>&1
    TEE_PID=$!
    trap on_exit EXIT
    exit_on_signals
    trap '' HUP
    new_attempt || { log "cannot create an attempt result in $STATE_DIR"; exit 4; }
    log "release.sh $cmd $VER$([[ $CONTINUE == 1 ]] && echo ' --continue') attempt $ATTEMPT (pid $$, log $LOG, result $ATTEMPT_RESULT)"
    exec 9>>"$STATE_DIR/release.lock"
    if ! flock -n 9; then
        log "another scripts/release.sh holds $STATE_DIR/release.lock: not starting"
        split_record_attempt blocked 3 "another scripts/release.sh holds $STATE_DIR/release.lock"
        exit "$FINISH_CODE"
    fi
    if [[ -f $STATE ]]; then
        if [[ $(state_get mode) != split ]]; then
            log "the saved state $STATE is not a split preparation; legacy and split paths never mix"
            split_record_attempt refused 2 "the saved state $STATE is not a split preparation; legacy and split paths never mix"
            exit "$FINISH_CODE"
        fi
        PREPARE_ID=$(state_get preparation_id)
        [[ $PREPARE_ID =~ ^[0-9a-f-]{36}$ ]] || { split_record_attempt refused 2 "the saved state has no preparation id"; exit "$FINISH_CODE"; }
    elif [[ $CONTINUE == 1 ]]; then
        log "no saved state $STATE: nothing to continue"
        split_record_attempt refused 2 "no saved state $STATE: nothing to continue"
        exit "$FINISH_CODE"
    fi
    if [[ $cmd == prebuild ]] && [[ -f $STATE ]] && [[ $CONTINUE == 0 ]]; then
        log "a split preparation already exists: $STATE; repeat with --continue"
        split_record_attempt state_exists 3 "a saved split preparation exists ($STATE): repeat with --continue"
        exit "$FINISH_CODE"
    fi
    if [[ $cmd == stage ]]; then
        if [[ -f $STATE ]]; then
            case "$(split_phase tag)$(split_phase push)$(split_phase push-images)$(split_phase stage-assets)$(split_phase payload)$(split_phase stage-installer)" in
                '') ;;
                *) [[ $CONTINUE == 1 ]] || { log "stage already started: $STATE; repeat with --continue"; split_record_attempt refused 2 "stage already started ($STATE): repeat with --continue"; exit "$FINISH_CODE"; } ;;
            esac
        fi
    fi
    if [[ $cmd == activate ]] && [[ -f $STATE ]]; then
        if [[ -n $(split_phase window)$(split_phase hub-update) ]] && [[ $CONTINUE == 0 ]]; then
            log "activate already started: $STATE; repeat with --continue"
            split_record_attempt refused 2 "activate already started ($STATE): repeat with --continue"
            exit "$FINISH_CODE"
        fi
    fi
    if [[ -f $STATE ]]; then
        SHA=$(state_get sha)
        [[ $SHA =~ ^[0-9a-f]{40}$ ]] || { split_record_attempt refused 2 "state $STATE has no pinned sha"; exit "$FINISH_CODE"; }
        SHA12=${SHA:0:12}
        saved_ver=$(state_get version)
        [[ $saved_ver == "$VER" ]] || { split_record_attempt refused 2 "the saved preparation is for version $saved_ver, not $VER"; exit "$FINISH_CODE"; }
        TAG="v$VER"
        BACKEND=$(state_get backend)
        PREPARE_ID=$(state_get preparation_id)
        [[ $(git rev-parse HEAD) == "$SHA" ]] \
            || { split_record_attempt refused 2 "HEAD moved from the pinned $SHA"; exit "$FINISH_CODE"; }
        log "resuming split preparation $PREPARE_ID for $VER ($SHA12)"
    else
        SHA=$(git rev-parse HEAD)
        SHA12=${SHA:0:12}
        BACKEND=installer
        if [[ $CONTINUE == 1 ]]; then log "no saved state: starting fresh"; fi
        PREPARE_ID=$(python3 -I -c 'import uuid; print(uuid.uuid4())') \
            || { split_record_attempt refused 2 "cannot generate the preparation id"; exit "$FINISH_CODE"; }
    fi
    [[ -z $SPLIT_DIR ]] || SPLIT_DIR=$(split_dir)
    RUN_STARTED=1
}

split_main() {
    local cmd=$1 ver=$2
    shift 2
    [[ $ver =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || split_usage
    VER=$ver
    STATE_DIR=${CANTERLOT_RELEASE_DIR:-$repo/.superpowers/deploy}
    GATE_DIR=${CANTERLOT_GATE_DIR:-$repo/.superpowers/gate}
    DIST_ROOT=${CANTERLOT_DIST_ROOT:-$repo/.superpowers/deploy/dist}
    RETRY_DELAY=${RELEASE_RETRY_DELAY:-120}
    MIN_FREE_MB=${RELEASE_MIN_FREE_MB:-10240}
    LOG="$STATE_DIR/release-$ver.log"
    while (($#)); do
        case "$1" in
            --continue) CONTINUE=1; shift ;;
            --from-job) [[ $# -ge 2 ]] || split_usage; SPLIT_FROM_JOB=$2; shift 2 ;;
            --updater-job) [[ $# -ge 2 ]] || split_usage; SPLIT_UPDATER_JOB=$2; shift 2 ;;
            *) split_usage ;;
        esac
    done
    case "$cmd" in
        prebuild | activate)
            [[ -z $SPLIT_FROM_JOB && -z $SPLIT_UPDATER_JOB ]] || split_usage
            ;;
        validate | stage)
            [[ -n $SPLIT_FROM_JOB ]] || split_usage
            ;;
    esac
    split_enter "$cmd"
    case "$cmd" in
        prebuild) split_prebuild ;;
        validate) split_validate ;;
        stage) split_stage ;;
        activate) split_activate ;;
    esac
}
