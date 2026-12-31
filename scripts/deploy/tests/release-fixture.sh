# shellcheck shell=bash
# Стенд scripts/release.sh: временный «основной чекаут» (git-репозиторий с origin в
# соседнем голом репозитории), настоящие release.sh, check-version.sh, deploy.conf и
# скрипты compose-установки (build-images, scan-layers, render, release-assets),
# подменённые git tag -s, build-release.sh, stage.sh, cutover.sh, check-proxy.sh,
# publish-release.sh и compose-e2e/run.sh; docker, regctl и gh — из fake-bin.
# Подключается из test-release.sh после lib-harness.sh.
# shellcheck disable=SC2034,SC2015,SC2119,SC2120

RVER=1.1.0
REAL_GIT="$(command -v git)"

# Значения стенда, которые не совпадают с примером (denylist release.sh).
release_site_env() {
    export SITE_ORIGIN=https://hub.canterlot.test WSS_ORIGIN=wss://hub.canterlot.test
    export SITE_CODES="hub.canterlot.test:200" HUB_IP=10.40.0.5
    export CANTERLOT_SITE_ORIGIN=https://hub.canterlot.test CANTERLOT_WSS_ORIGIN=wss://hub.canterlot.test
}

# Файлы версии, как в корне репозитория.
write_version_files() {
    local ver="$1" dir="$2"
    mkdir -p "${dir}/web" "${dir}/docs/api"
    cat >"${dir}/Cargo.toml" <<EOF
[workspace]
members = []

[workspace.package]
version = "${ver}"
edition = "2021"

[workspace.dependencies]
serde = { version = "1.0.0" }
EOF
    printf '# lock\nversion = 4\n' >"${dir}/Cargo.lock"
    cat >"${dir}/web/package.json" <<EOF
{
  "name": "canterlot-web",
  "private": true,
  "version": "${ver}",
  "dependencies": {
    "svelte": { "version": "5.0.0" }
  }
}
EOF
    cat >"${dir}/docs/api/openapi.json" <<EOF
{
  "openapi": "3.1.0",
  "info": {
    "title": "canterlot hub API",
    "version": "${ver}"
  },
  "components": { "schemas": { "Version": { "properties": { "version": { "type": "string" } } } } }
}
EOF
    cat >"${dir}/README.md" <<EOF
# canterlot

![версия](https://img.shields.io/badge/%D0%B2%D0%B5%D1%80%D1%81%D0%B8%D1%8F-${ver}-00f4ee)

Текущая версия — ${ver}. История — CHANGES.rst.
EOF
}
changes_entry() {
    printf '.. _v%s:\n\n%s — 14.11.2026\n-------------------\n\nИсправлено\n~~~~~~~~~~\n\n- запись %s.\n\n' "$1" "$1" "$1"
}

# Подменённые инструменты в scripts/ временного чекаута и git с подменой tag -s.
write_release_fakes() {
    local r="$1"
    mkdir -p "${r}/scripts/deploy" "${FAKE_ROOT}/gitbin"
    cat >"${FAKE_ROOT}/gitbin/git" <<EOF
#!/usr/bin/env bash
# tag -s без ключа подписи: тот же аннотированный тег без подписи.
if [ "\${1:-}" = tag ] && [ "\${2:-}" = -v ]; then
    tag=\${3:-}
    "${REAL_GIT}" rev-parse -q --verify "refs/tags/\${tag}" >/dev/null || exit 1
    echo "gpg: Good signature (fixture)" >&2
    exit 0
fi
args=()
for a in "\$@"; do
    if [ "\$a" = "-s" ] && [ "\${1:-}" = "tag" ]; then a=-a; fi
    args+=("\$a")
done
case "\${1:-}" in tag | push) echo "git \$*" >>"${FAKE_ROOT}/state/calls.log" ;; esac
if [ "\${1:-}" = push ] && [ -e "${FAKE_ROOT}/state/push-fail" ]; then echo "push failed (fixture)" >&2; exit 1; fi
exec "${REAL_GIT}" "\${args[@]}"
EOF
    cat >"${FAKE_ROOT}/fake-bin/cargo" <<EOF
#!/usr/bin/env bash
echo "cargo \$*" >>"${FAKE_ROOT}/state/calls.log"
# Прогрев можно заблокировать (state/warm-block): процесс cargo живёт, пока его не убьют; pid — в state/warm.pid.
if [[ "\$*" == *"--no-run"* && -e "${FAKE_ROOT}/state/warm-block" ]]; then
    echo "\$\$" >"${FAKE_ROOT}/state/warm.pid"
    # Потомок, как rustc у настоящего cargo: отмена обязана убрать и его.
    sleep 600 &
    echo "\$!" >"${FAKE_ROOT}/state/warm.child"
    wait
    exit 1
fi
# Настоящая проверка spec_compat (без --no-run) можно уронить: state/spec-compat-fail.
if [[ "\$*" == *"spec_compat"* && "\$*" != *"--no-run"* && -e "${FAKE_ROOT}/state/spec-compat-fail" ]]; then echo "spec_compat FAILED (fixture)" >&2; exit 1; fi
# Прогрев сборки spec_compat (cargo test … --no-run) можно уронить: выпуск идёт дальше.
if [[ "\$*" == *"--no-run"* && -e "${FAKE_ROOT}/state/warm-fail" ]]; then exit 1; fi
# Как настоящий cargo update -w: версия членов workspace в Cargo.lock меняется.
# Только во временном чекауте стенда: остальные вызовы (spec_compat cutover) — запись в лог.
if [ "\$*" = "update -w --offline" ] && [ "\${PWD}" = "${FAKE_ROOT}/repo" ]; then
    printf '# workspace %s\n' "\$(sed -n 's/^version = "\\(.*\\)"/\\1/p' Cargo.toml | head -1)" >>Cargo.lock
fi
EOF
    cat >"${r}/scripts/build-release.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
echo "build-release $*" >>"${FAKE_ROOT}/state/calls.log"
if [ "${1:-}" = --candidate ]; then
    sha="$(git rev-parse HEAD)"
    ver="$(sed -n 's/^version = "\([0-9.]*\)"/\1/p' Cargo.toml | head -1)"
else
    [ "${2:-}" = --local ] || exit 2
    sha="$(git rev-parse "$1^{commit}")"
    ver="${1#v}"
fi
# Заблокированный прогрев: сборка ждёт, пока cargo прогрева действительно запустится.
if [ -e "${FAKE_ROOT}/state/warm-block" ]; then
    for _ in $(seq 1 100); do [ -f "${FAKE_ROOT}/state/warm.pid" ] && break; sleep 0.1; done
fi
if [ -e "${FAKE_ROOT}/state/build-fail" ]; then echo "build failed (fixture)"; exit 1; fi
d="${CANTERLOT_DIST_ROOT}/${sha:0:12}"
mkdir -p "${d}/hub/bin" "${d}/worker/bin" "${d}/ctl/bin" "${d}/web/_app/immutable" "${d}/publish"
for bin in hub/bin/canterlot-hub hub/bin/canterlot-speech worker/bin/canterlot-worker ctl/bin/canterlot; do
    printf '#!/bin/sh\necho "%s %s"\n' "${bin##*/}" "${ver}" >"${d}/${bin}"
    chmod 0755 "${d}/${bin}"
done
printf '<!doctype html>\n' >"${d}/web/200.html"
printf '{"version":"%s"}\n' "${sha:0:12}" >"${d}/web/_app/version.json"
printf '// %s\n' "${sha:0:12}" >"${d}/web/_app/immutable/app.js"
# Настоящие маленькие архивы выпуска: проверки установщика читают их содержимое, а
# утилита воркера распаковывает из архива утилиты целевой CLI.
work="$(mktemp -d "${FAKE_ROOT}/tmp/archives.XXXXXX")"
mkdir -p "${work}/hub" "${work}/worker" "${work}/ctl" "${work}/web/_app/immutable"
# Имена как у настоящего in-container.sh: архивы пакуют содержимое bin без каталога bin.
cp "${FAKE_WORKER_BIN:?fake worker binary}" "${work}/hub/canterlot-hub"
printf '#!/bin/sh\necho "canterlot-speech %s"\n' "${ver}" >"${work}/hub/canterlot-speech"
printf '#!/bin/sh\necho "canterlot-worker %s"\n' "${ver}" >"${work}/worker/canterlot-worker"
# Настоящий маленький бинарь стенда: status/capabilities читает из состояния.
cp "${FAKE_WORKER_BIN:?fake worker binary}" "${work}/worker/canterlot-worker"
cat >"${work}/ctl/canterlot" <<SH
#!/bin/sh
CANTERLOT_FAKE_ROLE=worker exec "${FAKE_ROOT}/fake-bin/canterlot" "\$@"
SH
printf '<!doctype html>\n' >"${work}/web/200.html"
printf '{"version":"%s"}\n' "${sha:0:12}" >"${work}/web/_app/version.json"
printf '// %s\n' "${sha:0:12}" >"${work}/web/_app/immutable/app.js"
chmod 0755 "${work}/hub/"* "${work}/worker/"* "${work}/ctl/canterlot"
tar -czf "${d}/publish/canterlot-hub-${ver}-x86_64-linux-gnu.tar.gz" -C "${work}/hub" canterlot-hub canterlot-speech
tar -czf "${d}/publish/canterlot-worker-${ver}-x86_64-linux-gnu.tar.gz" -C "${work}/worker" canterlot-worker
tar -czf "${d}/publish/canterlot-${ver}-x86_64-linux.tar.gz" -C "${work}/ctl" canterlot
tar -czf "${d}/publish/canterlot-web-${ver}.tar.gz" -C "${work}/web" 200.html _app
rm -rf "${work}"
printf "default-src 'self'; connect-src wss://chat.example.com\n" >"${d}/publish/canterlot-csp-${ver}.txt"
printf '#!/bin/sh\necho install %s\n' "${ver}" >"${d}/publish/install.sh"
(cd "${d}/publish" && sha256sum -- *.tar.gz *.txt install.sh >SHA256SUMS)
printf 'sha=%s\nmigrations_last=0041_x.sql\nsource=%s\n' "${sha:0:12}" "${sha}" >"${d}/RELEASE"
printf 'format=1\ncapabilities=exec_v1 claude_histories_v1\nharnesses=claude_code codex opencode\n' >"${d}/EXPECT"
# Без find: на его вызове test-release-signals шлёт сигнал фазе dist.
(cd "${d}" && sha256sum ./EXPECT ./RELEASE ./ctl/bin/* ./hub/bin/* ./publish/* ./web/200.html ./web/_app/version.json ./web/_app/immutable/* ./worker/bin/* >SHA256SUMS)
echo "built ${d}"
EOF
    cat >"${r}/scripts/deploy/stage.sh" <<'EOF'
#!/usr/bin/env bash
echo "stage $*" >>"${FAKE_ROOT}/state/calls.log"
echo "[00:00:00] staged $1 everywhere; current/build untouched"
EOF
    # Контракт #41: без --positive принимается только origin; --installer сам по себе — usage 2.
    cat >"${r}/scripts/check-proxy.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
origin=""; positive=0; installer=0
while (($#)); do
    case "$1" in
        --positive) positive=1; shift ;;
        --installer) installer=1; shift ;;
        *) [ -z "${origin}" ] || exit 2; origin="$1"; shift ;;
    esac
done
[ -n "${origin}" ] || exit 2
if [ "${installer}" = "1" ] && [ "${positive}" != "1" ]; then
    echo "check-proxy: --installer is only valid with --positive" >&2
    exit 2
fi
echo "check-proxy ${origin}$([ "${positive}" = 1 ] && echo ' --positive')$([ "${installer}" = 1 ] && echo ' --installer')" >>"${FAKE_ROOT}/state/calls.log"
if [ -e "${FAKE_ROOT}/state/proxy-fail" ]; then echo "check-proxy: FAIL: fixture"; exit 1; fi
echo "check-proxy: PASS"
EOF
    cat >"${r}/scripts/publish-release.sh" <<'EOF'
#!/usr/bin/env bash
echo "publish-release $*" >>"${FAKE_ROOT}/state/calls.log"
if [ -e "${FAKE_ROOT}/state/signal-on-publish" ]; then rm -f "${FAKE_ROOT}/state/signal-on-publish"; kill -TERM "${PPID}"; fi
if [ -e "${FAKE_ROOT}/state/publish-fail" ]; then echo "GitHub upload failed (fixture)"; exit 1; fi
echo "published $1"
EOF
    # fastpath.sh: решение берётся из state/fastpath-out (по умолчанию — полный путь, как раньше);
    # state/fastpath-fail — скрипт падает; state/fastpath-garbage — печатает не то.
    cat >"${r}/scripts/deploy/fastpath.sh" <<'EOF'
#!/usr/bin/env bash
echo "fastpath $*" >>"${FAKE_ROOT}/state/calls.log"
if [ -e "${FAKE_ROOT}/state/fastpath-fail" ]; then echo "fastpath: cannot read the live release (fixture)" >&2; exit 1; fi
if [ -e "${FAKE_ROOT}/state/fastpath-garbage" ]; then echo "hello"; exit 0; fi
if [ -f "${FAKE_ROOT}/state/fastpath-out" ]; then cat "${FAKE_ROOT}/state/fastpath-out"; exit 0; fi
printf 'path=full\nrehearsal=run\nvzdump=run\nreasons=fixture default\nvzdump_reason=\n'
EOF
    # cutover.sh по сценарию: строка state/cutover-plan на вызов, «режим статус [ключ=значение…]».
    # Особые статусы: none — нет файла результата; truncated — обрезанный файл.
    cat >"${r}/scripts/deploy/cutover.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "cutover $*" >>"${FAKE_ROOT}/state/calls.log"
mode=""; result=""; sha=""
while (($#)); do
    case "$1" in
        --rehearse) mode=rehearse; shift ;;
        --fast | --skip-ct-backup) shift ;;
        --execute) mode=execute; sha="$2"; shift 2 ;;
        --result | --confirm | --source | --dist) [ "$1" != --result ] || result="$2"; shift 2 ;;
        *) sha="$1"; shift ;;
    esac
done
n="$(cat "${FAKE_ROOT}/state/cutover-n" 2>/dev/null || echo 0)"; n=$((n + 1)); echo "${n}" >"${FAKE_ROOT}/state/cutover-n"
line="$(sed -n "${n}p" "${FAKE_ROOT}/state/cutover-plan")"
[ -n "${line}" ] || { echo "fixture: no cutover-plan line ${n}"; exit 99; }
read -r want status rest <<<"${line}"
[ "${want}" = "${mode}" ] || { echo "fixture: expected ${want}, got ${mode}"; exit 98; }
# state/signal-on-<режим> — этот прогон шлёт release.sh TERM, пока тот ждёт его.
if [ -e "${FAKE_ROOT}/state/signal-on-${mode}" ]; then rm -f "${FAKE_ROOT}/state/signal-on-${mode}"; kill -TERM "${PPID}"; fi
# state/break-state-on-execute — следующая запись состояния release.sh провалится.
if [ "${mode}" = execute ] && [ -e "${FAKE_ROOT}/state/break-state-on-execute" ]; then mkdir "${result%/*}/release-1.1.0.state.tmp.${PPID}"; fi
# state/daemon-on-execute — боевой прогон оставляет за собой долгоживущий процесс.
if [ "${mode}" = execute ] && [ -e "${FAKE_ROOT}/state/daemon-on-execute" ]; then
    setsid tail -f /dev/null </dev/null >/dev/null 2>&1 &
    echo "$!" >"${FAKE_ROOT}/state/daemon.pid"
fi
# Сколько временных входов в реестр лежит на диске, пока идёт прогон.
ls -A "${CANTERLOT_RELEASE_SECRET_DIR:?}" | wc -l >>"${FAKE_ROOT}/state/logins-at-cutover"
echo "fake cutover ${mode} -> ${status}"
[ "${status}" != none ] || exit 1
declare -A kv=([format]=1 [mode]="${mode}" [status]="${status}" [exit_code]=1 [signal]="" [release]="${sha}"
    [plan]=0123456789ab [token]="" [token_valid_until]="" [phase]=end [vzdump_done]=no [vzdump_skipped]=no [worker_stopped]=no
    [dump_verified]=no [hub_flipped]=no [worker_live]=no [recovery]="" [hard_failures]=0 [soft_failures]=0
    [soft_by_kind]="" [fail_codes]="" [speech_soft_failures]=0 [speech_summary]="speech ok" [web_release]=""
    [worker_downtime_s]="" [hub_interruption_s]="" [worker_stop_at]="" [vzdump_notes]="" [vzdump_archive]=""
    [dump]="" [stop_block]="" [log]="$(readlink /proc/$$/fd/1)")
case "${status}" in
    pass) kv[exit_code]=0; kv[token]="$(date -u +%s)-0123456789ab-${n}abcdef0"; kv[token_valid_until]=2099-01-01T00:00:00Z ;;
    done) kv[exit_code]=0; kv[vzdump_done]=yes; kv[worker_stopped]=yes; kv[dump_verified]=yes; kv[hub_flipped]=yes
          kv[worker_live]=yes; kv[worker_downtime_s]=24; kv[hub_interruption_s]=3; kv[dump]=/var/backups/canterlot/x.dump
          kv[vzdump_archive]=ct/130/2026-11-14T10:00:00Z; kv[vzdump_notes]=pre-x ;;
    stop_and_report) kv[hub_flipped]=yes; kv[stop_block]="${result%.result}.stop.txt"
          printf '=== STOP-AND-REPORT (fixture) ===\n' >"${kv[stop_block]}" ;;
esac
for pair in ${rest}; do kv[${pair%%=*}]="${pair#*=}"; done
keys="format mode status exit_code signal release plan token token_valid_until started_at finished_at phase vzdump_done vzdump_skipped worker_stopped dump_verified hub_flipped worker_live recovery hard_failures soft_failures soft_by_kind fail_codes speech_soft_failures speech_summary web_release worker_downtime_s hub_interruption_s worker_stop_at vzdump_notes vzdump_archive dump stop_block log"
{
    for k in ${keys}; do
        [ "${status}" != truncated ] || [ "${k}" != log ] || break
        printf '%s=%s\n' "${k}" "${kv[${k}]:-}"
    done
} >"${result}"
if [ "${status}" = pass ] || [ "${status}" = done ]; then
    printf '=== owner checklist: authenticated checks (the toolkit does not do these) ===\n  [ ] fixture item\n  [ ] paste the result of each line into the deploy log section\n'
fi
# proc_exit=N — код выхода процесса, отличный от exit_code в файле результата.
exit "${kv[proc_exit]:-${kv[exit_code]}}"
EOF
    # Проверка compose-установки (e2e) — тяжёлый стенд на настоящем docker: здесь подмена с
    # тем же интерфейсом. state/compose-check-fail — не прошедший кейс.
    mkdir -p "${r}/scripts/compose-e2e"
    cat >"${r}/scripts/compose-e2e/run.sh" <<'EOF'
#!/usr/bin/env bash
echo "compose-e2e $*" >>"${FAKE_ROOT}/state/calls.log"
[ "${1:-}" = --images ] && [ "${3:-}" = --report ] || exit 2
cp "$2" "${FAKE_ROOT}/state/compose-e2e-images.json" || exit 2
echo "model-repo=${CANTERLOT_E2E_SPEECH_MODEL_REPO:-}" >"${FAKE_ROOT}/state/compose-e2e-env"
args=("$@")
for ((i = 0; i < ${#args[@]}; i++)); do
    [ "${args[i]}" != --previous-images ] || cp "${args[i + 1]}" "${FAKE_ROOT}/state/compose-e2e-previous.json" || exit 2
done
echo '{"cases":[]}' >"$4"
if [ -e "${FAKE_ROOT}/state/compose-check-fail" ]; then echo "case fresh_bootstrap failed (fixture)"; exit 1; fi
echo "all cases passed"
EOF
    # Программы сквозной проверки compose, которых может не быть там, где идут тесты.
    printf '#!/bin/sh\nexit 0\n' >"${FAKE_ROOT}/fake-bin/node"
    printf '#!/bin/sh\nexit 0\n' >"${FAKE_ROOT}/fake-bin/espeak-ng"
    # Аренда тяжёлых задач: настоящий canterlot-worker здесь недопустим — прогон тестов сам
    # идёт под арендой, и ожидание gate изнутри неё не кончилось бы.
    cat >"${FAKE_ROOT}/fake-bin/canterlot-worker" <<'EOF'
#!/usr/bin/env bash
[ "${1:-} ${2:-}" != "lease --help" ] || exit 0
[ "${1:-} ${2:-}" = "lease run" ] || { echo "fake canterlot-worker: $*" >&2; exit 99; }
echo "canterlot-worker $*" >>"${FAKE_ROOT}/state/calls.log"
while [ "$1" != -- ]; do shift; done
shift
CANTERLOT_LEASE_HELD=fixture exec "$@"
EOF
    chmod +x "${FAKE_ROOT}/fake-bin/node" "${FAKE_ROOT}/fake-bin/espeak-ng" "${FAKE_ROOT}/fake-bin/canterlot-worker"
    chmod +x "${FAKE_ROOT}/gitbin/git" "${FAKE_ROOT}/fake-bin/cargo" "${r}"/scripts/*.sh "${r}"/scripts/deploy/*.sh \
        "${r}/scripts/compose-e2e/run.sh"
}

# Решение fastpath.sh стенда: route_is fast|rehearsed|full "причины".
route_is() {
    case "$1" in
        fast) printf 'path=fast\nrehearsal=skip\nvzdump=skip\nreasons=%s\nvzdump_reason=no migration (fixture)\n' "$2" ;;
        rehearsed) printf 'path=rehearsed\nrehearsal=run\nvzdump=skip\nreasons=%s\nvzdump_reason=no migration (fixture)\n' "$2" ;;
        *) printf 'path=full\nrehearsal=run\nvzdump=run\nreasons=%s\nvzdump_reason=\n' "$2" ;;
    esac >"${FAKE_ROOT}/state/fastpath-out"
}

# Новый «основной чекаут» в FAKE_ROOT/repo на версии RVER, origin запушен,
# аттестация гейта для HEAD, значения стенда не из примера. Для setup_case
# или поверх setup_cutover (тогда setup_case уже сделан).
make_release_repo() {
    RREPO="${FAKE_ROOT}/repo"
    export GIT_CONFIG_GLOBAL="${FAKE_ROOT}/gitconfig" GIT_CONFIG_NOSYSTEM=1
    "${REAL_GIT}" config --file "${GIT_CONFIG_GLOBAL}" user.name Fixture
    "${REAL_GIT}" config --file "${GIT_CONFIG_GLOBAL}" user.email fixture@canterlot.invalid
    "${REAL_GIT}" config --file "${GIT_CONFIG_GLOBAL}" init.defaultBranch main
    mkdir -p "${RREPO}/scripts/deploy"
    write_version_files 1.0.0 "${RREPO}"
    { printf 'История изменений\n=================\n\n'; changes_entry 1.0.0; } >"${RREPO}/CHANGES.rst"
    printf '.superpowers/\n' >"${RREPO}/.gitignore"
    mkdir -p "${RREPO}/scripts/gate"
    cp "${REPO_ROOT}/scripts/gate/scroll-cases.txt" "${RREPO}/scripts/gate/"
    cp "${REPO_ROOT}/scripts/release.sh" "${REPO_ROOT}/scripts/check-version.sh" "${RREPO}/scripts/"
    cp "${REPO_ROOT}/scripts/deploy/deploy.conf" "${REPO_ROOT}/scripts/deploy/traps.sh" \
        "${REPO_ROOT}/scripts/deploy/lib.sh" "${REPO_ROOT}/scripts/deploy/release-split.sh" "${RREPO}/scripts/deploy/"
    # Драйвер установщика — настоящий: подменены только транспорт и утилита на хосте.
    cp "${REPO_ROOT}/scripts/deploy/installer.sh" "${REPO_ROOT}/scripts/deploy/installer-maintenance.py" "${REPO_ROOT}/scripts/deploy/installer-evidence.py" \
        "${REPO_ROOT}/scripts/deploy/installer-payload.py" "${REPO_ROOT}/scripts/deploy/expectations.py" \
        "${RREPO}/scripts/deploy/"
    chmod +x "${RREPO}/scripts/deploy/installer-evidence.py" "${RREPO}/scripts/deploy/installer-payload.py"
    # Настоящие скрипты и шаблоны compose-установки: фазы images…promote гоняют их.
    mkdir -p "${RREPO}/scripts/compose" "${RREPO}/docker"
    cp "${REPO_ROOT}"/scripts/compose/*.sh "${REPO_ROOT}/scripts/compose/scan-layers.py" "${RREPO}/scripts/compose/"
    cp -r "${REPO_ROOT}/docker/compose" "${RREPO}/docker/"
    cp -r "${REPO_ROOT}/cli" "${RREPO}/"
    cp "${REPO_ROOT}/scripts/lease.sh" "${RREPO}/scripts/"
    export CANTERLOT_WORKER_BIN="${FAKE_ROOT}/fake-bin/canterlot-worker"
    unset CANTERLOT_LEASE_HELD CANTERLOT_NO_LEASE CANTERLOT_LEASE_DRY CANTERLOT_E2E_SPEECH_MODEL_REPO
    # Временный вход в реестр — под FAKE_ROOT, а не в каталоге пользователя.
    export CANTERLOT_RELEASE_SECRET_DIR="${FAKE_ROOT}/secrets"
    mkdir -p "${CANTERLOT_RELEASE_SECRET_DIR}"
    # Токен Forgejo — только заглушка: без этой переменной выпуск взял бы настоящий файл
    # пользователя.
    export FORGEJO_TOKEN_FILE="${FAKE_ROOT}/forgejo-token"
    unset CANTERLOT_FORGEJO_USER
    echo fixture-forgejo-token >"${FORGEJO_TOKEN_FILE}"
    write_release_fakes "${RREPO}"
    export PATH="${FAKE_ROOT}/gitbin:${PATH}"
    (
        cd "${RREPO}" || exit 1
        git init -q
        git add -A
        git commit -q -m "Начало"
        git init -q --bare "${FAKE_ROOT}/origin.git"
        git remote add origin "${FAKE_ROOT}/origin.git"
        git push -q origin main
    )
    release_bump_commit "${RVER}"
    attest_head
    release_site_env
    export CANTERLOT_SITE_ENV="${FAKE_ROOT}/no-site.env"
    export RELEASE_RETRY_DELAY=0 RELEASE_MIN_FREE_MB=1
    unset CANTERLOT_RELEASE_DIR CANTERLOT_GATE_DIR CANTERLOT_DIST_ROOT
    RDIR="${RREPO}/.superpowers/deploy"
    : >"${FAKE_ROOT}/state/calls.log"
}
# Коммит бампа без release.sh (для ship): версия и запись CHANGES.
release_bump_commit() {
    (
        cd "${RREPO}" || exit 1
        write_version_files "$1" .
        { printf 'История изменений\n=================\n\n'; changes_entry "$1"; changes_entry 1.0.0; } >CHANGES.rst
        git add -A
        git commit -q -m "Выпустить версию $1"
    )
}
attest_head() {
    local sha="${1:-$(git -C "${RREPO}" rev-parse HEAD)}" content_sha="${2:-}"
    mkdir -p "${RREPO}/.superpowers/gate"
    printf 'sha=%s\nnpm_ci_exit=0\ncheck_exit=0\nstress_exit=%s\ndeploy_exit=%s\nrelease_build_exit=%s\nweb_exit=%s\nscroll_passed=%s\nsummary=fixture\n' \
        "${content_sha:-${sha}}" "${ATTEST_STRESS_EXIT:-0}" "${ATTEST_DEPLOY_EXIT:-0}" "${ATTEST_RELEASE_BUILD_EXIT:-0}" "${ATTEST_WEB_EXIT:-0}" \
        "$(paste -sd, "${RREPO}/scripts/gate/scroll-cases.txt")" \
        >"${RREPO}/.superpowers/gate/${sha}.ok"
}
cutover_plan() { printf '%s\n' "$@" >"${FAKE_ROOT}/state/cutover-plan"; rm -f "${FAKE_ROOT}/state/cutover-n"; }

run_release() {
    RREL_RC=0
    (cd "${RREPO}" && bash scripts/release.sh "$@") >"${FAKE_ROOT}/release.out" 2>&1 || RREL_RC=$?
}
rres() { sed -n "s/^$1=//p" "${RDIR}/release-${RVER}.result" 2>/dev/null | head -1; }
rstate() { sed -n "s/^$1=//p" "${RDIR}/release-${RVER}.state" 2>/dev/null | head -1 | awk '{print $1}'; }
calls_count() { grep -c -- "$1" "${FAKE_ROOT}/state/calls.log" || true; }
origin_tag() { "${REAL_GIT}" --git-dir="${FAKE_ROOT}/origin.git" rev-parse -q --verify "refs/tags/v${RVER}^{commit}" 2>/dev/null || true; }
