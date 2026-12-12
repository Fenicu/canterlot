#!/usr/bin/env bash
# scripts/release.sh ship и сигналы: сигнал, ждущий обработки при разборе $(...), на команде с
# перенаправленным выводом, во время боевого прогона, публикации и записи итога.
# Сигнал всегда шлётся изнутри самой команды выпуска, поэтому приходит ровно на ней.
# shellcheck disable=SC2015 # assert pattern: both branches always exit 0
HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEPLOY_DIR="$(cd "${HARNESS_DIR}/.." && pwd)"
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
# cargo стенда cutover — функция; здесь нужен подменённый бинарь из fake-bin.
unset -f cargo

HAPPY_PLAN=("rehearse pass" "execute done")
setup_signal() {
    setup_case "release-sig-$1"
    make_release_repo
    mkdir -p "${FAKE_ROOT}/trapbin"
    export PATH="${FAKE_ROOT}/trapbin:${PATH}"
    cutover_plan "${HAPPY_PLAN[@]}"
}
# Обёртка команды $1: один раз шлёт выпуску сигнал $2, когда в её аргументах есть строка $3.
signal_from() {
    local tool="$1" sig="$2" needle="$3" real
    real="$(type -P "${tool}")"
    : >"${FAKE_ROOT}/state/signal-armed"
    cat >"${FAKE_ROOT}/trapbin/${tool}" <<EOF
#!/usr/bin/env bash
if [[ " \$* " == *"${needle}"* && -e "${FAKE_ROOT}/state/signal-armed" ]]; then
    rm -f "${FAKE_ROOT}/state/signal-armed"
    read -r pid <"${FAKE_ROOT}/state/release.pid"
    kill -${sig} "\${pid}"
fi
exec "${real}" "\$@"
EOF
    chmod +x "${FAKE_ROOT}/trapbin/${tool}"
}
# То же, но сигнал уходит всей группе: Ctrl-C в терминале и kill -TERM -<pgid>. Обёртка
# в той же группе, поэтому глушит сигнал себе, иначе не успеет запустить настоящую команду.
signal_group_from() {
    local tool="$1" sig="$2" needle="$3" real
    real="$(type -P "${tool}")"
    : >"${FAKE_ROOT}/state/signal-armed"
    cat >"${FAKE_ROOT}/trapbin/${tool}" <<EOF
#!/usr/bin/env bash
if [[ " \$* " == *"${needle}"* && -e "${FAKE_ROOT}/state/signal-armed" ]]; then
    rm -f "${FAKE_ROOT}/state/signal-armed"
    read -r pid <"${FAKE_ROOT}/state/release.pid"
    trap '' ${sig}
    kill -${sig} -- "-\${pid}"
fi
exec "${real}" "\$@"
EOF
    chmod +x "${FAKE_ROOT}/trapbin/${tool}"
}
# release.sh в отдельном сеансе: сигнал его группе не должен задеть оболочку набора, а
# записанный pid — быть вожатым группы. setsid --wait возвращает код самого выпуска.
# shellcheck disable=SC2016 # скрипт раскрывает свои позиционные аргументы
run_release_pgid() {
    RREL_RC=0
    (cd "${RREPO}" && exec setsid --wait bash -c '
        printf "%s\n" "$$" >"$1"
        shift
        exec env --default-signal=INT,TERM bash scripts/release.sh "$@"
    ' bash "${FAKE_ROOT}/state/release.pid" "$@") >"${FAKE_ROOT}/release.out" 2>&1 || RREL_RC=$?
}
# release.sh с заранее известным pid. INT возвращается к умолчанию: у фонового набора он
# унаследован заглушённым, а заглушённый на входе сигнал bash не даёт перехватить.
run_release_pid() {
    RREL_RC=0
    (cd "${RREPO}" && printf '%s\n' "${BASHPID}" >"${FAKE_ROOT}/state/release.pid" \
        && exec env --default-signal=INT,TERM bash scripts/release.sh "$@") >"${FAKE_ROOT}/release.out" 2>&1 || RREL_RC=$?
}
assert_fired() {
    [ ! -e "${FAKE_ROOT}/state/signal-armed" ] && case_ok "the signal was sent" || case_fail "the signal was never sent"
}

# --- окно разбора $(...) ------------------------------------------------------
# bash 5.2: сигнал, ждущий обработки при разборе подстановки, выполняет ловушку внутри разбора.
# Здесь первая подстановка команды шлёт сигнал, а вторая разбирается, пока он ждёт.
for SIG in INT TERM; do
    case_begin "SIG${SIG} pending while \$(...) is parsed, before the run starts"
    setup_signal "window-pre-${SIG}"
    # [[ $(git rev-parse --absolute-git-dir) == "$(cd … && pwd)" ]] в предусловиях.
    signal_from git "${SIG}" "rev-parse --absolute-git-dir"
    run_release_pid ship "${RVER}"
    assert_fired
    assert_eq "${RREL_RC}" "1" "exit 1"
    assert_eq "$(rres status)" "interrupted" "result: interrupted"
    assert_contains "${RDIR}/release-${RVER}.result" "release.sh got SIG${SIG} before the run started" "result: the signal named"
    assert_not_contains "${FAKE_ROOT}/release.out" "unexpected EOF" "no parse failure"
    assert_eq "$(grep -cvE '^$' "${FAKE_ROOT}/state/calls.log" || true)" "0" "nothing ran"
    teardown_case
    case_end

    case_begin "SIG${SIG} pending while \$(...) is parsed, after the run started"
    setup_signal "window-run-${SIG}"
    # Строка фазы dist: log "… $(find …) … $(grep …)".
    signal_from find "${SIG}" "-type f"
    run_release_pid ship "${RVER}"
    assert_fired
    assert_eq "${RREL_RC}" "1" "exit 1"
    assert_eq "$(rres status)/$(rres phase)" "interrupted/dist" "result: interrupted in phase dist"
    assert_contains "${RDIR}/release-${RVER}.result" "release.sh got SIG${SIG} in phase dist" "result: the signal named"
    assert_contains "${FAKE_ROOT}/release.out" "release STOP (interrupted)" "STOP line printed"
    assert_contains "${RDIR}/pilot-deploy-log.md" "by scripts/release.sh: interrupted" "journal: interrupted section"
    assert_not_contains "${FAKE_ROOT}/release.out" "unexpected EOF" "no parse failure"
    assert_eq "$(rstate phase_build)/$(rstate phase_dist)" "done/" "state: build done, dist not"
    assert_eq "$(calls_count stage)$(calls_count '--execute')" "00" "nothing after the signal"
    run_release_pid ship "${RVER}" --continue
    assert_eq "${RREL_RC}/$(rres status)" "0/done" "--continue finishes the release"
    teardown_case
    case_end
done

# --- сигнал на команде с перенаправленным выводом -----------------------------
# Обработчик bash выполняет с перенаправлениями прерванной команды: state_set пишет группой
# { …; } >файл, и без возврата исходных потоков итог выпуска уходил в файл состояния.
case_begin "TERM while the output is redirected: the STOP line still reaches the log"
setup_signal silenced
signal_from cat TERM "release-${RVER}.state "
run_release_pid ship "${RVER}"
assert_fired
assert_eq "${RREL_RC}/$(rres status)" "1/interrupted" "interrupted, exit 1"
assert_contains "${FAKE_ROOT}/release.out" "release STOP (interrupted)" "STOP line on the terminal"
assert_contains "${RDIR}/release-${RVER}.log" "release STOP (interrupted)" "STOP line in the progress log"
assert_not_contains "${RDIR}/release-${RVER}.state" "release STOP" "no log lines in the state file"
assert_eq "$(rstate sha)" "$(git -C "${RREPO}" rev-parse HEAD)" "state: the pinned sha is intact"
run_release_pid ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)" "0/done" "--continue finishes the release"
teardown_case
case_end

# --- сигнал всей группе процесса ----------------------------------------------
# tee живёт в группе выпуска: Ctrl-C в терминале или kill -TERM -<pgid> убивал и его,
# и первая же запись обработчика EXIT умирала от SIGPIPE — итог и конец лога терялись.
for SIG in INT TERM; do
    case_begin "SIG${SIG} to the whole process group: tee survives, the outcome and the log tail stay"
    setup_signal "group-${SIG}"
    signal_group_from cat "${SIG}" "release-${RVER}.state "
    run_release_pgid ship "${RVER}"
    assert_fired
    assert_eq "${RREL_RC}" "1" "exit 1"
    assert_eq "$(rres status)/$(rres phase)" "interrupted/tag" "result: interrupted in phase tag"
    assert_contains "${RDIR}/release-${RVER}.result" "release.sh got SIG${SIG} in phase tag" "result: the signal named"
    assert_contains "${FAKE_ROOT}/release.out" "release STOP (interrupted)" "STOP line on the terminal"
    assert_eq "$(tail -n 1 "${RDIR}/release-${RVER}.log" | grep -cF "release STOP (interrupted): release.sh got SIG${SIG} in phase tag")" "1" \
        "the progress log ends with the STOP line"
    assert_not_contains "${RDIR}/release-${RVER}.state" "release STOP" "no log lines in the state file"
    assert_eq "$(rstate sha)" "$(git -C "${RREPO}" rev-parse HEAD)" "state: the pinned sha is intact"
    teardown_case
    case_end
done

# --- сигнал между отказом по токену и его записью -----------------------------
# run_execute уже вернул управление, defer_signals снят, а phase_set execute refused_token
# ещё не записан: сигнал оставлял execute=started, и --continue не повторял прогон.
case_begin "TERM after a rejected token but before its record is recovered by --continue"
setup_signal token-window
cutover_plan "rehearse pass" "execute refused phase=token fail_codes=token_expired" "rehearse pass" "execute done"
# tr ',' ' ' — последний шаг проверки token_rejected_before_writes.
signal_from tr TERM ","
run_release_pid ship "${RVER}"
assert_fired
assert_eq "${RREL_RC}/$(rres status)/$(rstate phase_execute)" "1/interrupted/started" "interrupted after the rejected token, before its record"
run_release_pid ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)/$(rstate phase_execute)" "0/done/done" "--continue recovers the refusal and finishes"
assert_eq "$(calls_count '--rehearse')/$(calls_count '--execute')" "2/2" "fresh rehearsal, then the real run again"
teardown_case
case_end

# --- боевой прогон и публикация: сигнал откладывается -------------------------
case_begin "TERM during the real cutover is deferred until its outcome is recorded"
setup_signal execute
: >"${FAKE_ROOT}/state/signal-on-execute"
run_release_pid ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)" "1/interrupted" "interrupted, exit 1"
assert_contains "${RDIR}/release-${RVER}.result" "release.sh got SIGTERM in phase proxy" "the stop is at the next phase"
assert_eq "$(rstate phase_execute)/$(sed -n 's/^execute_exit=//p' "${RDIR}/release-${RVER}.state")" "done/0" "state: execute done, its exit recorded"
assert_eq "$(rres cutover_status)" "done" "result: the cutover outcome"
assert_eq "$(calls_count check-proxy)$(calls_count publish-release)" "00" "nothing after the cutover"
run_release_pid ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)/$(rres published)" "0/done/yes" "--continue publishes"
assert_eq "$(calls_count '--execute')" "1" "the cutover ran once"
teardown_case
case_end

case_begin "TERM during the publication is deferred until it is recorded"
setup_signal publish
: >"${FAKE_ROOT}/state/signal-on-publish"
run_release_pid ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres published)" "1/interrupted/yes" "interrupted, but published"
assert_eq "$(rstate phase_publish)" "done" "state: publish done"
run_release_pid ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)" "0/done" "--continue finishes the release"
assert_eq "$(calls_count publish-release)" "1" "published once"
teardown_case
case_end

# Отложенный сигнал безопасен только там, где эта оболочка не разбирает $(...): после
# возвращающегося обработчика внутри разбора bash 5.2 падает с «unexpected EOF» на самой
# прерванной команде. Поэтому между defer_signals и exit_on_signals допустимы только внешние
# скрипты, подоболочки (разбор идёт в них) и простые присваивания без подстановок.
case_begin "deferred-signal sections parse no command substitution"
regions="$(sed -e ':a' -e '/\\$/{N;s/\\\n//;ba}' "${REPO_ROOT}/scripts/release.sh" \
    | awk '/^[[:space:]]*defer_signals$/ {on = 1; next} /^[[:space:]]*exit_on_signals$/ {on = 0} on')"
assert_eq "$(grep -cE '^[[:space:]]*defer_signals$' "${REPO_ROOT}/scripts/release.sh" || true)" "3" "three deferred sections: cutover, installer operation and publication"
[ -n "${regions}" ] && case_ok "sections found" || case_fail "sections empty"
# shellcheck disable=SC2016 # ищется буквальный текст
assert_eq "$(grep -cF '$(' <<<"${regions}" || true)" "0" "no \$( in them"
assert_eq "$(grep -vE '^[[:space:]]*(#.*|\(.*\)|scripts/[a-z/-]+\.sh .*|if \(\(.*\)\); then|fi|PUBLISHED=yes)?$' <<<"${regions}" || true)" "" \
    "only external scripts, subshells and plain assignments"
case_end

# Отложенный сигнал уже записан, а прогон падает по другой причине: это ошибка, а не остановка
# по сигналу. Боевой прогон шлёт TERM и подсовывает каталог на место временного файла состояния.
case_begin "a failure after a deferred TERM is reported as an error, not as the signal"
setup_signal deferred-error
: >"${FAKE_ROOT}/state/signal-on-execute"
: >"${FAKE_ROOT}/state/break-state-on-execute"
run_release_pid ship "${RVER}"
assert_eq "$(rres phase)" "execute" "stopped in phase execute"
assert_contains "${RDIR}/release-${RVER}.result" "release.sh stopped unexpectedly" "reason: the failure"
assert_not_contains "${RDIR}/release-${RVER}.result" "release.sh got SIGTERM" "not reported as the signal"
teardown_case
case_end

# --- сигнал во время записи итога ---------------------------------------------
case_begin "TERM while the outcome is being written does not lose it"
setup_signal reporting
# Время в заголовке раздела журнала берётся только при записи итога.
signal_from date TERM "+%d.%m, %H:%M"
run_release_pid ship "${RVER}"
assert_fired
assert_eq "${RREL_RC}/$(rres status)/$(rres published)" "0/done/yes" "the finished release stays done"
assert_contains "${RDIR}/pilot-deploy-log.md" "by scripts/release.sh: done" "journal: the section is written"
assert_contains "${RDIR}/pilot-deploy-log.md" "### Left for the owner" "journal: the section is whole"
assert_eq "$(rstate phase_journal)" "done" "state: journal done"
assert_contains "${FAKE_ROOT}/release.out" "release PASS" "PASS line"
teardown_case
case_end

# --- служба, оставленная боевым прогоном --------------------------------------
# Всё, что запускает выпуск, наследует его дескрипторы. Лишняя копия канала tee в долгоживущем
# внуке (служба, запущенная выкатом) не должна оставить выпуск ждать конца лога навсегда.
case_begin "a daemon left behind by the cutover does not keep the release waiting for its log"
setup_signal daemon
: >"${FAKE_ROOT}/state/daemon-on-execute"
RREL_RC=0
# KILL, а не TERM: на записи итога выпуск сигналы не принимает.
(cd "${RREPO}" && timeout -s KILL 120 bash scripts/release.sh ship "${RVER}") >"${FAKE_ROOT}/release.out" 2>&1 || RREL_RC=$?
assert_eq "${RREL_RC}" "0" "exit 0 (137: the release hung)"
if [ -s "${FAKE_ROOT}/state/daemon.pid" ]; then
    case_ok "the daemon was started"
    kill "$(cat "${FAKE_ROOT}/state/daemon.pid")" 2>/dev/null || true
else
    case_fail "no daemon"
fi
teardown_case
case_end

printf 'release signals harness: %s passed, %s failed (cumulative)\n' "${PASS_COUNT}" "${FAIL_COUNT}"
[ "${FAIL_COUNT}" = "0" ]
