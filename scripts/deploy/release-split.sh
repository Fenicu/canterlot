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
SPLIT_ENTER_EPOCH=0
SPLIT_ACTIVATE_EPOCH=0
SPLIT_MUTATED=0
SPLIT_WINDOW_PINS=()
PREVIOUS_TAG=""

split_usage() {
    cat >&2 <<'EOF'
Использование:
  scripts/release.sh prebuild X.Y.Z [--continue]
  scripts/release.sh validate X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
  scripts/release.sh stage X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
  scripts/release.sh activate X.Y.Z [--continue [--prepared-here]]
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
    [[ -z $(find "$dir" -type l -print -quit) ]] || split_fail "the dist $dir contains a symlink"
    (cd "$dir" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum) >"$out" \
        || split_fail "cannot inventory $dir"
    [[ -s $out ]] || split_fail "the inventory of $dir is empty"
}

# --- состояние и итог ---------------------------------------------------------------

split_phase() {
    state_get "split_phase_$1" | awk '{print $1}'
}
# Фазы hub-update/worker-update ведёт общий установщик; их отметки читаются
# отдельно, чтобы legacy-отметка не подменяла раздельное доказательство.
split_legacy_phase() { state_get "phase_$1" | awk '{print $1}'; }
split_phase_set() {
    state_set "split_phase_$1" "$2 $(ts)" || split_fail "cannot record split phase $1"
    log "split phase $1: $2"
}

split_require_mode() {
    [[ $(state_get mode) == split && $(state_get format) == 2 ]] \
        || split_refuse "the saved state $STATE is not a split release state; start with prebuild"
    local key missing=()
    for key in version tag sha backend preparation_id gate_sha256 dist_root \
        origin_fetch_fingerprint origin_push_fingerprint github_repo registry mirror_registry site_origin; do
        [[ -n $(state_get "$key") ]] || missing+=("$key")
    done
    ((${#missing[@]} == 0)) \
        || split_refuse "the split state is incomplete (missing: ${missing[*]}); it is not trusted"
    [[ $(state_get backend) == installer ]] \
        || split_refuse "the split state records backend $(state_get backend), not installer"
    local dup
    dup=$(awk -F= '{ seen[$1]++ } END { for (k in seen) if (seen[k] > 1) print k }' "$STATE")
    [[ -z $dup ]] || split_refuse "the split state repeats keys ($(printf '%s' "$dup" | tr '\n' ' ')); it is not trusted"
}

# Эффективные fetch- и push-адреса origin пиннятся отпечатком, а не сырым URL:
# URL может содержать секрет и не должен попадать в состояние или лог. Несколько
# различных pushurl — неожиданная раскладка, её не угадываем.
split_origin_fingerprints() {
    local -a fetch=() push=()
    local one
    mapfile -t fetch < <(git remote get-url --all origin 2>/dev/null) || true
    mapfile -t push < <(git remote get-url --push --all origin 2>/dev/null) || true
    ((${#fetch[@]})) || split_refuse "origin has no fetch URL"
    ((${#push[@]})) || split_refuse "origin has no push URL"
    mapfile -t fetch < <(printf '%s\n' "${fetch[@]}" | LC_ALL=C sort -u)
    mapfile -t push < <(printf '%s\n' "${push[@]}" | LC_ALL=C sort -u)
    ((${#fetch[@]} == 1)) || split_refuse "origin has more than one distinct fetch URL; the remote layout is not trusted"
    ((${#push[@]} == 1)) || split_refuse "origin has more than one distinct push URL; the remote layout is not trusted"
    one=$(printf '%s' "${fetch[0]}" | sha256sum | cut -d' ' -f1)
    printf 'fetch=%s\n' "$one"
    one=$(printf '%s' "${push[0]}" | sha256sum | cut -d' ' -f1)
    printf 'push=%s\n' "$one"
}

# Каждый вход раздельного пути проверяет исходный чекаут, а не только HEAD:
# первичная копия, main, чистое дерево, точный SHA, неизменный origin и backend.
# detect_backend сам отказывает через split_refuse, потому что refuse() в раздельном
# режиме направлен сюда.
split_check_checkout() {
    local abs common top branch head dirty
    abs=$(git rev-parse --absolute-git-dir 2>/dev/null) || split_refuse "cannot read the git directory"
    common=$(cd "$(git rev-parse --git-common-dir)" 2>/dev/null && pwd) || split_refuse "cannot read the common git directory"
    [[ $abs == "$common" ]] || split_refuse "run from the primary checkout, not from a linked worktree"
    top=$(git rev-parse --show-toplevel 2>/dev/null) || split_refuse "cannot read the checkout root"
    [[ $(cd "$top" && pwd -P) == "$(cd "$repo" && pwd -P)" ]] \
        || split_refuse "the checkout root is not this repository"
    branch=$(git symbolic-ref -q --short HEAD || true)
    [[ $branch == main ]] || split_refuse "the checkout is on ${branch:-a detached HEAD}, not on main"
    head=$(git rev-parse HEAD 2>/dev/null) || split_refuse "cannot read HEAD"
    [[ $head == "$SHA" ]] || split_refuse "HEAD moved from the pinned $SHA to $head"
    dirty=$(git status --porcelain --untracked-files=all) || split_refuse "cannot read the worktree status"
    [[ -z $dirty ]] || split_refuse "the worktree is dirty; the split release needs the exact commit"
    local fetch_fp push_fp pins
    pins=$(split_origin_fingerprints) || split_refuse "cannot read the origin destinations"
    fetch_fp=$(sed -n 's/^fetch=//p' <<<"$pins")
    push_fp=$(sed -n 's/^push=//p' <<<"$pins")
    [[ $fetch_fp == "$(state_get origin_fetch_fingerprint)" ]] \
        || split_refuse "the origin fetch destination changed from the pinned fingerprint"
    [[ $push_fp == "$(state_get origin_push_fingerprint)" ]] \
        || split_refuse "the origin push destination changed from the pinned fingerprint"
    split_check_gate
    detect_backend
    [[ $BACKEND == installer ]] \
        || split_refuse "the split path is only for an installer host; this host is $BACKEND"
}

split_check_dist_root() {
    local now pinned
    now=$(readlink -f "$DIST_ROOT") || split_refuse "cannot resolve CANTERLOT_DIST_ROOT=$DIST_ROOT"
    pinned=$(state_get dist_root)
    [[ -n $pinned && $now == "$pinned" ]] \
        || split_refuse "CANTERLOT_DIST_ROOT resolves to $now, not the pinned $pinned"
    [[ $now == /* && $now != / ]] || split_refuse "CANTERLOT_DIST_ROOT is not a safe absolute directory"
}

# Публикационные адреса закрепляются на prebuild и сверяются до тега и публикации:
# пустой CANTERLOT_GITHUB_REPO иначе даёт ложный успех публикации.
split_publication_pins() {
    printf 'github_repo=%s\nregistry=%s\nmirror_registry=%s\nsite_origin=%s\n' \
        "$GITHUB_REPO" "$REGISTRY" "$MIRROR_REGISTRY" "$SITE_ORIGIN_EFF"
}

# Логины обоих реестров проверяются до тега и сразу закрываются: временный
# вход не должен пережить проверку.
split_check_registry_login() {
    registry_open
    registry_close
}

split_check_publication() {
    local strict=${1:-} key value
    if [[ $strict == strict ]]; then
        for key in github_repo registry mirror_registry site_origin; do
            [[ -n $(state_get "$key") ]] \
                || split_refuse "the publication pin $key is missing from the split state; repeat the preparation"
        done
    fi
    [[ -n $GITHUB_REPO ]] || split_refuse "CANTERLOT_GITHUB_REPO is empty: publication destinations are not pinned"
    [[ -s $FORGEJO_TOKEN_PATH ]] || split_refuse "no Forgejo token file $FORGEJO_TOKEN_PATH"
    [[ $SITE_ORIGIN_EFF =~ ^https://[^/[:space:]]+$ ]] || split_refuse "effective SITE_ORIGIN is not an https origin"
    while IFS='=' read -r key value; do
        [[ -z $(state_get "$key") || $(state_get "$key") == "$value" ]] \
            || split_refuse "publication destination $key changed from $(state_get "$key") to $value"
    done < <(split_publication_pins)
    gh_has_write_packages || split_refuse "the gh token has no write:packages scope for the mirror"
    [[ $(gh api user --jq .login 2>/dev/null || true) =~ ^[A-Za-z0-9-]+$ ]] \
        || split_refuse "cannot read the gh user name for the mirror login"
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
        [[ -n $key ]] || continue
        # summary и flaky — неавторитетные повторяемые строки настоящего гейта.
        case "$key" in summary | flaky) continue ;; esac
        [[ -z ${have[$key]:-} ]] || split_refuse "the gate attestation repeats the key $key"
        have[$key]=1
        case "$key" in
            sha) seen=1; [[ $value == "$SHA" ]] || split_refuse "the gate attestation was written for $value, not $SHA" ;;
            test_seams | *_seam*) split_refuse "the gate attestation records a test seam ($key=$value): run a real gate" ;;
            npm_ci_exit | check_exit | web_exit | deploy_exit)
                [[ $value == 0 ]] || split_refuse "the gate attestation records $key=$value" ;;
            stress_exit)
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
    scroll_attested "$file" || split_refuse "the gate attestation lacks consistent web_exit and scroll_passed evidence"
    split_gate_hash >/dev/null
    [[ -z $(state_get gate_sha256) || $(state_get gate_sha256) == "$SPLIT_GATE_HASH" ]] \
        || split_refuse "the gate attestation changed since the preparation was pinned"
}

split_write_result() {
    local status=$1 code=$2 reason=$3 tmp link pending
    [[ -n $ATTEMPT_RESULT ]] || return 1
    case "$status" in
        awaiting_compose) pending="run the compose matrix through job_run, then validate and stage; nothing is public" ;;
        prepared) pending="owner word required: scripts/release.sh activate $VER (tag and versioned images are public; GitHub/Forgejo Release, latest and installation are not changed)" ;;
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
        "$(one_line "$reason")" "${ATTEMPT_RESULT:-$RESULT}" "$LOG" >>"$JOURNAL"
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
            prepared) printf -- '- prepared only: tag and versioned images are public; GitHub/Forgejo Release, latest and activation are not changed. `activate` needs the owner word\n' ;;
            done) printf -- '- pending: `EXPECTED_LOGIN=<owner login> scripts/check-proxy.sh %s --positive --installer`\n' "${SITE_ORIGIN_EFF:-<origin>}" ;;
            *) printf -- '- stopped: %s\n' "$reason" ;;
        esac
    } >>"$JOURNAL"
}

split_record_attempt() {
    local status=$1 code=$2 reason=$3 failed=""
    trap '' INT TERM
    FINISHED=1
    set +e
    split_journal_brief "$status" "$code" "$reason" || failed="journal ($JOURNAL)"
    split_write_result "$status" "$code" "$reason${failed:+; REPORTING FAILED:$failed}" || failed+=" result (${ATTEMPT_RESULT:-$RESULT})"
    [[ -z $failed ]] || code=4
    FINISH_CODE=$code
    [[ -z $failed ]] || log "release REPORTING FAILED:$failed; the command outcome is $status"
}

split_finish_record() {
    local status=$1 code=$2 reason=$3 failed="" outcome=$1
    trap '' INT TERM
    FINISHED=1
    set +e
    if [[ $SPLIT_CMD != activate && $SPLIT_STARTED_EPOCH -gt 0 ]]; then
        state_set timing_command_s "$(split_elapsed "$SPLIT_STARTED_EPOCH")" || failed+=" state ($STATE)"
    fi
    split_append_journal "$status" "$reason" || failed="journal ($JOURNAL)"
    state_set last_status "$status" || failed+=" state ($STATE)"
    if [[ $status == "done" ]]; then
        state_set published yes || failed+=" state ($STATE)"
        PUBLISHED=yes
    fi
    if [[ -n $failed ]]; then
        reason="release $outcome: $reason; REPORTING FAILED:$failed"
        status=reporting_failed
        code=4
    fi
    split_write_result "$status" "$code" "$reason" || { code=4; failed+=" result ($RESULT)"; }
    FINISH_CODE=$code
    case "$status" in
        awaiting_compose)
            log "release AWAITING_COMPOSE: $VER ($SHA12) prepared privately; compose input $(state_get evidence_compose_input); published: no"
            ;;
        prepared)
            log "release PREPARED: $VER ($SHA12): tag and versioned images are public; GitHub/Forgejo Release, latest and the installation are not changed; owner word is required for activate"
            ;;
        done)
            log "release PASS: $VER ($SHA12) activated and published; result $RESULT"
            print_owner_checklist
            ;;
        *)
            log "release STOP ($status): $reason; result $RESULT"
            ;;
    esac
    [[ -z $failed ]] || log "release REPORTING FAILED:$failed; the command outcome is $outcome"
}

split_finish() { split_finish_record "$1" "$2" "$3"; exit "$FINISH_CODE"; }
split_refuse() {
    printf '[%s] REFUSED: %s\n' "$(date -u +%H:%M:%S)" "$*" >&2
    if [[ ${SPLIT_MUTATED:-0} == 1 ]]; then
        # После успешного хаба отказ не означает «ничего не изменилось».
        split_fail "$*"
    fi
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
    [[ -z $(git status --porcelain --untracked-files=all) ]] \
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
    split_check_publication
    local dist_root fetch_fp push_fp
    local -a pubpins=()
    while IFS='=' read -r key value; do pubpins+=("$key" "$value"); done < <(split_publication_pins)
    pins=$(split_origin_fingerprints) || split_refuse "cannot read the origin destinations"
    fetch_fp=$(sed -n 's/^fetch=//p' <<<"$pins")
    push_fp=$(sed -n 's/^push=//p' <<<"$pins")
    [[ $fetch_fp =~ ^[0-9a-f]{64}$ && $push_fp =~ ^[0-9a-f]{64}$ ]] \
        || split_refuse "cannot fingerprint the origin destinations"
    dist_root=$(readlink -f "$DIST_ROOT") || split_refuse "cannot resolve CANTERLOT_DIST_ROOT=$DIST_ROOT"
    [[ $dist_root == /* && $dist_root != / ]] || split_refuse "CANTERLOT_DIST_ROOT is not a safe absolute directory"
    state_set_many format 2 mode split command prebuild version "$VER" tag "$TAG" sha "$head" \
        backend installer preparation_id "$PREPARE_ID" started_at "$STARTED_AT" previous_tag "$PREVIOUS_TAG" \
        previous_version "${PREVIOUS_TAG#v}" gate_sha256 "$SPLIT_GATE_HASH" \
        origin_fetch_fingerprint "$fetch_fp" origin_push_fingerprint "$push_fp" \
        dist_root "$dist_root" "${pubpins[@]}" || split_refuse "cannot pin the split state $STATE"
    log "pinned split preparation $PREPARE_ID for $VER ($head), previous release $PREVIOUS_TAG; no tag, push or publication in prebuild"
}

split_origin() {
    SITE_ORIGIN_EFF=$(bash -c 'source "$1/scripts/deploy/deploy.conf"; printf "%s" "${SITE_ORIGIN}"' _ "$repo")
    [[ $SITE_ORIGIN_EFF =~ ^https://[^/[:space:]]+$ ]] || split_refuse "effective SITE_ORIGIN is not an https origin"
}

split_version_key() {
    local major minor patch
    IFS=. read -r major minor patch <<<"$1"
    printf '%d' "$((10#${major} * 1000000000000 + 10#${minor} * 1000000 + 10#${patch}))"
}

split_maintenance_dir() { printf '%s/maintenance' "$STATE_DIR/installer-$VER"; }

split_managed_maintenance() {
    local stable="$STATE_DIR/installer-$VER/stable.facts" prev
    [[ -f $stable && ! -L $stable ]] \
        || split_fail "the stable snapshot is missing for the maintenance mode decision"
    prev=$(sed -n 's/^hub_previous=//p' "$stable" | head -1)
    [[ $prev =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
        || split_fail "the stable snapshot names no installed version for maintenance"
    (( $(split_version_key "$prev") >= $(split_version_key 1.83.0) ))
}

split_installer() {
    if [[ $1 == hub ]]; then
        set -- "$@" --window-sha256 "$(state_get window_sha256)"
    fi
    if [[ $1 == window || $1 == hub ]]; then
        set -- "$@" --maintenance-dir "$(split_maintenance_dir)"
    fi
    if [[ ( $1 == window || $1 == hub ) && $driver != "$repo" ]]; then
        (cd "$repo" && bash "$driver/scripts/deploy/installer.sh" --prepared-here "$@")
        return
    fi
    (cd "$repo" && bash scripts/deploy/installer.sh "$@")
}

# --- prebuild -----------------------------------------------------------------------

split_phase_build() {
    local d="$DIST_ROOT/$SHA12" receipt sums release
    receipt=$(split_ev build-receipt)
    if [[ $(split_phase build) == "done" ]]; then
        split_require build_receipt >/dev/null
        [[ -d $d && ! -L $d ]] || split_fail "the pinned candidate dist $d is missing"
        dist_ok || split_fail "the pinned candidate dist no longer verifies"
        return 0
    fi
    if [[ -e $d ]]; then
        # Первый вход не доверяет старому dist по его собственным SHA256SUMS:
        # нужен отпечаток, записанный сразу после успешной сборки этого запуска.
        [[ -f $receipt && ! -L $receipt ]] \
            || split_fail "an unverified dist exists at $d without a build receipt; move it aside and prebuild into a fresh directory"
        grep -qx "format=1" "$receipt" && grep -qx "sha=$SHA" "$receipt" \
            && grep -qx "version=$VER" "$receipt" && grep -qx "dist=$(readlink -f "$d")" "$receipt" \
            || split_fail "the build receipt does not describe this candidate dist"
        sums=$(sha256sum "$d/SHA256SUMS" | cut -d' ' -f1)
        release=$(sha256sum "$d/RELEASE" | cut -d' ' -f1)
        grep -qx "sha256sums=$sums" "$receipt" && grep -qx "release=$release" "$receipt" \
            || split_fail "the candidate dist changed since its build receipt; it is not trusted"
        log "candidate dist $d already exists with the pinned build receipt"
    else
        log "build: scripts/build-release.sh --candidate (no tag, no origin)"
        state_set log_build "$STATE_DIR/build-candidate-$VER.log"
        CANTERLOT_DIST_ROOT="$DIST_ROOT" scripts/build-release.sh --candidate >"$STATE_DIR/build-candidate-$VER.log" 2>&1 \
            || split_fail "scripts/build-release.sh --candidate failed, see $STATE_DIR/build-candidate-$VER.log"
        [[ -d $d && ! -L $d ]] || split_fail "the candidate build left no dist at $d"
        sums=$(sha256sum "$d/SHA256SUMS" | cut -d' ' -f1)
        release=$(sha256sum "$d/RELEASE" | cut -d' ' -f1)
        printf 'format=1\nsha=%s\nversion=%s\ndist=%s\nsha256sums=%s\nrelease=%s\n' \
            "$SHA" "$VER" "$(readlink -f "$d")" "$sums" "$release" >"$receipt.tmp.$$" \
            || split_fail "cannot write the build receipt"
        mv -fT "$receipt.tmp.$$" "$receipt" || split_fail "cannot install the build receipt"
    fi
    split_store build_receipt "$receipt"
    dist_ok || split_fail "the candidate dist $d does not verify"
    split_phase_set build "done"
}

split_phase_inventory() {
    local inv
    inv=$(split_ev dist-original.sha256)
    mkdir -p "$(split_dir)"
    if [[ $(split_phase inventory) == "done" ]]; then
        split_require dist_original >/dev/null
        split_inventory "$DIST_ROOT/$SHA12" "$STATE_DIR/dist-now.sha256"
        cmp -s "$STATE_DIR/dist-now.sha256" "$(split_require dist_original)" \
            || split_fail "the pinned candidate dist changed since the inventory"
        return 0
    fi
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
    if [[ $(split_phase images) == "done" ]]; then
        split_require images_ids >/dev/null
        return 0
    fi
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
    local receipt ids log
    receipt=$(split_ev scan.receipt)
    if [[ $(split_phase scan) == "done" ]]; then
        split_require scan >/dev/null
        log=$(state_get log_scan)
        [[ -f $log && ! -L $log ]] || split_fail "the pinned scan log is missing"
        [[ $(sha256sum "$log" | cut -d' ' -f1) == "$(sed -n 's/^log_sha256=//p' "$receipt" | head -1)" ]] \
            || split_fail "the scan log changed since its receipt"
        return 0
    fi
    phase_scan
    ids=$(split_require images_ids)
    printf 'format=1\nsha=%s\nversion=%s\nimages_sha256=%s\nlog_sha256=%s\n' \
        "$SHA" "$VER" "$(sha256sum "$ids" | cut -d' ' -f1)" \
        "$(sha256sum "$(state_get log_scan)" | cut -d' ' -f1)" >"$receipt" \
        || split_fail "cannot write the scan receipt"
    split_store scan "$receipt"
    split_phase_set scan "done"
}

# Прежний опубликованный выпуск: compose-файлы, SHA256SUMS и образы по digest.
# Раздельному пути нужен updater прежнего выпуска; без него пропусков не бывает,
# и выпуск идёт обычным путём.
split_phase_previous() {
    local tag dir out ids name digest pattern source have=0 ref id json='{}'
    if [[ $(split_phase previous) == "done" ]]; then
        split_require images_previous >/dev/null
        split_require previous_compose >/dev/null
        split_require previous_updater_compose >/dev/null
        split_require previous_sums >/dev/null
        return 0
    fi
    tag=$(state_get previous_tag)
    [[ -n $tag ]] || split_fail "the state has no previous published release"
    dir=$(split_ev previous)
    state_set log_previous "$dir/download.log"
    mkdir -p "$dir"
    : >"$dir/download.log"
    gh release download "$tag" --repo "$GITHUB_REPO" --pattern compose.yaml --dir "$dir" --clobber >>"$dir/download.log" 2>&1 \
        || split_fail "cannot download compose.yaml of $tag, see $dir/download.log"
    gh release view "$tag" --repo "$GITHUB_REPO" --json assets --jq '.assets[].name' >"$dir/assets.txt" 2>>"$dir/download.log" \
        || split_fail "cannot list the assets of $tag, see $dir/download.log"
    grep -qx 'compose.updater.yaml' "$dir/assets.txt" \
        || split_fail "the previous release $tag has no updater image; the split matrix cannot run, use the usual release path"
    have=1
    gh release download "$tag" --repo "$GITHUB_REPO" --pattern compose.updater.yaml --dir "$dir" --clobber >>"$dir/download.log" 2>&1 \
        || split_fail "cannot download compose.updater.yaml of $tag"
    gh release download "$tag" --repo "$GITHUB_REPO" --pattern SHA256SUMS --dir "$dir" --clobber >>"$dir/download.log" 2>&1 \
        || split_fail "cannot download SHA256SUMS of $tag"
    grep -q ' compose.yaml$' "$dir/SHA256SUMS" \
        || split_fail "SHA256SUMS of $tag has no compose.yaml entry"
    grep -q ' compose.updater.yaml$' "$dir/SHA256SUMS" \
        || split_fail "SHA256SUMS of $tag has no compose.updater.yaml entry"
    (cd "$dir" && grep -E ' compose(\.updater)?\.yaml$' SHA256SUMS | sha256sum -c -) >>"$dir/download.log" 2>&1 \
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
    if [[ $(split_phase compat) == "done" ]]; then
        split_require compat >/dev/null
        [[ $(state_get compat_sha256) =~ ^[0-9a-f]{64}$ ]] || split_fail "the pinned compat hash is missing"
        return 0
    fi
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
    if [[ $(split_phase stable) == "done" ]]; then
        split_require stable >/dev/null
        [[ $(state_get stable_sha256) =~ ^[0-9a-f]{64}$ ]] || split_fail "the pinned stable hash is missing"
        return 0
    fi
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
    if [[ $(split_phase input) == "done" ]]; then
        split_require compose_input >/dev/null
        split_require images_ids >/dev/null
        split_require images_previous >/dev/null
        return 0
    fi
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
    split_finish awaiting_compose 0 \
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
    local input out mode existing tmp
    input=$(split_require compose_input)
    mode="all"
    [[ -z $SPLIT_UPDATER_JOB ]] || mode="split"
    existing=$(split_ev verified.json)
    if [[ -f $existing ]]; then
        # Уже проверенный отчёт не заменяется: ни validate, ни stage не ходят в
        # job-outputs повторно и не зависят от срока хранения задач.
        split_require verified >/dev/null
        [[ $(state_get compose_job) == "$SPLIT_FROM_JOB" \
            && $(state_get compose_updater_job) == "$SPLIT_UPDATER_JOB" ]] \
            || split_fail "another job pair is already pinned for this preparation"
        verified_path=$(split_require verified) || exit 2
        split_check_summary "$verified_path" "$mode"
        return 0
    fi
    if [[ -n $(split_phase tag)$(split_phase push)$(split_phase push-images)$(split_phase stage-assets)$(split_phase payload)$(split_phase stage-installer) ]]; then
        split_fail "stage already started; a new compose report is never accepted"
    fi
    tmp=$(split_ev "verified.new.$$")
    rm -f -- "$tmp"
    state_set log_verify "$STATE_DIR/verify-$VER.log"
    if [[ $mode == split ]]; then
        bash scripts/compose-e2e/runner.sh verify --input "$input" --from-job "$SPLIT_FROM_JOB" \
            --updater-job "$SPLIT_UPDATER_JOB" --out "$tmp" >"$STATE_DIR/verify-$VER.log" 2>&1
    else
        bash scripts/compose-e2e/runner.sh verify --input "$input" --from-job "$SPLIT_FROM_JOB" \
            --out "$tmp" >"$STATE_DIR/verify-$VER.log" 2>&1
    fi || { tail -20 "$STATE_DIR/verify-$VER.log"; split_fail "compose runner verify refused the job outputs, see $STATE_DIR/verify-$VER.log"; }
    [[ -f $tmp && ! -L $tmp ]] || split_fail "the verified summary is missing or is a symlink"
    split_check_summary "$tmp" "$mode"
    [[ ! -e $existing && ! -L $existing ]] || split_fail "a verified summary appeared while validating; it is not replaced"
    mv -fT "$tmp" "$existing" || split_fail "cannot install the verified summary"
    split_store verified "$existing"
    state_set_many compose_job "$SPLIT_FROM_JOB" compose_updater_job "$SPLIT_UPDATER_JOB" \
        compose_summary_sha256 "$(sha256sum "$existing" | cut -d' ' -f1)" \
        || split_fail "cannot bind the verified summary to its jobs"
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
    case "$(state_get last_status)" in
        prepared | done) split_refuse "the preparation is already $(state_get last_status); validate only runs before stage" ;;
    esac
    if [[ -n $(split_phase tag)$(split_phase push)$(split_phase push-images)$(split_phase stage-assets)$(split_phase payload)$(split_phase stage-installer) ]]; then
        split_refuse "stage already started; validate never runs after a public step"
    fi
    split_check_checkout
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
    split_finish awaiting_compose 0 \
        "verified compose report for jobs $SPLIT_FROM_JOB${SPLIT_UPDATER_JOB:+/$SPLIT_UPDATER_JOB}; nothing is tagged, pushed or changed"
}

# --- stage --------------------------------------------------------------------------

split_tag_signed() {
    git tag -s "$TAG" "$SHA" -m "Версия $VER" >/dev/null 2>&1 || split_fail "git tag -s $TAG $SHA failed"
}

split_tag_local_absent() {
    ! git rev-parse -q --verify "refs/tags/$TAG" >/dev/null 2>&1 \
        || split_fail "the local tag $TAG already exists; a foreign tag is never adopted"
}

split_tag_remote_absent() {
    local refs
    refs=$(git ls-remote --tags origin "refs/tags/$TAG" "refs/tags/$TAG^{}") \
        || split_fail "cannot read the remote tag $TAG"
    [[ -z $refs ]] || split_fail "the remote tag $TAG already exists; a foreign tag is never adopted"
}

split_verify_tag() {
    local type commit oid subject pinned
    type=$(git cat-file -t "refs/tags/$TAG" 2>/dev/null) || split_fail "tag $TAG is missing"
    [[ $type == tag ]] || split_fail "tag $TAG is not an annotated tag object"
    commit=$(git rev-parse "$TAG^{commit}") || split_fail "cannot peel tag $TAG"
    [[ $commit == "$SHA" ]] || split_fail "tag $TAG points to $commit, not $SHA"
    git tag -v "$TAG" >/dev/null 2>&1 || split_fail "tag $TAG has no valid signature; a signed tag is required"
    subject=$(git tag -l --format='%(contents:subject)' "$TAG") \
        || split_fail "cannot read the tag subject of $TAG"
    [[ $subject == "Версия $VER" ]] || split_fail "tag $TAG has an unexpected subject: $subject"
    oid=$(git rev-parse "refs/tags/$TAG")
    [[ $oid =~ ^[0-9a-f]{40}$ ]] || split_fail "cannot read the tag object id of $TAG"
    pinned=$(state_get tag_object)
    [[ -z $pinned || $pinned == "$oid" ]] \
        || split_fail "tag $TAG object $oid is not the pinned $pinned"
}

split_tag_intent() {
    local file tmp
    file=$(split_ev tag-intent)
    if [[ -f $file ]]; then
        split_require tag_intent >/dev/null
        grep -qx "sha=$SHA" "$file" && grep -qx "tag=$TAG" "$file" \
            && grep -qx "version=$VER" "$file" && grep -qx "preparation_id=$PREPARE_ID" "$file" \
            || split_fail "the tag intent names another commit, tag or preparation"
        return 0
    fi
    tmp="$file.tmp.$$"
    printf 'format=1
tag=%s
sha=%s
version=%s
preparation_id=%s
' "$TAG" "$SHA" "$VER" "$PREPARE_ID" >"$tmp" \
        || split_fail "cannot write the tag intent"
    if ! (set -C; : >"$file") 2>/dev/null; then
        rm -f "$tmp"
        split_fail "another process created the tag intent $file"
    fi
    mv -f "$tmp" "$file" || split_fail "cannot install the tag intent"
    split_store tag_intent "$file"
}

split_remote_facts() {
    local refs
    refs=$(git ls-remote origin "refs/heads/main" "refs/tags/$TAG" "refs/tags/$TAG^{}") || return 1
    printf '%s\n' "$refs"
}

split_remote_pinned() {
    local refs oid main tag peeled
    refs=$(split_remote_facts) || return 1
    oid=$(state_get tag_object)
    main=$(awk '$2 == "refs/heads/main" {print $1}' <<<"$refs")
    tag=$(awk -v r="refs/tags/$TAG" '$2 == r {print $1}' <<<"$refs")
    peeled=$(awk -v r="refs/tags/$TAG^{}" '$2 == r {print $1}' <<<"$refs")
    [[ $main == "$SHA" && $tag == "$oid" && $peeled == "$SHA" ]]
}

split_phase_tag() {
    local oid file
    if [[ $(split_phase tag) == "done" ]]; then
        split_require tag_intent >/dev/null
        split_verify_tag
        oid=$(state_get tag_object)
        [[ -n $oid ]] || split_fail "the tag object id is not pinned"
        return 0
    fi
    split_check_checkout
    split_check_publication strict
    split_check_gate
    file=$(split_ev tag-intent)
    if [[ ! -f $file ]]; then
        split_tag_local_absent
        split_tag_remote_absent
    fi
    if [[ -f $file ]] && [[ -z $(state_get tag_object) ]] \
        && git rev-parse -q --verify "refs/tags/$TAG" >/dev/null 2>&1; then
        split_fail "a tag $TAG exists after the tag intent but its object was never pinned; review the tag by hand before retrying"
    fi
    split_tag_intent
    if ! git rev-parse -q --verify "refs/tags/$TAG" >/dev/null 2>&1; then
        split_tag_signed
    fi
    split_verify_tag
    oid=$(git rev-parse "refs/tags/$TAG")
    state_set_many tag_object "$oid" || split_fail "cannot pin the tag object"
    printf 'format=1\ntag=%s\nsha=%s\ntag_object=%s\n' "$TAG" "$SHA" "$oid" >"$(split_ev tag-object)" \
        || split_fail "cannot write the tag object evidence"
    split_store tag_object "$(split_ev tag-object)"
    split_phase_set tag "done"
}

split_phase_push() {
    local refs oid main tag peeled
    split_check_checkout
    split_check_gate
    oid=$(state_get tag_object)
    [[ $oid =~ ^[0-9a-f]{40}$ ]] || split_fail "no pinned tag object"
    [[ $(git rev-parse "refs/tags/$TAG") == "$oid" ]] || split_fail "the local tag object moved from $oid"
    if [[ $(split_phase push) == "done" ]]; then
        split_remote_pinned || split_fail "origin no longer shows the pinned main, tag object and commit"
        return 0
    fi
    refs=$(split_remote_facts) || split_fail "cannot read origin"
    main=$(awk '$2 == "refs/heads/main" {print $1}' <<<"$refs")
    tag=$(awk -v r="refs/tags/$TAG" '$2 == r {print $1}' <<<"$refs")
    peeled=$(awk -v r="refs/tags/$TAG^{}" '$2 == r {print $1}' <<<"$refs")
    [[ -z $tag || $tag == "$oid" ]] \
        || split_fail "the remote tag $TAG is $tag, not the pinned $oid; it is never overwritten"
    [[ -z $peeled || $peeled == "$SHA" ]] \
        || split_fail "the remote tag $TAG peels to $peeled, not $SHA"
    if [[ $main == "$SHA" && $tag == "$oid" && $peeled == "$SHA" ]]; then
        log "origin already has main and $TAG at $SHA12"
    else
        # Явные объекты: main пиннится SHA, тег — его собственным OID. Оба ref
        # обновляются одной атомарной операцией; не fast-forward main отвергается.
        git push --atomic origin "$SHA:refs/heads/main" "$oid:refs/tags/$TAG" \
            || split_fail "git push --atomic of the pinned main and tag object failed"
        split_remote_pinned || split_fail "origin does not show the pinned main, tag object and commit after the push"
    fi
    split_phase_set push "done"
}

split_verify_scan_receipt() {
    local receipt ids log
    receipt=$(split_require scan) || exit 2
    ids=$(split_require images_ids) || exit 2
    log=$(state_get log_scan)
    [[ -f $log && ! -L $log ]] || split_fail "the scan log is missing"
    grep -qx "sha=$SHA" "$receipt" || split_fail "the scan receipt belongs to another commit"
    grep -qx "version=$VER" "$receipt" || split_fail "the scan receipt belongs to another version"
    [[ $(sed -n 's/^images_sha256=//p' "$receipt" | head -1) == "$(sha256sum "$ids" | cut -d' ' -f1)" ]] \
        || split_fail "the scan receipt does not name the pinned image ids"
    [[ $(sed -n 's/^log_sha256=//p' "$receipt" | head -1) == "$(sha256sum "$log" | cut -d' ' -f1)" ]] \
        || split_fail "the scan log changed since its receipt"
}

split_phase_proof() {
    split_verify_scan_receipt
    split_require images_ids >/dev/null
    split_require images_previous >/dev/null
    split_job_args
    [[ $(state_get compose_job) == "$SPLIT_FROM_JOB" \
        && $(state_get compose_updater_job) == "$SPLIT_UPDATER_JOB" ]] \
        || split_fail "the requested job pair differs from the verified preparation"
    split_require verified >/dev/null
    verified_path=$(split_require verified) || exit 2
    split_check_summary "$verified_path" "$([[ -z $SPLIT_UPDATER_JOB ]] && echo all || echo split)"
    split_phase_set proof "done"
}

# До первого публичного шага посторонний dist-before-assets не должен обходить
# проверку исходного inventory: backup обязан быть закреплённым оригиналом, а
# src — либо отсутствовать, либо быть полным допустимым финалом. Иначе стоп.
split_check_interrupted_assets() {
    local src backup original
    src="$DIST_ROOT/$SHA12"
    backup=$(split_ev dist-before-assets)
    [[ -e $backup || -L $backup ]] || return 1
    [[ -d $backup && ! -L $backup ]] || split_fail "the private stage-assets backup is not a directory"
    split_inventory "$backup" "$STATE_DIR/backup-recheck.sha256"
    original=$(split_require dist_original) || exit 2
    cmp -s "$STATE_DIR/backup-recheck.sha256" "$original" \
        || split_fail "a stray private backup is not the pinned original dist"
    if [[ -e $src || -L $src ]]; then
        split_inventory "$src" "$STATE_DIR/src-recheck.sha256"
        if cmp -s "$STATE_DIR/src-recheck.sha256" "$original"; then
            split_fail "the original dist and its backup both exist; the layout is ambiguous"
        fi
        split_assert_stage_assets "$original" "$STATE_DIR/src-recheck.sha256" "$src"
        log "the interrupted stage-assets destination is the complete allowlisted final dist"
    else
        log "only the pinned original backup exists; stage-assets will restore it"
    fi
    return 0
}

split_phase_recheck() {
    local out name id latest
    # Стабильный снимок допустим на stage и не перезаписывается: он проверяет,
    # что хост с подготовки не изменился. Повтор stage тоже сверяет хост.
    out=$(split_ev stable-stage.facts)
    rm -f -- "$out"
    split_installer stable --session "$INSTALLER_SESSION" --version "$VER" --sha12 "$SHA12" \
        --origin "$SITE_ORIGIN_EFF" --compat-sha256 "$(state_get compat_sha256)" >"$out" 2>&1 \
        || { tail -20 "$out"; split_fail "the stable snapshot changed or cannot be rechecked, see $out"; }
    [[ $(sed -n 's/^stable_sha256=//p' "$out" | head -1) == "$(state_get stable_sha256)" ]] \
        || split_fail "the stable snapshot changed since prebuild; repeat the preparation"
    # Прежний опубликованный compose-тег пересчитывается до первого публичного шага:
    # пока шла E2E, мог выйти следующий выпуск.
    latest=$(previous_compose_tag) || split_fail "cannot re-evaluate the previous published release"
    [[ $latest == "$(state_get previous_tag)" ]] \
        || split_fail "the previous published compose release moved from $(state_get previous_tag) to $latest; repeat the preparation"
    # Отпечаток прежнего опубликованного выпуска: те же файлы и та же SHA256SUMS.
    out=$(split_ev previous-stage)
    rm -rf -- "$out"
    mkdir -p "$out"
    gh release download "$(state_get previous_tag)" --repo "$GITHUB_REPO" --pattern compose.yaml --dir "$out" --clobber \
        >"$out/download.log" 2>&1 || split_fail "the previous release files cannot be downloaded again"
    gh release download "$(state_get previous_tag)" --repo "$GITHUB_REPO" --pattern compose.updater.yaml --dir "$out" --clobber \
        >>"$out/download.log" 2>&1 || split_fail "the previous updater compose cannot be downloaded again"
    gh release download "$(state_get previous_tag)" --repo "$GITHUB_REPO" --pattern SHA256SUMS --dir "$out" --clobber \
        >>"$out/download.log" 2>&1 || split_fail "the previous SHA256SUMS cannot be downloaded again"
    cmp -s "$out/compose.yaml" "$(split_require previous_compose)" \
        || split_fail "the previous release compose.yaml changed since prebuild"
    cmp -s "$out/compose.updater.yaml" "$(split_require previous_updater_compose)" \
        || split_fail "the previous release compose.updater.yaml changed since prebuild"
    cmp -s "$out/SHA256SUMS" "$(split_require previous_sums)" \
        || split_fail "the previous release SHA256SUMS changed since prebuild"
    grep -q ' compose.yaml$' "$out/SHA256SUMS" \
        || split_fail "the previous SHA256SUMS has no compose.yaml entry"
    grep -q ' compose.updater.yaml$' "$out/SHA256SUMS" \
        || split_fail "the previous SHA256SUMS has no compose.updater.yaml entry"
    (cd "$out" && grep -E ' compose(\.updater)?\.yaml$' SHA256SUMS | sha256sum -c -) >>"$out/download.log" 2>&1 \
        || split_fail "the previous compose files do not verify against SHA256SUMS"
    if ! split_check_interrupted_assets; then
        split_inventory "$DIST_ROOT/$SHA12" "$STATE_DIR/dist-recheck.sha256"
        if [[ $(split_phase stage-assets) == "done" ]]; then
            cmp -s "$STATE_DIR/dist-recheck.sha256" "$(split_require final_dist_inventory)" \
                || split_fail "the final dist differs from the pinned stage-assets inventory"
        else
            cmp -s "$STATE_DIR/dist-recheck.sha256" "$(split_require dist_original)" \
                || split_fail "the candidate dist differs from the pinned original before the public step"
        fi
    fi
    local name id ids prev
    ids=$(split_require images_ids) || exit 2
    prev=$(split_require images_previous) || exit 2
    while IFS= read -r name; do
        id=$(jq -r --arg n "$name" '.[$n].id // empty' "$ids") || id=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || split_fail "the candidate image $name has no pinned id"
        docker image inspect "$id" >/dev/null 2>&1 || split_fail "the candidate image $name ($id) is no longer local"
    done < <(jq -r 'keys[]' "$ids")
    while IFS= read -r name; do
        id=$(jq -r --arg n "$name" '.[$n].id // empty' "$prev") || id=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || split_fail "the previous image $name has no pinned id"
        docker image inspect "$id" >/dev/null 2>&1 || split_fail "the previous image $name ($id) is no longer local"
    done < <(jq -r 'keys[] | select(. != "_updater")' "$prev")
    split_check_image_ids "$ids" candidate
    split_verify_scan_receipt
    split_phase_set recheck "done"
}

split_check_image_ids() {
    local file=$1 kind=$2 name id evid
    while IFS= read -r name; do
        id=$(state_get "image_${name}_id")
        evid=$(jq -r --arg n "$name" '.[$n].id // empty' "$file") || evid=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ && $id == "$evid" ]] \
            || split_fail "the $kind image $name id $id is not the pinned checked id $evid"
    done < <(jq -r 'keys[] | select(. != "_updater")' "$file")
}


# Обогащённый images.json обязан называть ровно проверенные id и записанные
# digest каждого из пяти образов. Чужой или частичный файл не легитимизируется.
split_verify_enriched_images() {
    local file=$1 ids name id digest
    [[ -f $file && ! -L $file ]] || split_fail "the enriched images file $file is missing or is a symlink"
    ids=$(split_require images_ids) || exit 2
    jq -e --slurpfile ids "$ids" '
        (keys | sort) == ["hub", "speech", "updater", "web", "worker"] and
        all(.[]; (.id | test("^sha256:[0-9a-f]{64}$")) and (.digest | test("^sha256:[0-9a-f]{64}$"))) and
        all(to_entries[]; .value.id == $ids[0][.key].id)
    ' "$file" >/dev/null || split_fail "the enriched images file does not match the checked image ids: $file"
    for name in hub web worker speech updater; do
        id=$(jq -r --arg n "$name" '.[$n].id' "$file")
        digest=$(jq -r --arg n "$name" '.[$n].digest' "$file")
        [[ $id == "$(state_get "image_${name}_id")" && $digest == "$(state_get "image_${name}_digest")" ]] \
            || split_fail "the enriched image $name does not match the checked id and digest"
    done
}

split_install_enriched_images() {
    local tmp=$1 out
    out=$(split_ev images.final.json)
    split_verify_enriched_images "$tmp"
    if [[ -e $out || -L $out ]]; then
        cmp -s "$tmp" "$out" \
            || split_fail "an existing enriched images file differs from the checked images; it is not replaced"
        rm -f -- "$tmp"
    else
        ln "$tmp" "$out" 2>/dev/null || {
            if [[ -f $out ]] && cmp -s "$tmp" "$out"; then
                rm -f -- "$tmp"
            else
                split_fail "cannot install the enriched images file without clobbering"
            fi
        }
        rm -f -- "$tmp" 2>/dev/null || true
    fi
    split_verify_enriched_images "$out"
}

split_phase_push_images() {
    local out tmp
    split_check_checkout
    split_check_gate
    split_check_publication strict
    if [[ $(split_phase push-images) == "done" ]]; then
        out=$(split_require images_final) || exit 2
        split_verify_enriched_images "$out"
        split_verify_registries
        return 0
    fi
    phase_push_images
    write_images_json || split_fail "cannot write the enriched images file"
    tmp=$(split_ev "images.final.new.$$")
    rm -f -- "$tmp"
    cp "$STATE_DIR/images-$VER.json" "$tmp" || split_fail "cannot prepare the enriched images file"
    split_install_enriched_images "$tmp"
    split_store images_final "$(split_ev images.final.json)"
    split_verify_registries
    split_phase_set push-images "done"
}

split_verify_registries() {
    local alog
    verify_remote_digests
    alog=$(split_ev anonymous-pull.log)
    : >"$alog"
    require_anonymous_pull "$alog" "$(speech_model_default)"
    # Учётные данные живут только до конца реестровых проверок: PBS, перезапуск
    # хаба и воркера не должны видеть временный вход на диске.
    registry_close
}

# Точный белый список изменений stage-assets: только штатные compose-файлы,
# env.example, обе суммы и inventory. Любое иное добавление, удаление или
# изменение файла — отказ, а не «новая сумма».
split_assert_stage_assets() {
    local original=$1 final=$2 dir=$3 path kind rest
    while read -r path kind rest; do
        [[ -n $path ]] || continue
        case "$path" in
            ./publish/compose.yaml | ./publish/compose.grpc.yaml | ./publish/compose.sandbox.yaml | \
                ./publish/compose.updater.yaml | ./publish/env.example | ./publish/SHA256SUMS | \
                ./SHA256SUMS | ./assets.inventory) ;;
            *) split_fail "stage-assets changed an unexpected path $path ($kind)" ;;
        esac
    done < <(awk 'NR==FNR { old[$2]=$1; next }
        { new[$2]=$1 }
        END {
            for (p in old) {
                if (!(p in new)) print p " removed"
                else if (old[p] != new[p]) print p " changed"
            }
            for (p in new) if (!(p in old)) print p " added"
        }' "$original" "$final")
    [[ -f "$dir/assets.inventory" ]] || split_fail "the final dist has no assets.inventory"
    [[ $(wc -l <"$dir/assets.inventory") == "12" ]] \
        || split_fail "the final dist inventory does not list exactly 12 files"
    [[ $(find "$dir/publish" -mindepth 1 -maxdepth 1 -type f | wc -l) == "12" ]] \
        || split_fail "the final dist publish directory does not hold exactly 12 files"
    (cd "$dir" && sha256sum --quiet -c SHA256SUMS) \
        || split_fail "the final dist does not verify against its SHA256SUMS"
    grep -qx "source=$SHA" "$dir/RELEASE" || split_fail "the final dist RELEASE does not name $SHA"
    grep -qx 'format=1' "$dir/EXPECT" || split_fail "the final dist EXPECT has no format=1"
}

split_same_fs() {
    local a b ma mb
    ma=$(stat -c %d "$1") || split_fail "cannot stat $1"
    mb=$(stat -c %d "$2") || split_fail "cannot stat $2"
    [[ $ma == "$mb" ]] || split_fail "dist and private scratch are on different file systems; atomic rename is not possible"
}

split_phase_stage_assets() {
    local src work backup inv now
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
    # Прерывание после первого rename: исходный dist лежит в приватной резервной
    # копии. Никогда не удаляем ни одну из копий: либо доказуемо возвращаем
    # исходную, либо принимаем только полный финальный dist по белому списку,
    # иначе останавливаемся на неоднозначной раскладке.
    if [[ -e $backup || -L $backup ]]; then
        [[ -d $backup && ! -L $backup ]] || split_fail "the private backup $backup is not a directory; nothing is deleted"
        split_inventory "$backup" "$STATE_DIR/backup-inv.sha256"
        cmp -s "$STATE_DIR/backup-inv.sha256" "$(split_require dist_original)" \
            || split_fail "the private backup is not the pinned original dist; nothing is deleted"
        if [[ ! -e $src && ! -L $src ]]; then
            split_same_fs "$(dirname "$src")" "$(dirname "$backup")"
            mv -fT "$backup" "$src" || split_fail "cannot restore the pinned original dist"
            log "restored the pinned original dist after an interrupted stage-assets"
        else
            split_inventory "$src" "$STATE_DIR/src-inv.sha256"
            if cmp -s "$STATE_DIR/src-inv.sha256" "$(split_require dist_original)"; then
                split_fail "both the original dist and its backup exist; the layout is ambiguous and nothing is deleted"
            fi
                    original=$(split_require dist_original) || exit 2
            if ! split_assert_stage_assets "$original" "$STATE_DIR/src-inv.sha256" "$src"; then
                split_fail "the interrupted final dist is not the exact stage-assets result; nothing is deleted"
            fi
            inv=$(split_ev final-dist.sha256)
            cp "$STATE_DIR/src-inv.sha256" "$inv" || split_fail "cannot record the recovered final dist inventory"
            split_store final_dist_inventory "$inv"
            split_phase_set stage-assets "done"
            log "accepted the complete final dist left by an interrupted stage-assets"
            return 0
        fi
    fi
    [[ -d $src && ! -L $src ]] || split_fail "the candidate dist $src is missing or is a symlink"
    # work — только приватная новая копия под split-каталогом.
    case "$work" in "$(split_dir)"/dist-stage-assets) ;; *) split_fail "unsafe private scratch path $work" ;; esac
    rm -rf -- "$work"
    cp -a "$src" "$work" || split_fail "cannot copy the candidate dist for stage-assets"
    # release-assets меняет только штатные compose-файлы и суммы; исходный dist
    # до подмены обязан совпасть с закреплённым перечнем.
    bash scripts/compose/release-assets.sh --dist "$work" --images "$(split_require images_final)" --version "$VER" \
        >"$STATE_DIR/stage-assets-$VER.log" 2>&1 \
        || { tail -20 "$STATE_DIR/stage-assets-$VER.log"; split_fail "scripts/compose/release-assets.sh failed on the private copy"; }
    split_inventory "$work" "$STATE_DIR/work-inv.sha256"
    original=$(split_require dist_original) || exit 2
    split_assert_stage_assets "$original" "$STATE_DIR/work-inv.sha256" "$work"
    split_inventory "$src" "$STATE_DIR/dist-now.sha256"
    cmp -s "$STATE_DIR/dist-now.sha256" "$(split_require dist_original)" \
        || split_fail "the candidate dist changed before the atomic placement; nothing is replaced"
    [[ ! -e $backup && ! -L $backup ]] || split_fail "a private backup already exists; the layout is ambiguous"
    split_same_fs "$(dirname "$src")" "$(dirname "$work")"
    mv -fT "$src" "$backup" || split_fail "cannot move the candidate dist aside"
    if ! mv -fT "$work" "$src"; then
        mv -fT "$backup" "$src" 2>/dev/null || true
        split_fail "cannot place the final dist; the candidate was restored"
    fi
    inv=$(split_ev final-dist.sha256)
    split_inventory "$src" "$inv"
    original=$(split_require dist_original) || exit 2
    split_assert_stage_assets "$original" "$inv" "$src"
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
    split_verify_preflight_files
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
    split_verify_preflight_files
    split_store stage "$out"
    split_phase_set stage-installer "done"
}

split_stage() {
    SPLIT_FAIL_STATUS=stage_failed
    SPLIT_FAIL_CODE=1
    [[ $(state_get last_status) != "done" ]] || split_refuse "the release is already activated; stage never runs again"
    if [[ -n $(split_phase window)$(split_legacy_phase hub-update)$(split_legacy_phase worker-update) ]]; then
        split_refuse "activation already started; stage never runs again"
    fi
    split_require_mode
    [[ $(state_get sha) == "$SHA" ]] || split_refuse "the saved preparation is for another commit"
    split_origin
    split_check_checkout
    split_check_dist_root
    split_check_publication strict
    split_check_registry_login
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
    CURRENT_PHASE="push-images"
    split_phase_push_images
    CURRENT_PHASE="stage-assets"
    split_phase_stage_assets
    CURRENT_PHASE=payload
    split_phase_payload
    CURRENT_PHASE="stage-installer"
    split_phase_stage_installer
    CURRENT_PHASE="done"
    state_set prepared_marker yes
    split_finish prepared 0 \
        "tag $TAG and versioned images are public; GitHub/Forgejo Release, latest and the installation are not changed; the 12 payload files are staged on the hub"
}

# --- activate -----------------------------------------------------------------------

# Внешние пины установщика проверяются по самим файлам, а не только по
# stdout-квитанции: подмена preflight.facts или window.* не должна пережить
# повтор activate.
split_fact() { sed -n "s/^$2=//p" "$1" 2>/dev/null | sed -n 1p; }

split_verify_preflight_files() {
    local receipt sf hash stable compat manifest stage
    receipt=$(split_require preflight)
    hash=$(state_get preflight_sha256)
    sf="${INSTALLER_SESSION}/preflight.facts"
    [[ -f $sf && ! -L $sf ]] || split_fail "the preflight facts ${sf} are missing"
    [[ $(sha256sum "$sf" | cut -d' ' -f1) == "$hash" ]] \
        || split_fail "the preflight facts differ from the pinned preflight_sha256"
    [[ $(sed -n 's/^preflight_sha256=//p' "$receipt" | head -1) == "$hash" ]] \
        || split_fail "the preflight receipt does not name the pinned facts hash"
    stable=$(split_fact "$sf" stable_sha256)
    compat=$(split_fact "$sf" compat_sha256)
    [[ $stable == "$(state_get stable_sha256)" && $compat == "$(state_get compat_sha256)" ]] \
        || split_fail "the preflight facts do not bind the pinned stable/compat evidence"
    manifest=$(split_fact "$sf" payload_manifest_sha256)
    [[ $manifest =~ ^[0-9a-f]{64}$ ]] || split_fail "the preflight facts have no payload manifest hash"
    stage=$(split_fact "$sf" stage_dir)
    [[ -n $stage ]] || split_fail "the preflight facts name no staging directory"
    if [[ -n $(state_get stage_dir) && $stage != "$(state_get stage_dir)" ]]; then
        split_fail "the preflight staging directory differs from the pinned one"
    fi
}

split_verify_window_files() {
    local receipt=$1 hash=$2 baseline=$3 facts manifest name expected root="$STATE_DIR/installer-$VER"
    facts=$(sed -n 's/^window_facts=//p' "$receipt" | head -1)
    manifest=$(sed -n 's/^window_manifest=//p' "$receipt" | head -1)
    [[ $hash =~ ^[0-9a-f]{64}$ && $baseline =~ ^[0-9a-f]{64}$ \
        && $(split_fact "$receipt" window_sha256) == "$hash" && $(split_fact "$receipt" baseline_sha256) == "$baseline" \
        && $facts == "$INSTALLER_SESSION/window.facts" && $manifest == "$INSTALLER_SESSION/window.manifest" ]] \
        || split_fail "the window receipt does not match the pinned session and hashes"
    [[ -n $facts && -f $facts && ! -L $facts ]] || split_fail "the window facts are missing or are a symlink"
    [[ -n $manifest && -f $manifest && ! -L $manifest ]] || split_fail "the window manifest is missing or is a symlink"
    [[ $(sha256sum "$facts" | cut -d' ' -f1) == "$hash" ]] || split_fail "the window facts differ from window_sha256"
    [[ $(sha256sum "$manifest" | cut -d' ' -f1) == "$baseline" ]] || split_fail "the window manifest differs from baseline_sha256"
    [[ $(split_fact "$facts" baseline_sha256) == "$baseline" ]] \
        || split_fail "the window facts do not name the pinned baseline"
    [[ $(split_fact "$facts" preflight_sha256) == "$(state_get preflight_sha256)" ]] \
        || split_fail "the window does not describe the pinned preflight"
    if [[ $INSTALLER_SESSION != "$root" ]]; then
        for name in stable.facts preflight.facts spec-compat.facts spec-compat.bin payload.manifest; do
            [[ -f $root/$name && ! -L $root/$name && -f $INSTALLER_SESSION/$name && ! -L $INSTALLER_SESSION/$name ]] \
                && cmp -s "$root/$name" "$INSTALLER_SESSION/$name" \
                || split_fail "the activation window differs from prepared $name"
        done
        expected=$(split_fact "$facts" pbs_sha256)
        [[ $expected =~ ^[0-9a-f]{64}$ && -f $INSTALLER_SESSION/snapshot.json && ! -L $INSTALLER_SESSION/snapshot.json \
            && $(sha256sum "$INSTALLER_SESSION/snapshot.json" | cut -d' ' -f1) == "$expected" ]] \
            || split_fail "the verified PBS record is missing or changed"
    fi
    [[ $(wc -l <"$manifest") == "7" ]] || split_fail "the window manifest does not list 7 baseline files"
    for name in stable.facts preflight.facts spec-compat.facts identity.facts hub-baseline.json worker-baseline.json worker-executions.json; do
        expected=$(awk -v n="$name" '$2 == n {print $1}' "$manifest")
        [[ $expected =~ ^[0-9a-f]{64}$ && -f "${INSTALLER_SESSION}/${name}" && ! -L "${INSTALLER_SESSION}/${name}" ]] \
            || split_fail "the window baseline file ${name} is missing from the manifest"
        [[ $(sha256sum "${INSTALLER_SESSION}/${name}" | cut -d' ' -f1) == "$expected" ]] \
            || split_fail "the window baseline file ${name} changed since the window"
    done
}

# У старой подготовки первое окно лежит прямо в каталоге установщика. Новые
# поколения выбираются только по номеру попытки из атомарной записи started.
split_restore_window() {
    local generation st receipt slog key dir root="$STATE_DIR/installer-$VER"
    [[ -d $root && ! -L $root ]] || split_fail "missing or unsafe installer directory"
    generation=$(state_get window_generation)
    st=$(split_legacy_phase hub-update)
    if [[ -n $generation ]]; then
        [[ $generation =~ ^[1-9][0-9]{0,3}$ ]] || split_fail "invalid window generation"
        INSTALLER_SESSION="$root/window-$generation"
    fi
    [[ -d $INSTALLER_SESSION && ! -L $INSTALLER_SESSION ]] || split_fail "missing or unsafe installer session"
    if [[ -n $st ]]; then
        [[ $(split_phase window) == "done" && $(split_phase activate-prechecks) == "done" ]] \
            || split_finish installer_unknown 1 "hub operation without complete window evidence; nothing is repeated"
        receipt=$(split_require window)
        split_verify_window_files "$receipt" "$(state_get window_sha256)" "$(state_get baseline_sha256)"
        # После возможной отправки допустим лишь штатный разбор сохранённого
        # исхода; даже started с пустым кодом не даёт открыть новое окно.
        if [[ $st == "done" ]]; then
            [[ $(state_get hub_dispatched) == yes && $(state_get hub_exit) == 0 && -n $(state_get hub_record) ]] \
                || split_finish installer_unknown 1 "incomplete successful hub operation; nothing is repeated"
        fi
        [[ $st != ambiguous ]] || split_finish installer_unknown 1 "the saved hub outcome is ambiguous; nothing is repeated"
        [[ $st == refused ]] || return 0
        slog="$STATE_DIR/hub-update-$VER.log"
        [[ -z $generation ]] || slog="$INSTALLER_SESSION/hub-update.log"
        [[ $CONTINUE == 1 && $(state_get phase_hub-update) =~ ^refused\ [0-9T:-]+Z$ \
            && $(state_get hub_dispatched) == no && $(state_get hub_exit) == 2 \
            && $(state_get hub_status) == refused && $(state_get log_hub-update) == "$slog" \
            && -s $slog && -f $slog && ! -L $slog ]] \
            && grep -qx 'hub_record=' "$STATE" && grep -qx 'hub_update_exit=' "$STATE" \
            && awk '/^(dispatched|hub_record|hub_update_exit)=/ {exit 1}' "$slog" \
            || split_finish installer_unknown 1 "no complete proof of refusal before hub dispatch; nothing is repeated"
        if [[ -n $generation ]]; then
            [[ $(sha256sum "$slog" | cut -d' ' -f1) == "$(state_get hub_refusal_sha256)" ]] \
                || split_finish installer_unknown 1 "the hub refusal log changed; nothing is repeated"
        fi
        if [[ -n $(state_get snapshot) ]]; then
            [[ -f $INSTALLER_SESSION/snapshot.json && ! -L $INSTALLER_SESSION/snapshot.json \
                && $(jq -er '.volid' "$INSTALLER_SESSION/snapshot.json") == "$(state_get snapshot)" ]] \
                || split_fail "the saved PBS identity differs from the hub refusal"
        fi
    else
        if grep -Eq '^(phase_hub-update|log_hub-update|hub_(status|exit|dispatched|record|update_exit|refusal_sha256)|split_phase_window|window_generation|window_sha256|baseline_sha256|evidence_window(_sha256)?)=' "$STATE"; then
            split_finish installer_unknown 1 "incomplete activation state; nothing is repeated"
        fi
        for key in window.facts window.manifest worker-executions.json snapshot.json; do
            [[ ! -e $root/$key && ! -L $root/$key ]] || split_fail "unbound activation evidence: $key"
        done
        [[ ! -e $STATE_DIR/hub-update-$VER.log && ! -L $STATE_DIR/hub-update-$VER.log ]] \
            || split_finish installer_unknown 1 "unaccounted original hub attempt; nothing is repeated"
    fi
    if grep -Eq '^((phase|log)_(worker-update|proxy|publish|promote)|worker_(status|exit|dispatched|record|update_exit)|published)=' "$STATE"; then
        split_finish installer_unknown 1 "later phases contradict the pre-dispatch state; nothing is repeated"
    fi
    # Даже возвращённый на место старый state не отменяет более позднюю
    # попытку. Неполное окно без журнала ещё не дошло до отправки.
    for dir in "$root" "$root"/window-*; do
        [[ -e $dir || -L $dir ]] || continue
        [[ -d $dir && ! -L $dir ]] || split_fail "unsafe activation directory"
        for key in hub-update-tool.log worker-update-tool.log; do
            [[ ! -e $dir/$key && ! -L $dir/$key ]] \
                || split_finish installer_unknown 1 "installer tool log contradicts the pre-dispatch state; nothing is repeated"
        done
        if [[ -e $dir/hub-update.log || -L $dir/hub-update.log ]]; then
            key=${dir##*/window-}
            [[ $key =~ ^[1-9][0-9]{0,3}$ && $key -le ${generation:-0} ]] \
                || split_finish installer_unknown 1 "unaccounted hub attempt; nothing is repeated"
        fi
    done
}

split_phase_window() {
    local out hash baseline prior=$INSTALLER_SESSION name root="$STATE_DIR/installer-$VER" receipt_hash managed=no
    local -a previous=()
    case $(split_legacy_phase hub-update) in
        refused) previous=(--previous-window "$prior") ;;
        '') ;;
        *) return 0 ;;
    esac
    INSTALLER_SESSION="$root/window-$ATTEMPT"
    mkdir -m 700 -- "$INSTALLER_SESSION" || split_fail "cannot create a fresh window directory"
    # Копируем только неизменяемые входы stage. Старая квитанция, база,
    # снимок и журнал отказа остаются на месте даже при прерывании.
    cp -- "$STATE" "$INSTALLER_SESSION/previous.state"
    for name in stable.facts preflight.facts spec-compat.facts spec-compat.bin payload.manifest; do
        [[ -f $root/$name && ! -L $root/$name ]] || split_fail "missing or unsafe prepared $name"
        cp -p -- "$root/$name" "$INSTALLER_SESSION/"
    done
    if split_managed_maintenance; then
        managed=yes
        local maint owner mode
        maint="$(split_maintenance_dir)"
        if [[ -e $maint || -L $maint ]]; then
            [[ -d $maint && ! -L $maint ]] || split_fail "the managed maintenance path is not a safe directory"
        else
            mkdir -m 700 -- "$maint" || split_fail "cannot create the managed maintenance directory"
        fi
        owner=$(stat -c %u -- "$maint" 2>/dev/null) || split_fail "cannot read the managed maintenance directory owner"
        mode=$(stat -c %a -- "$maint" 2>/dev/null) || split_fail "cannot read the managed maintenance directory mode"
        [[ $owner == "$(id -u)" && $mode == 700 ]] \
            || split_fail "the managed maintenance directory must be an owner-only 0700 directory"
    fi
    if [[ $managed == no && ( -e $prior/snapshot.json || -L $prior/snapshot.json ) ]]; then
        [[ -f $prior/snapshot.json && ! -L $prior/snapshot.json ]] || split_fail "unsafe PBS snapshot record"
        cp -- "$prior/snapshot.json" "$INSTALLER_SESSION/"
    fi
    out="$INSTALLER_SESSION/window.receipt"
    split_verify_preflight_files
    split_installer window --dist "$DIST_ROOT/$SHA12" --session "$INSTALLER_SESSION" \
        --version "$VER" --sha12 "$SHA12" --origin "$SITE_ORIGIN_EFF" \
        --with-backup "${previous[@]}" \
        --compat-sha256 "$(state_get compat_sha256)" --stable-sha256 "$(state_get stable_sha256)" >"$out" 2>&1 \
        || { tail -30 "$out"; split_fail "installer.sh window refused the live executions, compatibility or staging, see $out"; }
    hash=$(sed -n 's/^window_sha256=//p' "$out" | head -1)
    baseline=$(sed -n 's/^baseline_sha256=//p' "$out" | head -1)
    [[ $hash =~ ^[0-9a-f]{64}$ && $baseline =~ ^[0-9a-f]{64}$ ]] \
        || split_fail "window reported no window_sha256/baseline_sha256"
    [[ $(sed -n 's/^preflight_sha256=//p' "$out" | head -1) == "$(state_get preflight_sha256)" ]] \
        || split_fail "window does not describe the pinned preflight facts"
    split_verify_window_files "$out" "$hash" "$baseline"
    # PBS мог занять минуты: старый отказ и входы проверяем и на выходе.
    INSTALLER_SESSION=$prior split_restore_window
    receipt_hash=$(sha256sum "$out" | cut -d' ' -f1)
    # До phase_start_operation видимо только старое окно. Одним mv публикуем
    # новое и одновременно снимаем разрешение повторить прошлый отказ.
    SPLIT_WINDOW_PINS=(window_generation "$ATTEMPT" window_sha256 "$hash" baseline_sha256 "$baseline"
        snapshot "$(split_fact "$out" snapshot)" hub_refusal_sha256 ""
        evidence_window "$out" evidence_window_sha256 "$receipt_hash"
        split_phase_window "done $(ts)")
}

split_phase_activate_prechecks() {
    # Повторная проверка перед отправкой в hub: тег, реестры, dist и payload
    # сверяются заново на каждом входе, а не по отметке прошлой попытки.
    dist_ok || split_fail "the final dist no longer verifies"
    split_inventory "$DIST_ROOT/$SHA12" "$STATE_DIR/dist-activate.sha256"
    cmp -s "$STATE_DIR/dist-activate.sha256" "$(split_require final_dist_inventory)" \
        || split_fail "the final dist changed since stage"
    split_verify_tag
    split_remote_pinned || split_fail "origin does not show the pinned main, tag object and commit"
    split_verify_registries
    local name id final
    final=$(split_require images_final) || exit 2
    while IFS= read -r name; do
        id=$(jq -r --arg n "$name" '.[$n].id // empty' "$final") || id=""
        [[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || split_fail "the final image $name has no pinned id"
        docker image inspect "$id" >/dev/null 2>&1 \
            || split_fail "the final image $name ($id) is no longer local; a rebuild would get another id"
    done < <(jq -r 'keys[]' "$final")
    split_installer verify --dist "$DIST_ROOT/$SHA12" --version "$VER" --sha12 "$SHA12" \
        --session "$INSTALLER_SESSION" >"$STATE_DIR/verify-payload-$VER.log" 2>&1 \
        || { tail -20 "$STATE_DIR/verify-payload-$VER.log"; split_fail "the pinned payload no longer verifies"; }
    split_phase_set activate-prechecks "done"
}

split_activate() {
    SPLIT_FAIL_STATUS=activate_failed
    SPLIT_FAIL_CODE=1
    if [[ $(phase_status publish) == "done" ]]; then PUBLISHED=yes; fi
    if [[ $(state_get last_status) == "done" ]]; then
        split_require verified >/dev/null
        split_finish "done" 0 "the activation is already complete; no window, update, publication or promotion is repeated"
    fi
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
    split_require compat >/dev/null
    split_require stable >/dev/null
    split_verify_preflight_files
    split_origin
    split_check_checkout
    split_check_publication strict
    PHASES=(activate-prechecks window hub-update worker-update proxy publish promote journal)
    SPLIT_ACTIVATE_EPOCH=$SPLIT_ENTER_EPOCH
    split_restore_window
    CURRENT_PHASE="activate-prechecks"
    split_phase_activate_prechecks
    CURRENT_PHASE=window
    split_phase_window
    # Перед переключением не строится и не проверяется ни один образ: только
    # повторные проверки живого хоста и затем существующие операции установщика.
    CURRENT_PHASE="hub-update"
    phase_hub_update
    CURRENT_PHASE="worker-update"
    phase_worker_update
    CURRENT_PHASE=proxy
    if [[ $(phase_status proxy) == "done" ]]; then
        PROXY_CHECK=pass
        log "phase proxy: already done"
    else
        phase_proxy
    fi
    state_set timing_worker_s "$(split_elapsed "$SPLIT_ACTIVATE_EPOCH")"
    split_check_checkout
    split_check_publication strict
    CURRENT_PHASE=publish
    if [[ $(phase_status publish) == "done" ]]; then
        PUBLISHED=yes
        log "phase publish: already done"
    else
        phase_publish
    fi
    state_set timing_publish_s "$(split_elapsed "$SPLIT_ACTIVATE_EPOCH")"
    CURRENT_PHASE=promote
    if [[ $(phase_status promote) != "done" ]]; then
        phase_promote
    else
        log "phase promote: already done"
    fi
    CURRENT_PHASE=journal
    state_set timing_total_s "$(split_elapsed "$SPLIT_ACTIVATE_EPOCH")"
    split_finish "done" 0 \
        "hub and worker on $VER, check-proxy passed, $TAG published, compose images $VER are latest; measured total $(state_get timing_total_s) s, publication at $(state_get timing_publish_s) s, worker+proxy at $(state_get timing_worker_s) s (a measurement, not a cutoff)"
}

# --- общий вход ---------------------------------------------------------------------

# Начало любой раздельной команды: свой лог, попытка, общая release.lock и проверка
# того, что сохранённое состояние принадлежит тому же режиму и подготовке.
split_enter() {
    local cmd=$1
    SPLIT=1
    SPLIT_CMD=$cmd
    SPLIT_MUTATED=0
    TAG="v$VER"
    STATE="$STATE_DIR/release-$VER.state"
    RESULT="$STATE_DIR/release-$VER.result"
    JOURNAL="$STATE_DIR/pilot-deploy-log.md"
    INSTALLER_SESSION="$STATE_DIR/installer-$VER"
    SPLIT_DIR=$(split_dir)
    STARTED_AT=$(ts)
    SPLIT_STARTED_EPOCH=$SECONDS
    SPLIT_ENTER_EPOCH=$SECONDS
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
        if [[ -n $(split_phase window)$(split_legacy_phase hub-update) ]] && [[ $CONTINUE == 0 ]]; then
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
        split_require_mode
        split_check_checkout
        split_check_dist_root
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
