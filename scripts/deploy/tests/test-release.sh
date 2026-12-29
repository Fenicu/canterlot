#!/usr/bin/env bash
# scripts/release.sh: prepare (бамп во всех местах, запись CHANGES), предусловия ship,
# фазы, публикация только при done и нуле мягких ошибок, повтор репетиции только на
# переходных кодах, боевой прогон не повторяется, кроме доказанного отказа на воротах
# чтения, --continue, журнал и итог
# на каждом пути. Большинство кейсов — с cutover.sh по сценарию; два — через
# настоящий cutover.sh на стенде cutover-fixture.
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

setup_release() { setup_case "release-$1"; make_release_repo; }
HAPPY_PLAN=("rehearse pass" "execute done")

# ---------------------------------------------------------------- prepare
case_begin "prepare bumps every version spot and commits with the CHANGES entry"
setup_release prepare
( cd "${RREPO}" && { printf 'История изменений\n=================\n\n'; changes_entry 1.2.0; changes_entry 1.1.0; changes_entry 1.0.0; } >CHANGES.rst )
ORIGIN_BEFORE="$("${REAL_GIT}" --git-dir="${FAKE_ROOT}/origin.git" rev-parse main)"
run_release prepare 1.2.0
assert_eq "${RREL_RC}" "0" "prepare exit 0"
grep -q '^version = "1.2.0"' "${RREPO}/Cargo.toml" && case_ok "Cargo.toml workspace version" || case_fail "Cargo.toml not bumped"
grep -q 'serde = { version = "1.0.0" }' "${RREPO}/Cargo.toml" && case_ok "dependency versions untouched" || case_fail "dependency version changed"
assert_eq "$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "${RREPO}/web/package.json")" "1.2.0" "web/package.json version"
grep -q '"svelte": { "version": "5.0.0" }' "${RREPO}/web/package.json" && case_ok "nested package versions untouched" || case_fail "nested version changed"
assert_eq "$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["info"]["version"])' "${RREPO}/docs/api/openapi.json")" "1.2.0" "openapi info.version"
grep -q 'D0%B8%D1%8F-1.2.0-00f4ee' "${RREPO}/README.md" && case_ok "README badge" || case_fail "README badge not bumped"
grep -q 'Текущая версия — 1.2.0\.' "${RREPO}/README.md" && case_ok "README «Текущая версия»" || case_fail "README line not bumped"
assert_contains "${FAKE_ROOT}/state/calls.log" "cargo update -w --offline" "cargo update -w --offline ran"
assert_eq "$(git -C "${RREPO}" log -1 --format=%s)" "Выпустить версию 1.2.0" "commit subject"
assert_eq "$(git -C "${RREPO}" log -1 --format=%B | grep -c 'Co-Authored' || true)" "0" "no trailers"
assert_eq "$(git -C "${RREPO}" show --name-only --format= HEAD | LC_ALL=C sort | paste -sd' ')" "CHANGES.rst Cargo.lock Cargo.toml README.md docs/api/openapi.json web/package.json" "commit contains every spot and CHANGES.rst"
assert_eq "$(git -C "${RREPO}" status --porcelain)" "" "tree clean after prepare"
assert_eq "$("${REAL_GIT}" --git-dir="${FAKE_ROOT}/origin.git" rev-parse main)" "${ORIGIN_BEFORE}" "nothing pushed"
assert_eq "$(calls_count 'git push')$(calls_count 'git tag')" "00" "no tag, no push"
teardown_case
case_end

case_begin "prepare refuses without the CHANGES entry"
setup_release prepare-nochanges
HEAD_BEFORE="$(git -C "${RREPO}" rev-parse HEAD)"
run_release prepare 1.2.0
assert_eq "${RREL_RC}" "2" "exit 2"
assert_contains "${FAKE_ROOT}/release.out" "CHANGES.rst has no entry for 1.2.0" "reason printed"
assert_eq "$(git -C "${RREPO}" rev-parse HEAD)" "${HEAD_BEFORE}" "no commit"
assert_eq "$(git -C "${RREPO}" status --porcelain)" "" "nothing bumped"
teardown_case
case_end

case_begin "prepare refuses a dirty tree besides CHANGES.rst"
setup_release prepare-dirty
( cd "${RREPO}" && { printf 'История изменений\n=================\n\n'; changes_entry 1.2.0; changes_entry 1.1.0; } >CHANGES.rst && printf 'x\n' >>README.md && : >stray.txt )
run_release prepare 1.2.0
assert_eq "${RREL_RC}" "2" "exit 2"
assert_contains "${FAKE_ROOT}/release.out" "M README.md" "the modified file named"
assert_contains "${FAKE_ROOT}/release.out" "?? stray.txt" "the untracked file named"
assert_not_contains "${FAKE_ROOT}/release.out" "M CHANGES.rst" "CHANGES.rst itself is allowed"
grep -q '^version = "1.1.0"' "${RREPO}/Cargo.toml" && case_ok "nothing bumped" || case_fail "bumped despite the refusal"
teardown_case
case_end

# ---------------------------------------------------------------- предусловия
# Попытка N записана своим файлом итога, release-X.Y.Z.result указывает на неё.
assert_attempt() {
    local a="${RDIR}/release-${RVER}.attempt-$1.result"
    assert_eq "$(sed -n 's/^status=//p' "${a}" 2>/dev/null)/$(sed -n 's/^attempt=//p' "${a}" 2>/dev/null)" "$2/$1" "attempt $1: own result file, status $2"
    assert_eq "$(readlink "${RDIR}/release-${RVER}.result")" "release-${RVER}.attempt-$1.result" "the latest result points to attempt $1"
}
# Отказ до старта: код 2, итог refused, ни состояния, ни тега, ни вызовов.
assert_refused() {
    assert_eq "${RREL_RC}" "2" "exit 2"
    assert_contains "${FAKE_ROOT}/release.out" "$1" "reason: $1"
    assert_eq "$(rres status)" "refused" "result file: refused"
    [ ! -e "${RDIR}/release-${RVER}.state" ] && case_ok "no state written" || case_fail "state written"
    assert_eq "$(grep -cvE '^$' "${FAKE_ROOT}/state/calls.log" || true)" "0" "no tag, push, build or cutover"
    # Кейс может отказать несколько раз подряд: номер попытки растёт с каждым запуском.
    local n
    n="$(find "${RDIR}" -maxdepth 1 -name "release-${RVER}.attempt-*.result" -printf '%f\n' | sed -n 's/.*\.attempt-\([0-9]*\)\.result$/\1/p' | sort -n | tail -1)"
    assert_attempt "${n:-none}" refused
    assert_contains "${RDIR}/pilot-deploy-log.md" "release.sh ship ${RVER} attempt ${n}: refused (exit 2)" "journal: the refusal recorded briefly"
    assert_not_contains "${RDIR}/pilot-deploy-log.md" "## Update to" "journal: no release section"
}
# Отказ предусловий, которые уже успели что-то спросить (gh): код 2, итог refused,
# состояния нет, ни тега, ни отправки, ни сборки.
assert_refused_after_checks() {
    assert_eq "${RREL_RC}" "2" "exit 2"
    assert_eq "$(rres status)" "refused" "result file: refused"
    [ ! -e "${RDIR}/release-${RVER}.state" ] && case_ok "no state written" || case_fail "state written"
    assert_eq "$(git -C "${RREPO}" tag -l)" "" "no local tag"
    assert_eq "$(origin_tag)" "" "no tag pushed"
    assert_eq "$(calls_count 'git tag')$(calls_count 'git push')$(calls_count 'build-release')" "000" "no tag, push or build"
    assert_contains "${RDIR}/pilot-deploy-log.md" "refused (exit 2)" "journal: the refusal recorded briefly"
    assert_not_contains "${RDIR}/pilot-deploy-log.md" "## Update to" "journal: no release section"
}

case_begin "ship refuses a dirty tree"
setup_release dirty
printf 'x\n' >>"${RREPO}/README.md"
run_release ship "${RVER}"
assert_refused "the tree is dirty"
teardown_case
case_end

case_begin "ship refuses a branch other than main"
setup_release branch
git -C "${RREPO}" checkout -q -b feature
run_release ship "${RVER}"
assert_refused "not on main"
teardown_case
case_end

case_begin "ship refuses a linked worktree"
setup_release worktree
git -C "${RREPO}" worktree add -q "${FAKE_ROOT}/wt" -b wt-branch
cp -r "${RREPO}/.superpowers" "${FAKE_ROOT}/wt/"
RREL_RC=0
(cd "${FAKE_ROOT}/wt" && bash scripts/release.sh ship "${RVER}") >"${FAKE_ROOT}/release.out" 2>&1 || RREL_RC=$?
assert_eq "${RREL_RC}" "2" "exit 2"
assert_contains "${FAKE_ROOT}/release.out" "not from a linked worktree" "worktree refused"
teardown_case
case_end

case_begin "ship refuses a HEAD with another version"
setup_release version
run_release ship 1.2.0
assert_eq "${RREL_RC}" "2" "exit 2"
assert_contains "${FAKE_ROOT}/release.out" "HEAD is version 1.1.0, not 1.2.0" "version mismatch named"
assert_eq "$(sed -n 's/^status=//p' "${RDIR}/release-1.2.0.result")" "refused" "result file: refused"
teardown_case
case_end

case_begin "ship refuses without a gate attestation for HEAD"
setup_release noattest
OLD_SHA="$(git -C "${RREPO}" rev-parse HEAD~1)"
mv "${RREPO}/.superpowers/gate/$(git -C "${RREPO}" rev-parse HEAD).ok" "${RREPO}/.superpowers/gate/${OLD_SHA}.ok"
attest_head "${OLD_SHA}"
run_release ship "${RVER}"
assert_refused "no gate attestation for HEAD"
teardown_case
case_end

case_begin "ship refuses a foreign or failed attestation"
setup_release foreign
attest_head "$(git -C "${RREPO}" rev-parse HEAD)" "$(git -C "${RREPO}" rev-parse HEAD~1)"
run_release ship "${RVER}"
assert_refused "was written for another commit"
rm -f "${RDIR}/release-${RVER}.result"
ATTEST_WEB_EXIT=1 attest_head
run_release ship "${RVER}"
assert_refused "records web_exit=1"
rm -f "${RDIR}/release-${RVER}.result"
ATTEST_WEB_EXIT=skipped attest_head
run_release ship "${RVER}"
assert_refused "records web_exit=skipped"
rm -f "${RDIR}/release-${RVER}.result"
attest_head
sed -i '/^scroll_passed=/d' "${RREPO}/.superpowers/gate/$(git -C "${RREPO}" rev-parse HEAD).ok"
run_release ship "${RVER}"
assert_refused "scroll_passed"
teardown_case
case_end

case_begin "ship accepts an attestation with a skipped deploy step"
setup_release deploy-skipped
ATTEST_DEPLOY_EXIT=skipped attest_head
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(rres status)/$(rres published)" "done/yes" "result: done, published"
teardown_case
case_end

case_begin "ship accepts an attestation with a skipped stress step"
setup_release stress-skipped
ATTEST_STRESS_EXIT=skipped attest_head
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(rres status)/$(rres published)" "done/yes" "result: done, published"
teardown_case
case_end

case_begin "ship refuses an attestation with a failed stress step"
setup_release stress-failed
ATTEST_STRESS_EXIT=1 attest_head
run_release ship "${RVER}"
assert_refused "records stress_exit=1"
teardown_case
case_end

case_begin "ship accepts an attestation with a skipped release build step"
setup_release release-build-skipped
ATTEST_RELEASE_BUILD_EXIT=skipped attest_head
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(rres status)/$(rres published)" "done/yes" "result: done, published"
teardown_case
case_end

case_begin "ship refuses an attestation with a failed release build step"
setup_release release-build-failed
ATTEST_RELEASE_BUILD_EXIT=1 attest_head
run_release ship "${RVER}"
assert_refused "records release_build_exit=1"
teardown_case
case_end

case_begin "ship accepts a rerun attestation with rerun_of and flaky lines"
setup_release rerun-attest
attest_head
ATTEST_SHA="$(git -C "${RREPO}" rev-parse HEAD)"
printf 'rerun_of=2026-11-17T10:00:00Z\nflaky=rust|crate-a|mod::flaky\n' \
    >>"${RREPO}/.superpowers/gate/${ATTEST_SHA}.ok"
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(rres status)/$(rres published)" "done/yes" "result: done, published"
teardown_case
case_end

case_begin "ship accepts an attestation written by a gate that ran on a runner (runner= line)"
setup_release runner-attest
attest_head
ATTEST_SHA="$(git -C "${RREPO}" rev-parse HEAD)"
printf 'logs=.superpowers/gate/example\nrunner=runner-a\nsummary=ab12cd34 npm=0 check=0 7s deploy=0 3s web=0 9s\n' \
    >>"${RREPO}/.superpowers/gate/${ATTEST_SHA}.ok"
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(rres status)/$(rres published)" "done/yes" "result: done, published"
teardown_case
case_end

case_begin "ship refuses a runner attestation that records a failed step"
setup_release runner-attest-failed
attest_head
ATTEST_SHA="$(git -C "${RREPO}" rev-parse HEAD)"
printf 'runner=runner-a\ncheck_exit=1\n' >>"${RREPO}/.superpowers/gate/${ATTEST_SHA}.ok"
run_release ship "${RVER}"
assert_refused "records check_exit=1"
teardown_case
case_end

case_begin "ship refuses an attestation produced with test seams"
setup_release seams
attest_head
printf 'test_seams=1\n' >>"${RREPO}/.superpowers/gate/$(git -C "${RREPO}" rev-parse HEAD).ok"
run_release ship "${RVER}"
assert_refused "produced with test seams"
teardown_case
case_end

case_begin "ship refuses the example site values (deploy and build origins), naming only the keys"
setup_release example
export SITE_ORIGIN=https://hub.example.com
run_release ship "${RVER}"
assert_refused "effective site values are the neutral example (SITE_ORIGIN)"
assert_not_contains "${FAKE_ROOT}/release.out" "hub.example.com" "the value itself is not printed"
release_site_env
rm -f "${RDIR}/release-${RVER}.result"
unset CANTERLOT_SITE_ORIGIN
run_release ship "${RVER}"
assert_refused "(CANTERLOT_SITE_ORIGIN)"
release_site_env
rm -f "${RDIR}/release-${RVER}.result"
export HUB_IP=203.0.113.7
run_release ship "${RVER}"
assert_refused "(HUB_IP)"
release_site_env
teardown_case
case_end

case_begin "ship refuses when the disk is short"
setup_release disk
RELEASE_MIN_FREE_MB=999999999 run_release ship "${RVER}"
assert_refused "MB free on the file system"
teardown_case
case_end

case_begin "a second concurrent ship is blocked by the release lock"
setup_release lock
mkdir -p "${RDIR}"
flock "${RDIR}/release.lock" sleep 30 &
LOCK_PID=$!
for _ in $(seq 1 50); do flock -n "${RDIR}/release.lock" true || break; command sleep 0.05; done
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
kill "${LOCK_PID}" 2>/dev/null || true
wait "${LOCK_PID}" 2>/dev/null || true
assert_eq "${RREL_RC}" "3" "exit 3"
assert_contains "${FAKE_ROOT}/release.out" "another scripts/release.sh holds" "lock reported"
[ ! -e "${RDIR}/release-${RVER}.state" ] && case_ok "no state written" || case_fail "state written"
assert_eq "$(grep -c . "${FAKE_ROOT}/state/calls.log" || true)" "0" "nothing ran"
assert_attempt 1 blocked
assert_contains "${RDIR}/pilot-deploy-log.md" "attempt 1: blocked (exit 3)" "journal: the blocked attempt recorded briefly"
teardown_case
case_end

# ---------------------------------------------------------------- попытки
case_begin "a refused --continue is recorded as its own attempt, the previous result kept"
setup_release continue-refused
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/build-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "first attempt: exit 1"
FIRST="$(cat "${RDIR}/release-${RVER}.attempt-1.result")"
printf 'x\n' >>"${RREPO}/README.md"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "2" "refused --continue: exit 2"
assert_eq "$(cat "${RDIR}/release-${RVER}.attempt-1.result")" "${FIRST}" "attempt 1 result untouched"
assert_attempt 2 refused
assert_eq "$(sed -n 's/^continued=//p' "${RDIR}/release-${RVER}.attempt-2.result")" "yes" "attempt 2: marked as --continue"
assert_contains "${RDIR}/pilot-deploy-log.md" "release.sh ship ${RVER} --continue attempt 2: refused (exit 2)" "journal: the refused --continue recorded"
assert_eq "$(rstate phase_tag)/$(rstate phase_push)" "done/done" "state: phases kept"
teardown_case
case_end

case_begin "a signal before the run starts still leaves a result"
setup_release early-signal
( cd "${RREPO}" && mv scripts/check-version.sh scripts/check-version.real.sh && cat >scripts/check-version.sh <<'EOF'
#!/usr/bin/env bash
: >"${FAKE_ROOT}/state/check-version-running"
/bin/sleep 2
exec "$(dirname "$0")/check-version.real.sh" "$@"
EOF
chmod +x scripts/check-version.sh && git add -A && git commit -qm "Медленная проверка версии стенда" )
attest_head
cutover_plan "${HAPPY_PLAN[@]}"
( cd "${RREPO}" && exec bash scripts/release.sh ship "${RVER}" ) >"${FAKE_ROOT}/release.out" 2>&1 &
RPID=$!
for _ in $(seq 1 300); do [ -e "${FAKE_ROOT}/state/check-version-running" ] && break; command sleep 0.05; done
kill -TERM "${RPID}" || case_fail "kill failed"
rc=0; wait "${RPID}" || rc=$?
[ "${rc}" != "0" ] && case_ok "exit ${rc}" || case_fail "exit 0 after TERM"
assert_attempt 1 interrupted
assert_contains "${RDIR}/release-${RVER}.attempt-1.result" "SIGTERM" "result: the signal named"
assert_contains "${RDIR}/pilot-deploy-log.md" "attempt 1: interrupted" "journal: the interrupted attempt recorded"
assert_eq "$(grep -cvE '^$' "${FAKE_ROOT}/state/calls.log" || true)" "0" "nothing ran"
teardown_case
case_end

# ---------------------------------------------------------------- счастливый путь
case_begin "happy path: every phase, publication, journal and result done"
setup_release happy
cutover_plan "${HAPPY_PLAN[@]}"
SHA="$(git -C "${RREPO}" rev-parse HEAD)"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
C="${FAKE_ROOT}/state/calls.log"
in_order "${C}" "git tag -s v${RVER} -m Версия ${RVER}" "git push --atomic origin refs/heads/main:refs/heads/main refs/tags/v${RVER}:refs/tags/v${RVER}" \
    "build-release v${RVER} --local" "stage ${SHA:0:12} --source" "--rehearse" "--execute ${SHA:0:12} --confirm" \
    "check-proxy https://hub.canterlot.test" "publish-release v${RVER}" \
    && case_ok "phases in order: tag, push, build, stage, rehearsal, execute, check-proxy, publish" || case_fail "phases out of order"
TOKEN="$(sed -n 's/^token=//p' "${RDIR}/rehearsal-${RVER}-1.result")"
assert_contains "${C}" "--confirm ${TOKEN} " "execute uses the token from the rehearsal result file"
assert_not_contains "${C}" "--positive" "check-proxy only anonymous"
assert_eq "$(origin_tag)" "${SHA}" "origin has the tag at the release commit"
assert_eq "$("${REAL_GIT}" --git-dir="${FAKE_ROOT}/origin.git" rev-parse main)" "${SHA}" "origin main at the release commit"
for p in tag push build dist stage rehearsal execute proxy publish journal; do
    assert_eq "$(rstate "phase_${p}")" "done" "state: phase ${p} done"
done
assert_eq "$(rstate sha)" "${SHA}" "state: pinned sha"
assert_eq "$(rres status)/$(rres exit_code)/$(rres published)/$(rres proxy_check)" "done/0/yes/pass" "result: done, published, proxy pass"
assert_eq "$(rres cutover_status)/$(rres soft_failures)" "done/0" "result: cutover done, no soft failures"
assert_contains "${RDIR}/release-${RVER}.result" "pending=check-proxy --positive" "result: check-proxy --positive pending"
J="${RDIR}/pilot-deploy-log.md"
assert_contains "${J}" "## Update to ${RVER} (\`${SHA:0:12}\`) by scripts/release.sh: done" "journal section appended"
assert_contains "${J}" "scripts/check-proxy.sh https://hub.canterlot.test --positive" "journal: --positive pending for the owner/orchestrator"
assert_contains "${J}" "${RDIR}/cutover-${RVER}-1.log" "journal: cutover log path"
assert_contains "${J}" "restore points: dump" "journal: restore points"
assert_contains "${FAKE_ROOT}/release.out" "=== owner checklist" "owner checklist printed"
assert_contains "${FAKE_ROOT}/release.out" "release PASS" "PASS line"
assert_contains "${RDIR}/release-${RVER}.log" "release PASS" "progress log written"
teardown_case
case_end

case_begin "a second ship without --continue reports the saved state and runs nothing"
setup_release again
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
: >"${FAKE_ROOT}/state/calls.log"
RESULT_BEFORE="$(cat "${RDIR}/release-${RVER}.attempt-1.result")"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "3" "exit 3"
assert_contains "${FAKE_ROOT}/release.out" "a release state exists" "state reported"
assert_contains "${FAKE_ROOT}/release.out" "phase_publish=done" "phases printed"
assert_eq "$(grep -c . "${FAKE_ROOT}/state/calls.log" || true)" "0" "nothing re-run"
assert_eq "$(cat "${RDIR}/release-${RVER}.attempt-1.result")" "${RESULT_BEFORE}" "the first attempt's result untouched"
assert_attempt 2 state_exists
teardown_case
case_end

# ---------------------------------------------------------------- правило публикации
case_begin "soft failures withhold the publication"
setup_release soft
cutover_plan "rehearse pass" "execute done soft_failures=2 soft_by_kind=pwa:1,verify:1"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "exit 1"
assert_eq "$(calls_count publish-release)" "0" "publish-release never ran"
assert_eq "$(calls_count check-proxy)" "1" "check-proxy still ran"
assert_eq "$(rres status)/$(rres published)" "stopped_before_publish/no" "result: stopped before publish"
assert_contains "${RDIR}/release-${RVER}.result" "soft failures 2 (pwa:1,verify:1)" "reason names the soft failures"
assert_eq "$(rstate phase_publish)" "withheld" "state: publish withheld"
assert_contains "${RDIR}/pilot-deploy-log.md" "publication withheld" "journal: withheld"
teardown_case
case_end

case_begin "speech-only soft failures publish and are journaled as pending"
setup_release speech
cutover_plan "rehearse pass" "execute done speech_soft_failures=2"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(calls_count publish-release)" "1" "published"
assert_eq "$(rres status)/$(rres speech_soft_failures)" "done/2" "result: done with speech soft failures"
assert_contains "${RDIR}/release-${RVER}.result" "speech soft failures 2" "result: speech pending"
assert_contains "${RDIR}/pilot-deploy-log.md" "pending: speech soft failures 2" "journal: speech pending"
teardown_case
case_end

case_begin "a failed check-proxy withholds the publication"
setup_release proxyfail
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/proxy-fail"
run_release ship "${RVER}"
assert_eq "$(calls_count publish-release)" "0" "publish-release never ran"
assert_eq "$(rres status)/$(rres proxy_check)" "stopped_before_publish/fail" "result: stopped, proxy fail"
teardown_case
case_end

case_begin "a failed publication is reported and resumed by --continue"
setup_release publishfail
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/publish-fail"
run_release ship "${RVER}"
assert_eq "$(rres status)" "publish_failed" "result: publish_failed"
assert_contains "${RDIR}/pilot-deploy-log.md" "by scripts/release.sh: publish_failed" "journal: publish_failed section"
rm -f "${FAKE_ROOT}/state/publish-fail"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "continue: exit 0"
assert_eq "$(calls_count 'cutover ')" "0" "continue: no rehearsal, no cutover"
assert_eq "$(calls_count check-proxy)" "0" "continue: check-proxy already done"
assert_eq "$(calls_count publish-release)" "1" "continue: publish re-run"
assert_eq "$(rres status)/$(rres published)" "done/yes" "result: done"
teardown_case
case_end

# ---------------------------------------------------------------- согласованность итога cutover
case_begin "a done result with a signal or a non-zero exit stops before the publication"
for plan in "execute done exit_code=143 signal=TERM" "execute done proc_exit=143" "execute done signal=TERM"; do
    setup_release "inconsistent-${plan// /-}"
    cutover_plan "rehearse pass" "${plan}"
    run_release ship "${RVER}"
    assert_eq "${RREL_RC}" "1" "[${plan}] exit 1"
    assert_eq "$(calls_count publish-release)" "0" "[${plan}] publish-release never ran"
    assert_eq "$(rres status)/$(rres published)" "stopped_before_publish/no" "[${plan}] result: stopped before publish"
    assert_contains "${RDIR}/release-${RVER}.result" "inconsistent" "[${plan}] reason: inconsistent cutover result"
    assert_eq "$(rstate phase_execute)" "inconsistent" "[${plan}] state: execute inconsistent"
    : >"${FAKE_ROOT}/state/calls.log"
    run_release ship "${RVER}" --continue
    assert_eq "${RREL_RC}" "1" "[${plan}] --continue: exit 1"
    assert_eq "$(calls_count publish-release)$(calls_count 'cutover ')" "00" "[${plan}] --continue: nothing published, nothing re-run"
    teardown_case
done
case_end

case_begin "the process exit of execute and rehearsal is persisted"
setup_release exits
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(sed -n 's/^execute_exit=//p' "${RDIR}/release-${RVER}.state")/$(sed -n 's/^rehearsal_exit=//p' "${RDIR}/release-${RVER}.state")" "0/0" "state: execute_exit and rehearsal_exit"
teardown_case
case_end

case_begin "a pass rehearsal with a non-zero process exit gives no token to the real run"
setup_release rehearsal-exit
cutover_plan "rehearse pass proc_exit=143" "execute done"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "exit 1"
assert_eq "$(calls_count '--execute')" "0" "no real cutover"
assert_eq "$(rres status)" "failed_before_cutover" "result: failed before the cutover"
teardown_case
case_end

# ---------------------------------------------------------------- сбой отчётности
case_begin "an unwritable journal is a reporting failure: exit 4, no PASS, publication kept, --continue redoes the reporting"
setup_release journal-unwritable
cutover_plan "${HAPPY_PLAN[@]}"
mkdir -p "${RDIR}/pilot-deploy-log.md"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "4" "exit 4 (reporting failed)"
assert_not_contains "${FAKE_ROOT}/release.out" "release PASS" "no PASS line"
assert_contains "${FAKE_ROOT}/release.out" "REPORTING FAILED" "the reporting failure is printed"
assert_eq "$(calls_count publish-release)" "1" "published once"
assert_eq "$(rres status)/$(rres exit_code)/$(rres published)" "reporting_failed/4/yes" "result: reporting failed, published yes"
assert_contains "${RDIR}/release-${RVER}.result" "release done" "result: the release outcome kept in the reason"
assert_eq "$(rstate phase_publish)" "done" "state: publish done"
[ "$(rstate phase_journal)" != "done" ] && case_ok "state: journal phase not done" || case_fail "state: journal marked done without a section"
rmdir "${RDIR}/pilot-deploy-log.md"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "--continue: exit 0"
assert_eq "$(grep -c . "${FAKE_ROOT}/state/calls.log" || true)" "0" "--continue: nothing re-run (no tag, push, build, cutover, check-proxy, publish)"
assert_contains "${RDIR}/pilot-deploy-log.md" "by scripts/release.sh: done" "--continue: the journal section written"
assert_eq "$(rres status)/$(rres published)" "done/yes" "--continue: result done"
assert_eq "$(rstate phase_journal)" "done" "--continue: journal phase done"
assert_contains "${FAKE_ROOT}/release.out" "release PASS" "--continue: PASS line"
teardown_case
case_end

# ---------------------------------------------------------------- повторы репетиции
case_begin "a transient rehearsal failure is retried once, then the release goes on"
setup_release transient-once
cutover_plan "rehearse fail fail_codes=session_starting" "rehearse pass" "execute done"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(calls_count '--rehearse')" "2" "two complete rehearsals"
assert_contains "${FAKE_ROOT}/release.out" "rehearsal failed only with transient codes (session_starting): one fresh rehearsal in 0 s" "retry announced"
assert_eq "$(rres status)/$(rres rehearsal_retried)" "done/yes" "result: done after a retry"
assert_contains "${RDIR}/pilot-deploy-log.md" "repeated once after transient failure codes \`session_starting\`" "journal: the retry is a deviation"
teardown_case
case_end

case_begin "two transient failures stop the release"
setup_release transient-twice
cutover_plan "rehearse fail fail_codes=vzdump_busy" "rehearse fail fail_codes=session_starting,vzdump_busy"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "exit 1"
assert_eq "$(calls_count '--rehearse')" "2" "exactly two rehearsals"
assert_eq "$(calls_count '--execute')" "0" "no real cutover"
assert_eq "$(rres status)/$(rres rehearsal_fail_codes)" "failed_before_cutover/session_starting,vzdump_busy" "result: stopped with the codes"
assert_contains "${RDIR}/release-${RVER}.result" "(after one retry)" "reason says it was retried"
teardown_case
case_end

case_begin "a non-transient rehearsal failure stops at once"
for plan in "rehearse fail fail_codes=session_starting,unknown" "rehearse fail fail_codes=hub_readyz" "rehearse fail fail_codes=verify_site" "rehearse fail fail_codes=" \
        "rehearse fail fail_codes=vzdump_busy signal=TERM exit_code=143" "rehearse truncated fail_codes=vzdump_busy" "rehearse none" \
        "rehearse pass soft_failures=1 fail_codes=unknown"; do
    setup_release nontransient
    cutover_plan "${plan}"
    run_release ship "${RVER}"
    assert_eq "$(calls_count '--rehearse')/$(rres status)" "1/failed_before_cutover" "one rehearsal, then STOP: ${plan}"
    teardown_case
done
case_end

# ---------------------------------------------------------------- боевой прогон
case_begin "a failed real cutover is never retried, not even by --continue"
setup_release execfail
cutover_plan "rehearse pass" "execute failed_before_flip recovery=worker_restarted fail_codes=unknown vzdump_done=yes worker_stopped=yes" "rehearse pass" "execute done"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "exit 1"
assert_eq "$(calls_count '--execute')" "1" "one real cutover"
assert_eq "$(calls_count publish-release)" "0" "nothing published"
assert_eq "$(rres status)" "failed_before_flip" "result: failed_before_flip"
assert_contains "${RDIR}/pilot-deploy-log.md" "recovery before the hub flip: worker_restarted" "journal: recovery"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "1" "continue: exit 1"
assert_eq "$(grep -c . "${FAKE_ROOT}/state/calls.log" || true)" "0" "continue: nothing re-run"
assert_contains "${FAKE_ROOT}/release.out" "it is never re-run" "continue: explains"
teardown_case
case_end

case_begin "STOP-AND-REPORT: nothing published, the STOP block is referenced"
setup_release stop
cutover_plan "rehearse pass" "execute stop_and_report"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "exit 1"
assert_eq "$(calls_count publish-release)/$(calls_count check-proxy)" "0/0" "no proxy check, no publish"
STOPB="${RDIR}/cutover-${RVER}-1.stop.txt"
assert_eq "$(rres status)/$(rres stop_block)" "stop_and_report/${STOPB}" "result: stop_and_report with the block path"
assert_contains "${RDIR}/release-${RVER}.result" "pending=STOP-AND-REPORT" "result: STOP pending first"
assert_contains "${RDIR}/pilot-deploy-log.md" "STOP block: \`${STOPB}\`" "journal: the STOP block"
assert_contains "${FAKE_ROOT}/release.out" "STOP block: ${STOPB}" "STOP block path printed"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_contains "${FAKE_ROOT}/release.out" "STOP block: ${STOPB}" "continue prints the STOP block path"
assert_eq "$(grep -c . "${FAKE_ROOT}/state/calls.log" || true)" "0" "continue: nothing re-run"
teardown_case
case_end

case_begin "--continue after a build failure resumes at the build"
setup_release build
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/build-fail"
run_release ship "${RVER}"
assert_eq "$(rres status)/$(rres phase)" "failed_before_cutover/build" "result: stopped at build"
assert_eq "$(rstate phase_tag)/$(rstate phase_push)/$(rstate phase_build)" "done/done/" "state: tag and push done, build not"
assert_contains "${RDIR}/pilot-deploy-log.md" "by scripts/release.sh: failed_before_cutover" "journal: failure before the cutover"
assert_contains "${RDIR}/pilot-deploy-log.md" "${RDIR}/build-${RVER}.log" "journal: build log path"
rm -f "${FAKE_ROOT}/state/build-fail"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "continue: exit 0"
assert_eq "$(calls_count 'git tag')$(calls_count 'git push')" "00" "continue: tag and push not repeated"
assert_contains "${FAKE_ROOT}/release.out" "phase tag: already done" "continue: tag skipped"
assert_eq "$(calls_count build-release)" "1" "continue: build ran"
assert_eq "$(rres status)/$(rres continued)" "done/yes" "result: done on --continue"
teardown_case
case_end

case_begin "--continue re-detects a tag and push already done at this SHA"
setup_release retag
cutover_plan "${HAPPY_PLAN[@]}"
git -C "${RREPO}" tag -a "v${RVER}" -m x
git -C "${RREPO}" push -q --atomic origin main "v${RVER}"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_contains "${FAKE_ROOT}/release.out" "tag v${RVER} already at" "tag detected"
assert_contains "${FAKE_ROOT}/release.out" "origin already has main and v${RVER}" "push detected"
teardown_case
case_end

case_begin "--continue after the real cutover started never re-executes"
setup_release execstarted
cutover_plan "rehearse pass" "execute none" "rehearse pass" "execute done"
run_release ship "${RVER}"
assert_eq "$(rres status)" "cutover_unknown" "result: cutover_unknown without a result file"
assert_eq "$(rstate phase_execute)" "unknown" "state: execute unknown"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "1" "continue: exit 1"
assert_eq "$(calls_count 'cutover ')" "0" "continue: no rehearsal, no cutover"
assert_contains "${FAKE_ROOT}/release.out" "it is never re-run" "continue: refuses to replay"
teardown_case
case_end

case_begin "a token rejected before any write gets one fresh rehearsal"
setup_release token
cutover_plan "rehearse pass" "execute refused phase=token fail_codes=token_expired" "rehearse pass" "execute done"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(calls_count '--rehearse')/$(calls_count '--execute')" "2/2" "fresh rehearsal, then the real run again"
T2="$(sed -n 's/^token=//p' "${RDIR}/rehearsal-${RVER}-2.result")"
assert_contains "${FAKE_ROOT}/state/calls.log" "--confirm ${T2} " "the second run uses the fresh token"
assert_eq "$(rres status)" "done" "result: done"
teardown_case
case_end

case_begin "a refusal that is not a pre-write token rejection is not retried"
for plan in "execute refused phase=token fail_codes=token_invalid" "execute refused phase=preflight fail_codes=vzdump_busy" \
        "execute refused phase=token fail_codes=token_expired worker_stopped=yes"; do
    setup_release token-no
    cutover_plan "rehearse pass" "${plan}" "rehearse pass" "execute done"
    run_release ship "${RVER}"
    assert_eq "$(calls_count '--execute')/$(rres status)" "1/failed_before_cutover" "one real run, STOP: ${plan}"
    teardown_case
done
case_end

# ---------------------------------------------------------------- отказ на воротах чтения
# Боевой прогон отказал на воротах чтения до любой записи (status=refused, phase=preflight,
# vzdump/worker/hub нет, сигнала нет): --continue повторяет его свежей репетицией и боевым
# прогоном тем же путём, но не больше двух раз за выпуск.
case_begin "--continue retries a proven read-gate refusal with a fresh rehearsal and the real run"
setup_release readgate
cutover_plan "rehearse pass" "execute refused phase=preflight fail_codes=vzdump_busy" "rehearse pass" "execute done"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rstate phase_execute)" "1/failed_before_cutover/refused" "the first run stops with the refusal saved"
cp "${RDIR}/cutover-${RVER}-1.result" "${FAKE_ROOT}/state/cutover-1.before"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "continue: exit 0"
assert_eq "$(calls_count '--rehearse')/$(calls_count '--execute')" "1/1" "one fresh rehearsal, one real run"
assert_eq "$(rres status)" "done" "result: done"
assert_eq "$(rstate phase_execute)/$(rstate execute_readgate_retries)" "done/1" "state: execute done, the retry recorded"
T2="$(sed -n 's/^token=//p' "${RDIR}/rehearsal-${RVER}-2.result")"
assert_contains "${FAKE_ROOT}/state/calls.log" "--confirm ${T2} " "the real run uses the fresh token"
cmp -s "${RDIR}/cutover-${RVER}-1.result" "${FAKE_ROOT}/state/cutover-1.before" && case_ok "the refused attempt's result is kept" || case_fail "the refused attempt's result was overwritten"
[ -f "${RDIR}/cutover-${RVER}-2.result" ] && [ -f "${RDIR}/rehearsal-${RVER}-2.result" ] && case_ok "the retry took the next cutover and rehearsal numbers" || case_fail "the retry reused a number"
teardown_case
case_end

case_begin "--continue retries a read-gate refusal on the path chosen before the first real run"
setup_release readgate-fast
route_is fast "fixture fast"
cutover_plan "execute refused phase=preflight fail_codes=backup_window" "execute done vzdump_done=no vzdump_skipped=yes"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)" "1/failed_before_cutover" "the first run stops"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)" "0/done" "continue: done"
assert_eq "$(calls_count '--rehearse')/$(calls_count '--execute')" "0/1" "no rehearsal on the fast path, one real run"
assert_eq "$(grep -- '--execute' "${FAKE_ROOT}/state/calls.log" | grep -c -- '--fast')" "1" "the real run kept --fast"
teardown_case
case_end

case_begin "--continue never retries a read-gate refusal that shows a write, a signal or no complete result"
i=0
for plan in "execute refused phase=preflight worker_stopped=yes" \
    "execute refused phase=preflight signal=TERM" \
    "execute truncated phase=preflight"; do
    i=$((i + 1))
    setup_release "readgate-no-$i"
    cutover_plan "rehearse pass" "${plan}" "rehearse pass" "execute done"
    run_release ship "${RVER}"
    assert_eq "${RREL_RC}" "1" "[${plan}] the first run stops"
    : >"${FAKE_ROOT}/state/calls.log"
    run_release ship "${RVER}" --continue
    assert_eq "${RREL_RC}/$(rres status)" "1/continue_refused" "[${plan}] continue: continue_refused"
    assert_eq "$(calls_count 'cutover ')" "0" "[${plan}] continue: no rehearsal, no cutover"
    assert_eq "$(rstate execute_readgate_retries)" "" "[${plan}] no retry was recorded"
    teardown_case
done
case_end

case_begin "--continue stops retrying a read-gate refusal after the fixed limit"
setup_release readgate-limit
cutover_plan "rehearse pass" "execute refused phase=preflight fail_codes=hub_readyz" \
    "rehearse pass" "execute refused phase=preflight fail_codes=hub_readyz" \
    "rehearse pass" "execute refused phase=preflight fail_codes=hub_readyz"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "the first run stops"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rstate execute_readgate_retries)" "1/1" "retry 1 ran and was recorded"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rstate execute_readgate_retries)" "1/2" "retry 2 ran and was recorded"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)" "1/continue_refused" "the third continue refuses"
assert_eq "$(calls_count 'cutover ')" "0" "no third retry"
assert_contains "${FAKE_ROOT}/release.out" "retries of 2 are used up" "the limit is named"
teardown_case
case_end

case_begin "a fresh ship after the state was moved aside numbers new cutover and rehearsal files after the existing ones"
setup_release renumber
cutover_plan "rehearse pass" "execute done" "rehearse pass" "execute done"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "the first run is done"
cp "${RDIR}/cutover-${RVER}-1.result" "${FAKE_ROOT}/state/cutover-1.before"
cp "${RDIR}/rehearsal-${RVER}-1.result" "${FAKE_ROOT}/state/rehearsal-1.before"
mv "${RDIR}/release-${RVER}.state" "${RDIR}/release-${RVER}.state.moved-aside"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "a fresh ship after the state was moved aside is done"
assert_eq "$(rstate rehearsals)/$(rstate executes)" "2/2" "state counters continue after the existing files"
[ -f "${RDIR}/rehearsal-${RVER}-2.result" ] && [ -f "${RDIR}/cutover-${RVER}-2.result" ] && case_ok "the new run used #2" || case_fail "the new run reused #1"
cmp -s "${RDIR}/cutover-${RVER}-1.result" "${FAKE_ROOT}/state/cutover-1.before" && cmp -s "${RDIR}/rehearsal-${RVER}-1.result" "${FAKE_ROOT}/state/rehearsal-1.before" && case_ok "the earlier files are untouched" || case_fail "the earlier files were overwritten"
assert_contains "${FAKE_ROOT}/state/calls.log" "--result ${RDIR}/cutover-${RVER}-2.result" "the real run wrote the #2 result"
teardown_case
case_end

# ---------------------------------------------------------------- прогрев spec_compat
# (из test-release-fast.sh: прогрев идёт на любом пути) отслеживается, отменяется и убирается.
case_begin "the build phase warms the spec_compat test build, a failed warm-up never stops the release"
setup_release warm
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
C="${FAKE_ROOT}/state/calls.log"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(grep -c '^cargo test --locked -p canterlot-worker --all-features --test it --no-run$' "${C}" || true)" "1" "one warm-up compile of the spec_compat test binary"
assert_not_contains "${C}" "spec_compat" "the check itself is not run by the warm-up (the preflight runs it)"
teardown_case
setup_release warm-failed
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/warm-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "a failing warm-up: exit 0"
assert_contains "${RDIR}/release-${RVER}.log" "warm-up of the spec_compat build failed" "the failure is logged"
teardown_case
case_end

# Живой процесс: есть и не зомби (kill -0 успешен и для зомби, а он уже не работает).
proc_running() {
    local st
    st="$(ps -o stat= -p "$1" 2>/dev/null | tr -d ' ')" || return 1
    [ -n "${st}" ] && [ "${st:0:1}" != "Z" ]
}
warm_alive() { [ -f "${FAKE_ROOT}/state/warm.pid" ] && proc_running "$(cat "${FAKE_ROOT}/state/warm.pid")"; }
# Потомок прогрева (sleep от «rustc») тоже должен исчезнуть, а не только сам cargo.
warm_child_alive() { [ -f "${FAKE_ROOT}/state/warm.child" ] && proc_running "$(cat "${FAKE_ROOT}/state/warm.child")"; }
warm_kill() {
    if warm_alive; then kill -KILL "$(cat "${FAKE_ROOT}/state/warm.pid")" 2>/dev/null || true; fi
    if warm_child_alive; then kill -KILL "$(cat "${FAKE_ROOT}/state/warm.child")" 2>/dev/null || true; fi
}
# Ждать завершения процесса не дольше N секунд (иначе тест не зависает навсегда).
wait_gone() {
    local pid="$1" deadline="$2" i
    for ((i = 0; i < deadline * 10; i++)); do kill -0 "${pid}" 2>/dev/null || return 0; command sleep 0.1; done
    return 1
}
case_begin "a TERM delivered during a blocked warm-up cancels and reaps it, and the lock is released"
setup_release warm-term
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/warm-block"
( cd "${RREPO}" && bash scripts/release.sh ship "${RVER}" ) >"${FAKE_ROOT}/release.out" 2>&1 &
RPID=$!
for _ in $(seq 1 100); do [ -f "${FAKE_ROOT}/state/warm.pid" ] && break; command sleep 0.1; done
[ -f "${FAKE_ROOT}/state/warm.pid" ] && case_ok "the warm-up cargo is running" || case_fail "the warm-up never started"
warm_alive && case_ok "the warm-up process is alive before the TERM" || case_fail "no live warm-up"
kill -TERM "${RPID}"
RC=0
if wait_gone "${RPID}" 30; then case_ok "the driver exits within the deadline"; else case_fail "the driver did not exit within 30 s"; kill -KILL "${RPID}" 2>/dev/null || true; fi
wait "${RPID}" || RC=$?
assert_eq "${RC}" "1" "the driver exits 1 (interrupted)"
warm_alive && case_fail "the warm-up cargo survived the TERM" || case_ok "the warm-up cargo is gone"
warm_child_alive && case_fail "a descendant of the warm-up survived the TERM" || case_ok "no descendant of the warm-up is left"
warm_kill
assert_eq "$(rres status)" "interrupted" "result: interrupted"
RC=0
(cd "${RREPO}" && flock -n "${RDIR}/release.lock" true) || RC=$?
assert_eq "${RC}" "0" "the release lock is free again"
teardown_case
case_end

case_begin "a build failure while the warm-up cargo is active cancels it"
setup_release warm-buildfail
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/warm-block"
: >"${FAKE_ROOT}/state/build-fail"
run_release ship "${RVER}"
assert_eq "$(rres status)/$(rres phase)" "failed_before_cutover/build" "stopped at the build"
warm_alive && case_fail "the warm-up cargo survived the failed build" || case_ok "the warm-up cargo was cancelled"
warm_child_alive && case_fail "a descendant of the warm-up survived the failed build" || case_ok "no descendant of the warm-up is left"
warm_kill
teardown_case
case_end

# ---------------------------------------------------------------- настоящий cutover.sh
# release.sh в своём чекауте, cutover.sh — обёртка над настоящим: релиз подменяется
# релизом стенда (SHA_NEW), --source и --dist — стендовыми, значения стенда — свои.
wire_real_cutover() {
    local saved
    saved="$(declare -p SITE_ORIGIN WSS_ORIGIN SITE_CODES HUB_IP | sed 's/^declare -x /export /;s/^declare -- /export /')"
    printf '%s\n' "${saved}" >"${FAKE_ROOT}/state/fixture.env"
    make_release_repo
    cat >"${RREPO}/scripts/deploy/cutover.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
source "${FAKE_ROOT}/state/fixture.env"
echo "cutover \$*" >>"${FAKE_ROOT}/state/calls.log"
n="\$(cat "${FAKE_ROOT}/state/rehearse-n" 2>/dev/null || echo 0)"
args=()
while ((\$#)); do
    case "\$1" in
        --source) args+=(--source "${REPO_ROOT}"); shift 2 ;;
        --dist) args+=(--dist "${FAKE_ROOT}/dist"); shift 2 ;;
        --execute) args+=(--execute "${SHA_NEW}"); shift 2 ;;
        --rehearse) args+=(--rehearse --state "${FAKE_ROOT}/rehearse.state"); n=\$((n + 1)); echo "\${n}" >"${FAKE_ROOT}/state/rehearse-n"; shift ;;
        --confirm | --result) args+=("\$1" "\$2"); shift 2 ;;
        *) args+=("${SHA_NEW}"); shift ;;
    esac
done
# Блокировка CT только у первых LOCKED_REHEARSALS репетиций (плановый бэкап закончился).
if [ "\${n}" -le "\$(cat "${FAKE_ROOT}/state/locked-rehearsals" 2>/dev/null || echo 0)" ] && [[ " \${args[*]} " == *" --rehearse "* ]]; then
    export FAKE_CT_LOCK=1
fi
exec bash "${DEPLOY_DIR}/cutover.sh" "\${args[@]}"
EOF
    chmod +x "${RREPO}/scripts/deploy/cutover.sh"
    git -C "${RREPO}" commit -qam "Обёртка cutover.sh стенда"
    attest_head
}

# Счастливый путь через настоящий cutover.sh и повтор репетиции после блокировки CT — один
# прогон: после повтора выпуск идёт тем же путём до публикации.
case_begin "happy path through the real cutover fixture, after a CT backup lock in the first real rehearsal retried once"
setup_cutover release-real-lock
wire_real_cutover
echo 1 >"${FAKE_ROOT}/state/locked-rehearsals"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
[ "${RREL_RC}" = "0" ] || tail -20 "${FAKE_ROOT}/release.out"
assert_eq "$(sed -n 's/^fail_codes=//p' "${RDIR}/rehearsal-${RVER}-1.result")" "vzdump_busy" "first real rehearsal: vzdump_busy"
assert_eq "$(sed -n 's/^status=//p' "${RDIR}/rehearsal-${RVER}-2.result")" "pass" "second real rehearsal: pass"
assert_eq "$(sed -n 's/^status=//p' "${RDIR}/cutover-${RVER}-1.result")" "done" "real cutover result: done"
assert_eq "$(rres status)/$(rres rehearsal_retried)" "done/yes" "result: done after one retry"
hub_is "${SHA_NEW}" && worker_is "${SHA_NEW}" && web_is "${SHA_NEW}" && case_ok "hub, worker and PWA on the new release" || case_fail "not all on new"
assert_eq "$(rres status)/$(rres published)" "done/yes" "result: done, published"
assert_contains "${FAKE_ROOT}/release.out" "=== owner checklist: authenticated checks" "the cutover's owner checklist printed"
teardown_case
case_end

case_begin "a CT backup lock in both real rehearsals stops before the cutover"
setup_cutover release-real-lock2
wire_real_cutover
echo 2 >"${FAKE_ROOT}/state/locked-rehearsals"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "exit 1"
assert_eq "$(rres status)" "failed_before_cutover" "result: failed before the cutover"
assert_eq "$(calls_count '--execute')" "0" "no real cutover"
hub_is "${SHA_PREV}" && worker_is "${SHA_PREV}" && case_ok "production untouched" || case_fail "production moved"
teardown_case
case_end

case_begin "a crashed child after a transient code in the real rehearsal is not retried"
setup_cutover release-real-crash
wire_real_cutover
EXEC3="$(new_exec_id)"
spawn_session "${EXEC3}" "${SHA_PREV}" 300
printf '%s starting\n' "${EXEC3}" >"${FAKE_ROOT}/state/exec-states"
install_exe_readlink_fault
FAKE_READLINK_FAIL_EXE=1 run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "exit 1"
CODES="$(sed -n 's/^fail_codes=//p' "${RDIR}/rehearsal-${RVER}-1.result")"
[[ ",${CODES}," == *",unknown,"* && ",${CODES}," == *",session_starting,"* ]] \
    && case_ok "real rehearsal codes: session_starting and unknown (${CODES})" || case_fail "real rehearsal codes [${CODES}]"
[ ! -e "${RDIR}/rehearsal-${RVER}-2.result" ] && case_ok "no second rehearsal" || case_fail "the rehearsal was retried"
assert_not_contains "${FAKE_ROOT}/release.out" "one fresh rehearsal" "no retry announced"
assert_eq "$(rres status)/$(rres rehearsal_retried)" "failed_before_cutover/no" "result: stopped, not retried"
assert_eq "$(calls_count '--execute')" "0" "no real cutover"
teardown_case
case_end

# ---------------------------------------------------------------- compose-установка
# Фазы images, scan, compose-check, push-images, stage-assets и promote: настоящие
# build-images.sh, scan-layers.py, render.sh и release-assets.sh, подменённые docker, regctl, gh.
IMAGES=(hub web worker speech updater)
FIXTURE_TOKEN=fixture-gh-token-not-a-secret
FORGEJO_REG=git.fenicu.com/fenicu
GHCR_REG=ghcr.io/fenicu
calls() { cat "${FAKE_ROOT}/state/calls.log"; }
dist_dir() { printf '%s' "${RDIR}/dist/$(git -C "${RREPO}" rev-parse --short=12 HEAD)"; }
# Вход временный и убран, токен-заглушка не попала ни в один файл выпуска и ни в вывод.
assert_no_token() {
    local found
    found="$(grep -rlF -e "${FIXTURE_TOKEN}" -e fixture-forgejo-token "${RDIR}" "${FAKE_ROOT}/release.out" "${FAKE_ROOT}/state/calls.log" 2>/dev/null || true)"
    assert_eq "${found}" "" "neither token is in a log, state, result or output"
    assert_eq "$(ls -A "${CANTERLOT_RELEASE_SECRET_DIR}")" "" "the temporary registry login is removed"
}

case_begin "the whole phase list runs end to end: images, scan, compose check, push, assets, deploy, publish, latest"
setup_release compose-happy
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
[ "${RREL_RC}" = "0" ] || tail -20 "${FAKE_ROOT}/release.out"
assert_eq "$(sed -n 's/^NATIVE_PHASES=//p' "${RREPO}/scripts/release.sh")" \
    "(tag push build dist images scan compose-check push-images stage-assets stage rehearsal execute proxy publish promote journal)" "the phase list"
for p in tag push build dist images scan compose-check push-images stage-assets stage rehearsal execute proxy publish promote journal; do
    assert_eq "$(rstate "phase_${p}")" "done" "state: phase ${p} done"
done
in_order "${FAKE_ROOT}/state/calls.log" "gh auth status" "build-release v${RVER}" "docker local build" "docker local image save" "compose-e2e --images" \
    "docker local login ghcr.io -u fixture-owner" "docker local push git.fenicu.com/" "regctl image copy git.fenicu.com/fenicu/canterlot-hub@" \
    "regctl manifest head git.fenicu.com/fenicu/canterlot-speech-model:gigaam-ml2-int8" \
    "stage " "--rehearse" "--execute" "check-proxy" "publish-release" "canterlot-hub:latest" \
    && case_ok "phases in order" || case_fail "phases out of order"
for n in "${IMAGES[@]}"; do
    ID="$(rstate "image_${n}_id")"
    DIGEST="$(rstate "image_${n}_digest")"
    [[ "${ID}" =~ ^sha256:[0-9a-f]{64}$ && "${DIGEST}" =~ ^sha256:[0-9a-f]{64}$ && "${ID}" != "${DIGEST}" ]] \
        && case_ok "state: image_${n}_id and image_${n}_digest" || case_fail "state: ${n} id [${ID}] digest [${DIGEST}]"
    assert_eq "$(jq -r --arg n "${n}" '.[$n].id' "${FAKE_ROOT}/state/compose-e2e-images.json")" "${ID}" "the compose check got the ${n} image of this build"
    assert_contains "${FAKE_ROOT}/state/calls.log" "docker local tag ${ID} ${FORGEJO_REG}/canterlot-${n}:${RVER}" "the ${n} image is pushed by the id that was scanned and checked"
done
assert_eq "$(jq -r '[.[] | has("digest")] | any' "${FAKE_ROOT}/state/compose-e2e-images.json")" "false" "no digest before the push"
assert_eq "$(jq -r '.speech.digest' "${RDIR}/images-${RVER}.json")" "$(rstate image_speech_digest)" "images.json carries the digests after the push"
assert_eq "$(calls_count 'docker local image save')" "5" "all five images scanned"
assert_contains "${RDIR}/pilot-deploy-log.md" "${FORGEJO_REG}/canterlot-hub@$(rstate image_hub_digest)" "journal: the published digests"
assert_contains "${RDIR}/pilot-deploy-log.md" "${GHCR_REG}/canterlot-hub@$(rstate image_hub_mirror_digest)" "journal: the mirrored digests"
assert_eq "$(paste -sd' ' "${FAKE_ROOT}/state/logins-at-cutover")" "0 0" "no registry login on disk during the rehearsal and the real run"
assert_no_token
teardown_case
case_end

case_begin "latest_only_in_promote: latest moves only after the publication, by digest"
setup_release compose-latest
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
# В Forgejo пишет только docker, в GHCR latest переводится копией по digest.
assert_eq "$(calls | grep -c "^docker local push ${FORGEJO_REG}/canterlot-[a-z]*:latest" || true)" "5" "latest of the project registry is pushed by docker"
assert_eq "$(calls | grep -c "^regctl image copy ${GHCR_REG}/canterlot-[a-z]*@sha256:[0-9a-f]* ${GHCR_REG}/canterlot-[a-z]*:latest" || true)" "5" "latest of the mirror is a copy by digest"
assert_eq "$(calls | grep -c "^regctl image copy [^ ]* git\.fenicu\.com/" || true)" "0" "regctl writes nothing to the project registry"
for n in "${IMAGES[@]}"; do
    assert_contains "${FAKE_ROOT}/state/calls.log" "docker local tag $(rstate "image_${n}_id") ${FORGEJO_REG}/canterlot-${n}:latest" "${n}: the checked image becomes latest"
done
in_order "${FAKE_ROOT}/state/calls.log" "publish-release" "canterlot-hub:latest" && case_ok "latest after the publication" || case_fail "latest before the publication"
assert_eq "$(calls | grep -c "^docker local push [^ ]*:${RVER}" || true)/$(calls | grep -c '^docker local push [^ ]*:latest' || true)" "5/5" "five version pushes and five of latest"
teardown_case
setup_release compose-latest-withheld
cutover_plan "rehearse pass" "execute done soft_failures=1 soft_by_kind=pwa:1"
run_release ship "${RVER}"
assert_eq "$(rres status)" "stopped_before_publish" "publication withheld"
assert_eq "$(calls | grep -c ':latest' || true)" "0" "a withheld publication leaves latest alone"
teardown_case
setup_release compose-latest-pubfail
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/publish-fail"
run_release ship "${RVER}"
assert_eq "$(rres status)" "publish_failed" "publish failed"
assert_eq "$(calls | grep -c ':latest' || true)" "0" "a failed publication leaves latest alone"
teardown_case
case_end

case_begin "a failed promote is reported as such and --continue repeats only the promote"
setup_release compose-promotefail
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/copy-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "1" "exit 1"
assert_eq "$(rres status)/$(rres published)/$(rres phase)" "promote_failed/yes/promote" "result: published, latest not moved"
rm -f "${FAKE_ROOT}/state/copy-fail"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "continue: exit 0"
assert_eq "$(calls | grep -c '^regctl image copy .*:latest' || true)/$(calls | grep -c '^docker local push .*:latest' || true)" "5/5" "continue: latest moved in both registries"
assert_eq "$(calls_count 'cutover ')$(calls_count publish-release)$(calls_count "docker local push .*:${RVER}")" "000" "continue: nothing else re-run"
assert_eq "$(rres status)" "done" "result: done"
assert_no_token
teardown_case
case_end

case_begin "latest of the project registry must be the released manifest"
for fault in latest-fail latest-differs; do
    setup_release "compose-${fault}"
    cutover_plan "${HAPPY_PLAN[@]}"
    : >"${FAKE_ROOT}/state/${fault}"
    run_release ship "${RVER}"
    assert_eq "${RREL_RC}/$(rres status)/$(rres published)" "1/promote_failed/yes" "[${fault}] published, latest not accepted"
    assert_contains "${FAKE_ROOT}/release.out" "canterlot-hub:latest" "[${fault}] the tag is named"
    assert_eq "$(calls | grep -c "^regctl image copy .*:latest" || true)" "0" "[${fault}] the mirror latest is not moved after it"
    rm -f "${FAKE_ROOT}/state/${fault}"
    run_release ship "${RVER}" --continue
    assert_eq "${RREL_RC}/$(rres status)" "0/done" "[${fault}] --continue finishes the promote"
    teardown_case
done
case_end

case_begin "resume_verifies_remote_digest: a pushed tag that changed in the registry refuses --continue"
setup_release compose-resume-partial
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/push-fail-worker"
run_release ship "${RVER}"
assert_eq "$(rres status)/$(rres phase)" "failed_before_cutover/push-images" "stopped in the push"
[ -n "$(rstate image_hub_digest)" ] && [ -n "$(rstate image_web_digest)" ] && [ -z "$(rstate image_worker_digest)" ] \
    && case_ok "digests recorded image by image" || case_fail "recorded digests are wrong"
rm -f "${FAKE_ROOT}/state/push-fail-worker"
printf 'sha256:%064d\n' 9 >"${FAKE_ROOT}/state/remote-digest-hub"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "1" "continue refuses"
assert_contains "${FAKE_ROOT}/release.out" "does not match the recorded digest" "the mismatch is named"
assert_contains "${FAKE_ROOT}/release.out" "${FORGEJO_REG}/canterlot-hub:${RVER}" "the image is named"
assert_eq "$(calls_count 'docker local push')$(calls_count 'stage ')$(calls_count 'cutover ')" "000" "nothing pushed, staged or deployed"
rm -f "${FAKE_ROOT}/state/remote-digest-hub"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "matching digests: continue succeeds"
assert_eq "$(calls_count "docker local push .*:${RVER}")" "3" "only the missing worker, speech and updater are pushed"
assert_eq "$(calls_count 'docker local build')$(calls_count 'compose-e2e')" "00" "images are not rebuilt or rechecked"
teardown_case

setup_release compose-resume-after-push
cutover_plan "rehearse fail fail_codes=unknown" "rehearse pass" "execute done"
run_release ship "${RVER}"
assert_eq "$(rstate phase_push-images)/$(rres phase)" "done/rehearsal" "pushed, then stopped at the rehearsal"
printf 'sha256:%064d\n' 9 >"${FAKE_ROOT}/state/remote-digest-speech"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)" "1/failed_before_cutover" "a done push is verified again, mismatch refuses"
assert_eq "$(calls_count 'cutover ')" "0" "no rehearsal, no cutover"
teardown_case

setup_release compose-resume-publish
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/publish-fail"
run_release ship "${RVER}"
rm -f "${FAKE_ROOT}/state/publish-fail"
printf 'sha256:%064d\n' 9 >"${FAKE_ROOT}/state/remote-digest-web"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)" "1/stopped_before_publish" "after the cutover the mismatch stops before the publication"
assert_eq "$(calls_count publish-release)$(calls_count 'regctl image copy')" "00" "nothing published, latest untouched"
teardown_case
case_end

case_begin "inventory_lists_compose_assets_and_env_example: the release assets and the pinned compose files"
setup_release compose-inventory
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
D="$(dist_dir)"
assert_eq "$(LC_ALL=C sort "${D}/assets.inventory" | paste -sd' ')" \
    "SHA256SUMS canterlot-${RVER}-x86_64-linux.tar.gz canterlot-csp-${RVER}.txt canterlot-hub-${RVER}-x86_64-linux-gnu.tar.gz canterlot-web-${RVER}.tar.gz canterlot-worker-${RVER}-x86_64-linux-gnu.tar.gz compose.grpc.yaml compose.sandbox.yaml compose.updater.yaml compose.yaml env.example install.sh" \
    "assets.inventory: one asset per line, with the compose files and env.example"
for f in compose.yaml compose.grpc.yaml compose.sandbox.yaml compose.updater.yaml env.example; do
    [ -f "${D}/publish/${f}" ] && case_ok "publish/${f}" || case_fail "no publish/${f}"
done
for n in hub web worker speech; do
    assert_contains "${D}/publish/compose.yaml" "image: \${CANTERLOT_REGISTRY:-ghcr.io/fenicu}/canterlot-${n}@$(rstate "image_${n}_digest")" "compose.yaml pins ${n} by the registry digest"
done
assert_contains "${D}/publish/compose.updater.yaml" "image: \${CANTERLOT_REGISTRY:-ghcr.io/fenicu}/canterlot-updater@$(rstate image_updater_digest)" "compose.updater.yaml pins updater by the registry digest"
assert_contains "${D}/publish/compose.yaml" "canterlot ${RVER}" "compose.yaml names the release"
assert_contains "${D}/publish/compose.updater.yaml" "canterlot ${RVER}" "compose.updater.yaml names the release"
teardown_case
case_end

case_begin "inner_then_outer_checksums: SHA256SUMS of the assets, then of the whole dist"
setup_release compose-sums
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
D="$(dist_dir)"
(cd "${D}/publish" && sha256sum --quiet --strict -c SHA256SUMS) && case_ok "inner checksums verify" || case_fail "inner checksums"
assert_eq "$(awk '{print $2}' "${D}/publish/SHA256SUMS" | LC_ALL=C sort | paste -sd' ')" \
    "$(grep -vx SHA256SUMS "${D}/assets.inventory" | LC_ALL=C sort | paste -sd' ')" "inner list: every asset except itself"
(cd "${D}" && sha256sum --quiet --strict -c SHA256SUMS) && case_ok "outer checksums verify" || case_fail "outer checksums"
for f in ./publish/SHA256SUMS ./publish/compose.yaml ./publish/compose.grpc.yaml ./publish/compose.sandbox.yaml ./publish/compose.updater.yaml ./publish/env.example ./assets.inventory ./hub/bin/canterlot-hub; do
    assert_eq "$(awk -v f="${f}" '$2 == f' "${D}/SHA256SUMS" | grep -c . || true)" "1" "outer list: ${f} exactly once"
done
# Повторный прогон фазы (после прерывания) не меняет ничего, а испорченный архив не
# получает новых контрольных сумм.
J="${RDIR}/images-${RVER}.json"
cp "${D}/SHA256SUMS" "${FAKE_ROOT}/state/outer.before"
cp "${D}/publish/SHA256SUMS" "${FAKE_ROOT}/state/inner.before"
(cd "${RREPO}" && bash scripts/compose/release-assets.sh --dist "${D}" --images "${J}" --version "${RVER}") >/dev/null 2>&1 \
    && case_ok "a rerun succeeds" || case_fail "a rerun failed"
cmp -s "${D}/SHA256SUMS" "${FAKE_ROOT}/state/outer.before" && cmp -s "${D}/publish/SHA256SUMS" "${FAKE_ROOT}/state/inner.before" \
    && case_ok "a rerun changes nothing" || case_fail "a rerun changed the checksums"
echo tampered >>"${D}/publish/install.sh"
RC=0
(cd "${RREPO}" && bash scripts/compose/release-assets.sh --dist "${D}" --images "${J}" --version "${RVER}") >/dev/null 2>&1 || RC=$?
[ "${RC}" != "0" ] && case_ok "a tampered asset is refused" || case_fail "a tampered asset got new checksums"
cmp -s "${D}/SHA256SUMS" "${FAKE_ROOT}/state/outer.before" && case_ok "outer list untouched after the refusal" || case_fail "outer list rewritten over a tampered asset"
teardown_case
case_end

case_begin "missing_write_packages_scope_refuses_before_the_tag: names the scope and the command, prints no token"
for variant in none inactive-only; do
    setup_release "compose-scope-${variant}"
    echo "'gist', 'read:org', 'repo', 'read:packages'" >"${FAKE_ROOT}/state/gh-scopes"
    [ "${variant}" = none ] || : >"${FAKE_ROOT}/state/gh-second-account"
    run_release ship "${RVER}"
    assert_refused_after_checks
    assert_contains "${FAKE_ROOT}/release.out" "write:packages" "[${variant}] the scope is named"
    assert_contains "${FAKE_ROOT}/release.out" "gh auth refresh -s write:packages" "[${variant}] the command is named"
    assert_eq "$(calls_count 'gh auth status')$(calls_count 'gh api user')" "10" "[${variant}] the scope is asked for, the name is not"
    assert_no_token
    teardown_case
done
case_end

case_begin "an_unreadable_gh_user_name_refuses_before_the_tag"
setup_release compose-scope-user
: >"${FAKE_ROOT}/state/gh-user-fail"
run_release ship "${RVER}"
assert_refused_after_checks
assert_contains "${FAKE_ROOT}/release.out" "cannot read the gh user name" "the failed name lookup is named"
assert_contains "${FAKE_ROOT}/release.out" "gh api user" "the command that failed is named"
assert_eq "$(calls_count 'gh auth status')$(calls_count 'gh api user')" "11" "the scope is asked for, then the name"
assert_no_token
teardown_case
case_end

case_begin "a_continue_after_push_images_does_not_need_the_scope"
setup_release compose-scope-continue
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)" "0/done" "the release ships with the scope"
echo "'gist', 'read:org', 'repo'" >"${FAKE_ROOT}/state/gh-scopes"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)" "0/done" "--continue after push-images needs no scope"
assert_contains "${FAKE_ROOT}/release.out" "preconditions OK" "preconditions passed"
assert_eq "$(calls_count 'gh auth status')$(calls_count 'gh api user')$(calls_count 'gh auth token')" "000" "gh is not asked at all"
assert_no_token
teardown_case
case_end

case_begin "a_continue_with_the_scope_gone_still_stops_at_registry_open"
setup_release compose-scope-gone
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/model-missing"
run_release ship "${RVER}"
assert_eq "$(rres phase)" "stage-assets" "the first run pushed the images and stopped at the assets"
rm -f "${FAKE_ROOT}/state/model-missing"
echo "'gist', 'read:org', 'repo', 'read:packages'" >"${FAKE_ROOT}/state/gh-scopes"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/push-images" "the scope is checked again at the registry login"
assert_contains "${FAKE_ROOT}/release.out" "gh auth refresh -s write:packages" "the same hint as before"
assert_eq "$(calls_count 'docker local push')$(calls_count 'docker local login')$(calls_count 'gh auth token')" "000" "no login and no push"
assert_no_token
teardown_case
case_end

case_begin "scan_hit_stops_release: an agent CLI in any layer stops before the compose check and the push"
setup_release compose-scan
cutover_plan "${HAPPY_PLAN[@]}"
echo "canterlot-aio-worker:${RVER}" >"${FAKE_ROOT}/state/plant-image"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/scan" "stopped at the scan"
assert_contains "${RDIR}/scan-${RVER}.log" "node_modules/@openai/codex" "the hit is in the scan log"
assert_eq "$(calls_count 'compose-e2e')$(calls_count 'docker local push')$(calls_count 'stage ')$(calls_count 'cutover ')" "0000" "nothing checked, pushed, staged or deployed"
assert_eq "$(rstate phase_scan)" "" "the scan is not marked done: --continue scans again"
teardown_case
case_end

case_begin "compose_check_missing_harness_stops: no harness in the commit, no push"
setup_release compose-noharness
git -C "${RREPO}" rm -q scripts/compose-e2e/run.sh
git -C "${RREPO}" commit -qm "Убрать стенд compose"
attest_head
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/compose-check" "stopped at the compose check"
assert_contains "${FAKE_ROOT}/release.out" "scripts/compose-e2e/run.sh is missing" "the message names the harness"
assert_eq "$(calls_count 'docker local push')$(calls_count 'stage ')$(calls_count 'cutover ')" "000" "nothing pushed, staged or deployed"
teardown_case
setup_release compose-checkfail
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/compose-check-fail"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/compose-check" "a failed case stops"
assert_contains "${RDIR}/compose-check-${RVER}.log" "case fresh_bootstrap failed" "the harness log is kept"
[ -f "${RDIR}/compose-e2e-${RVER}.json" ] && case_ok "the report path was given" || case_fail "no report"
assert_eq "$(calls_count 'docker local push')" "0" "nothing pushed"
rm -f "${FAKE_ROOT}/state/compose-check-fail"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "--continue after a fixed check"
assert_eq "$(calls_count 'docker local build')/$(calls_count '^compose-e2e ')" "0/1" "the same images are checked again"
teardown_case
case_end

case_begin "model_image_missing_stops_stage_assets: no model image, no compose files"
setup_release compose-model
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/model-missing"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/stage-assets" "stopped at stage-assets"
assert_contains "${FAKE_ROOT}/release.out" "canterlot-speech-model:gigaam-ml2-int8" "the missing image is named"
assert_contains "${FAKE_ROOT}/release.out" "scripts/speech/publish-model-image.sh" "the publish script is named"
[ ! -e "$(dist_dir)/publish/compose.yaml" ] && [ ! -e "$(dist_dir)/assets.inventory" ] && case_ok "nothing rendered" || case_fail "rendered despite the missing model"
assert_eq "$(calls_count 'stage ')$(calls_count 'cutover ')" "00" "nothing staged or deployed"
rm -f "${FAKE_ROOT}/state/model-missing"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "--continue after the model is published"
assert_no_token
teardown_case
for side in forgejo ghcr; do
    setup_release "compose-model-${side}"
    cutover_plan "${HAPPY_PLAN[@]}"
    : >"${FAKE_ROOT}/state/model-missing-${side}"
    run_release ship "${RVER}"
    assert_eq "${RREL_RC}/$(rres phase)" "1/stage-assets" "[${side}] the model must be in both registries"
    reg="${GHCR_REG}"
    [ "${side}" = ghcr ] || reg="${FORGEJO_REG}"
    assert_contains "${FAKE_ROOT}/release.out" "${reg}/canterlot-speech-model:gigaam-ml2-int8" "[${side}] the registry is named"
    teardown_case
done
case_end

# Отправки самой версии (latest — отдельно, фаза promote).
pushes_of() { grep -c "^docker local push git.fenicu.com/fenicu/canterlot-$1:${RVER}" "${FAKE_ROOT}/state/calls.log" || true; }

case_begin "a denied push of a new package is retried exactly once"
setup_release compose-deny-once
cutover_plan "${HAPPY_PLAN[@]}"
for n in "${IMAGES[@]}"; do : >"${FAKE_ROOT}/state/push-deny-once-${n}"; done
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)" "0/done" "the release goes on after one denial per new package"
for n in "${IMAGES[@]}"; do
    assert_eq "$(pushes_of "${n}")" "2" "${n}: pushed twice"
    [ -n "$(rstate "image_${n}_digest")" ] && case_ok "${n}: digest recorded" || case_fail "${n}: no digest"
done
assert_contains "${RDIR}/push-images-${RVER}.log" "error from registry: denied" "the denial stays in the push log"
teardown_case
setup_release compose-deny-always
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/push-deny-hub"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/push-images" "a lasting denial stops"
assert_eq "$(pushes_of hub)" "2" "one retry, no more"
assert_eq "$(rstate image_hub_digest)" "" "no digest for a denied image"
teardown_case
setup_release compose-push-error
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/push-fail-hub"
run_release ship "${RVER}"
assert_eq "$(pushes_of hub)" "1" "another failure is not retried"
teardown_case
case_end

case_begin "the Forgejo user comes from CANTERLOT_FORGEJO_USER"
setup_release compose-forgejo-user
cutover_plan "${HAPPY_PLAN[@]}"
CANTERLOT_FORGEJO_USER=release-bot run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_contains "${FAKE_ROOT}/state/calls.log" "docker local login git.fenicu.com -u release-bot --password-stdin" "docker"
assert_contains "${FAKE_ROOT}/state/calls.log" "regctl registry login git.fenicu.com -u release-bot --pass-stdin" "regctl"
teardown_case
case_end

case_begin "the registry login is the gh user and every login is logged out, also when the phase fails"
setup_release compose-logout
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_contains "${FAKE_ROOT}/state/calls.log" "docker local login ghcr.io -u fixture-owner --password-stdin" "docker logs in as the gh user"
assert_contains "${FAKE_ROOT}/state/calls.log" "regctl registry login ghcr.io -u fixture-owner --pass-stdin" "regctl logs in as the gh user"
assert_contains "${FAKE_ROOT}/state/calls.log" "docker local login git.fenicu.com -u Fenicu --password-stdin" "docker logs in to Forgejo from stdin"
assert_contains "${FAKE_ROOT}/state/calls.log" "regctl registry login git.fenicu.com -u Fenicu --pass-stdin" "regctl logs in to Forgejo from stdin"
assert_eq "$(calls_count 'gh api user')" "$(( $(calls_count 'docker local login ghcr.io') + 1 ))" "the gh user is asked once in preconditions and once per GHCR login"
for host in git.fenicu.com ghcr.io; do
    LOGINS="$(calls_count "docker local login ${host}")"
    [ "${LOGINS}" -ge 1 ] && case_ok "logged in to ${host} ${LOGINS} times" || case_fail "never logged in to ${host}"
    assert_eq "$(calls_count "docker local logout ${host}")" "${LOGINS}" "as many logouts from ${host} as logins"
done
teardown_case
setup_release compose-logout-fail
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/push-fail-web"
run_release ship "${RVER}"
assert_eq "$(calls_count 'docker local login ')/$(calls_count 'docker local logout ')" "2/2" "logged out of both when the phase stops"
assert_no_token
teardown_case
case_end

case_begin "the pushed digest comes from the push itself: a tag changed before the lookup is not recorded"
setup_release compose-retag
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/retag-after-push-hub"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/push-images" "stopped in the push"
assert_eq "$(rstate image_hub_digest)" "" "the digest of the foreign manifest is not recorded"
assert_contains "${FAKE_ROOT}/release.out" "changed between the push and the lookup" "the reason is named"
assert_eq "$(calls_count 'stage ')$(calls_count 'cutover ')$(calls_count 'regctl image copy')" "000" "nothing staged, deployed or promoted"
[ ! -e "$(dist_dir)/publish/compose.yaml" ] && case_ok "no compose.yaml rendered" || case_fail "compose.yaml rendered with an unchecked digest"
teardown_case
case_end

# Тег, который уже есть в реестре без записанного digest (прерывание после push, убранное в
# сторону состояние): принять можно только ту самую проверенную сборку.
foreign_tag() {
    local ref="${2:-${FORGEJO_REG}}/canterlot-$1:${RVER}" digest
    digest="$(printf 'sha256:%064d' 8)"
    mkdir -p "${FAKE_ROOT}/state/images/registry" "${FAKE_ROOT}/state/images/manifests"
    printf '%s' "${digest}" >"${FAKE_ROOT}/state/images/registry/$(printf '%s' "${ref}" | tr '/:@' '___')"
    printf 'sha256:%064d' 6 >"${FAKE_ROOT}/state/images/manifests/${digest#sha256:}"
}

case_begin "an interrupted push is resumed by verifying the existing tag, not by pushing over it"
for store in classic containerd; do
    setup_release "compose-adopt-${store}"
    cutover_plan "${HAPPY_PLAN[@]}"
    [ "${store}" = classic ] || : >"${FAKE_ROOT}/state/containerd-store"
    : >"${FAKE_ROOT}/state/push-then-fail-hub"
    run_release ship "${RVER}"
    assert_eq "$(rres phase)/$(rstate image_hub_digest)" "push-images/" "[${store}] accepted by the registry, no digest recorded"
    rm -f "${FAKE_ROOT}/state/push-then-fail-hub"
    : >"${FAKE_ROOT}/state/calls.log"
    run_release ship "${RVER}" --continue
    assert_eq "${RREL_RC}/$(rres status)" "0/done" "[${store}] --continue succeeds"
    assert_eq "$(pushes_of hub)" "0" "[${store}] hub is not pushed again"
    assert_eq "$(pushes_of web)" "1" "[${store}] the others are pushed"
    [[ "$(rstate image_hub_digest)" =~ ^sha256:[0-9a-f]{64}$ ]] && case_ok "[${store}] the verified digest is recorded" || case_fail "[${store}] no digest"
    teardown_case
done
setup_release compose-conflict
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/push-then-fail-hub"
run_release ship "${RVER}"
rm -f "${FAKE_ROOT}/state/push-then-fail-hub"
foreign_tag hub
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/push-images" "a foreign image under the tag stops"
assert_contains "${FAKE_ROOT}/release.out" "is not the checked image" "the conflict is named"
assert_eq "$(calls_count 'docker local push')$(rstate image_hub_digest)" "0" "nothing pushed over it, nothing recorded"
teardown_case
case_end

case_begin "a tag lookup that fails is not taken for an absent tag"
setup_release compose-head-error
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/head-error-hub"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres phase)" "1/push-images" "an unreachable registry stops"
assert_eq "$(calls_count 'docker local push')" "0" "nothing pushed"
teardown_case
setup_release compose-head-denied-new
cutover_plan "${HAPPY_PLAN[@]}"
for n in "${IMAGES[@]}"; do : >"${FAKE_ROOT}/state/head-denied-${n}"; done
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)" "0/done" "a refused read of a GHCR package GitHub does not have: mirrored"
assert_contains "${FAKE_ROOT}/state/calls.log" "gh api users/fenicu/packages/container/canterlot-hub" "GitHub was asked about the package"
teardown_case
setup_release compose-head-denied-exists
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/head-denied-hub"
: >"${FAKE_ROOT}/state/package-hub"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres phase)" "1/push-images" "a refused read of an existing GHCR package stops"
assert_eq "$(calls | grep -c "^regctl image copy .*${GHCR_REG}/canterlot-hub" || true)$(rstate image_hub_mirror_digest)" "0" "nothing copied over it"
teardown_case
case_end

case_begin "a pruned local image keeps the recorded digests of the images already pushed"
setup_release compose-pruned
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/push-fail-worker"
run_release ship "${RVER}"
HUB_DIGEST="$(rstate image_hub_digest)"
rm -f "${FAKE_ROOT}/state/push-fail-worker"
ID="$(rstate image_worker_id)"
rm -f "${FAKE_ROOT}/state/images/ids/${ID#sha256:}"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres phase)" "1/push-images" "stopped"
assert_contains "${RDIR}/release-${RVER}.result" "keep " "the advice is to keep the state"
assert_not_contains "${RDIR}/release-${RVER}.result" "aside and run ship again" "no advice that throws the digests away"
assert_contains "${RDIR}/release-${RVER}.result" "next patch version" "the way out is named"
assert_eq "$(rstate image_hub_digest)" "${HUB_DIGEST}" "the recorded digest is still there"
teardown_case
case_end

# Строка контрольной суммы пропала, а файл на месте: новые списки не должны это «узаконить».
case_begin "a missing checksum line of a required asset stops stage-assets before any list is rewritten"
for victim in "canterlot-worker-${RVER}-x86_64-linux-gnu.tar.gz" "canterlot-hub-${RVER}-x86_64-linux-gnu.tar.gz" "canterlot-web-${RVER}.tar.gz" \
    "canterlot-${RVER}-x86_64-linux.tar.gz" "canterlot-csp-${RVER}.txt" install.sh; do
    for list in publish/SHA256SUMS SHA256SUMS; do
        setup_release compose-lostline
        cutover_plan "${HAPPY_PLAN[@]}"
        : >"${FAKE_ROOT}/state/model-missing"
        run_release ship "${RVER}"
        D="$(dist_dir)"
        name="${victim}"
        [ "${list}" = publish/SHA256SUMS ] || name="./publish/${victim}"
        awk -v n="${name}" '$2 != n' "${D}/${list}" >"${FAKE_ROOT}/state/list" && cp "${FAKE_ROOT}/state/list" "${D}/${list}"
        cp "${D}/SHA256SUMS" "${FAKE_ROOT}/state/outer.before"
        cp "${D}/publish/SHA256SUMS" "${FAKE_ROOT}/state/inner.before"
        rm -f "${FAKE_ROOT}/state/model-missing"
        RC=0
        (cd "${RREPO}" && bash scripts/compose/release-assets.sh --dist "${D}" --images "${RDIR}/images-${RVER}.json" --version "${RVER}") \
            >"${FAKE_ROOT}/assets.out" 2>&1 || RC=$?
        [ "${RC}" != 0 ] && case_ok "[${list} without ${victim}] refused" || case_fail "[${list} without ${victim}] accepted the omission"
        assert_contains "${FAKE_ROOT}/assets.out" "${victim}" "[${list} without ${victim}] the asset is named"
        cmp -s "${D}/SHA256SUMS" "${FAKE_ROOT}/state/outer.before" && cmp -s "${D}/publish/SHA256SUMS" "${FAKE_ROOT}/state/inner.before" \
            && [ ! -e "${D}/assets.inventory" ] && [ ! -e "${D}/publish/compose.yaml" ] \
            && case_ok "[${list} without ${victim}] nothing rewritten" || case_fail "[${list} without ${victim}] the dist was changed"
        teardown_case
    done
done
case_end

case_begin "images that cannot be pulled anonymously stop before the cutover and name the settings pages"
setup_release compose-private
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/private-ghcr-canterlot-hub"
: >"${FAKE_ROOT}/state/private-ghcr-canterlot-speech-model"
: >"${FAKE_ROOT}/state/private-forgejo-canterlot-web"
DOCKER_AUTH_CONFIG='{"auths":{"ghcr.io":{}}}' run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/stage-assets" "stopped before the cutover"
for pkg in canterlot-hub canterlot-speech-model; do
    assert_contains "${FAKE_ROOT}/release.out" "https://github.com/users/fenicu/packages/container/${pkg}/settings" "the settings page of ${pkg}"
done
assert_not_contains "${FAKE_ROOT}/release.out" "container/canterlot-web/settings" "public packages are not listed"
assert_contains "${FAKE_ROOT}/release.out" "${FORGEJO_REG}/canterlot-web@" "the closed image of the project registry is named"
assert_contains "${FAKE_ROOT}/release.out" "https://git.fenicu.com/fenicu/-/packages" "where to look on the project registry"
assert_contains "${FAKE_ROOT}/release.out" "--continue" "says how to go on"
assert_eq "$(calls_count 'stage ')$(calls_count 'cutover ')" "00" "nothing staged or deployed"
[ ! -e "$(dist_dir)/publish/compose.yaml" ] && case_ok "no compose.yaml rendered" || case_fail "rendered despite private packages"
rm -f "${FAKE_ROOT}"/state/private-* "${FAKE_ROOT}/state/anon-heads"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)" "0/done" "--continue after the visibility change"
WANT="$( for reg in "${FORGEJO_REG}" "${GHCR_REG}"; do
    for n in "${IMAGES[@]}"; do echo "${reg}/canterlot-${n}@$(rstate "image_${n}_digest")"; done
    echo "${reg}/canterlot-speech-model:gigaam-ml2-int8"; done | LC_ALL=C sort | paste -sd' ')"
assert_eq "$(LC_ALL=C sort "${FAKE_ROOT}/state/anon-heads" 2>/dev/null | paste -sd' ')" "${WANT}" "anonymous: the five recorded digests and the speech model in both registries"
teardown_case
case_end

# ---------------------------------------------------------------- два реестра
case_begin "images go to the project registry first and are mirrored to GHCR with the same digest"
setup_release compose-mirror
cutover_plan "${HAPPY_PLAN[@]}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_eq "$(calls | grep -c "^docker local push git\.fenicu\.com/.*:${RVER}" || true)/$(calls | grep -c '^docker local push ghcr' || true)" "5/0" "docker pushes only to the project registry"
for n in "${IMAGES[@]}"; do
    D="$(rstate "image_${n}_digest")"
    assert_eq "$(rstate "image_${n}_mirror_digest")" "${D}" "${n}: both digests recorded and equal"
    assert_contains "${FAKE_ROOT}/state/calls.log" "regctl image copy ${FORGEJO_REG}/canterlot-${n}@${D} ${GHCR_REG}/canterlot-${n}:${RVER}" "${n}: mirrored by digest"
done
LAST_PUSH="$(grep -n "^docker local push [^ ]*:${RVER}" "${FAKE_ROOT}/state/calls.log" | tail -1 | cut -d: -f1)"
FIRST_COPY="$(grep -n "^regctl image copy .* ${GHCR_REG}/" "${FAKE_ROOT}/state/calls.log" | head -1 | cut -d: -f1)"
[ -n "${FIRST_COPY}" ] && [ "${LAST_PUSH}" -lt "${FIRST_COPY}" ] && case_ok "all five are in the project registry before the mirror" || case_fail "mirroring started early"
assert_no_token
teardown_case
case_end

case_begin "a mirror that is not the same manifest stops, and a foreign tag there is not overwritten"
setup_release compose-mirror-wrong
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/mirror-wrong-web"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/push-images" "stopped"
assert_contains "${FAKE_ROOT}/release.out" "differs from" "the difference is named"
assert_eq "$(rstate image_web_mirror_digest)" "" "the wrong digest is not recorded"
assert_eq "$(calls_count 'stage ')$(calls_count 'cutover ')" "00" "nothing staged or deployed"
teardown_case
setup_release compose-mirror-foreign
cutover_plan "${HAPPY_PLAN[@]}"
foreign_tag hub "${GHCR_REG}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres phase)" "1/push-images" "a foreign image under the mirror tag stops"
assert_eq "$(calls | grep -c "^regctl image copy .* ${GHCR_REG}/canterlot-hub:${RVER}" || true)" "0" "it is not overwritten"
teardown_case
case_end

case_begin "a denied mirror copy is retried exactly once"
setup_release compose-mirror-deny-once
cutover_plan "${HAPPY_PLAN[@]}"
for n in "${IMAGES[@]}"; do : >"${FAKE_ROOT}/state/mirror-deny-once-${n}"; done
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)" "0/done" "one denial per new GHCR package"
assert_eq "$(calls | grep -c "^regctl image copy .* ${GHCR_REG}/canterlot-hub:${RVER}" || true)" "2" "copied twice"
teardown_case
setup_release compose-mirror-deny-always
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/mirror-deny-hub"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres phase)" "1/push-images" "a lasting denial stops"
assert_eq "$(calls | grep -c "^regctl image copy .* ${GHCR_REG}/canterlot-hub:${RVER}" || true)" "2" "one retry, no more"
teardown_case
case_end

case_begin "--continue verifies the mirror tag too, and resumes an unfinished mirror without pushing again"
setup_release compose-mirror-resume
cutover_plan "rehearse fail fail_codes=unknown" "rehearse pass" "execute done"
run_release ship "${RVER}"
printf 'sha256:%064d\n' 9 >"${FAKE_ROOT}/state/remote-digest-ghcr-worker"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres status)" "1/failed_before_cutover" "a changed mirror tag refuses"
assert_contains "${FAKE_ROOT}/release.out" "${GHCR_REG}/canterlot-worker:${RVER}" "the mirror is named"
assert_eq "$(calls_count 'cutover ')" "0" "no rehearsal, no cutover"
teardown_case
setup_release compose-mirror-partial
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/mirror-deny-worker"
run_release ship "${RVER}"
assert_eq "$(rres phase)" "push-images" "stopped in the mirror"
rm -f "${FAKE_ROOT}/state/mirror-deny-worker"
: >"${FAKE_ROOT}/state/calls.log"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "--continue succeeds"
assert_eq "$(calls_count "docker local push .*:${RVER}")" "0" "nothing pushed again"
assert_eq "$(calls | grep -c "^regctl image copy .* ${GHCR_REG}/canterlot-[a-z]*:${RVER}" || true)" "3" "only the missing mirrors"
teardown_case
case_end

case_begin "the Forgejo token comes from its file by stdin; a missing file or scope stops clearly"
setup_release compose-forgejo-scope
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/forgejo-no-package-scope"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/push-images" "a refused push stops"
assert_contains "${FAKE_ROOT}/release.out" "write:package" "the scope is named"
assert_contains "${FAKE_ROOT}/release.out" "FORGEJO_TOKEN_FILE" "and where the token comes from"
assert_no_token
rm -f "${FAKE_ROOT}/state/forgejo-no-package-scope"
: >"${FAKE_ROOT}/state/forgejo-head-denied-hub"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}/$(rres phase)" "1/push-images" "a refused read stops"
assert_contains "${RDIR}/release-${RVER}.result" "write:package" "the result names the scope"
assert_eq "$(calls_count 'gh api users/')" "0" "GitHub is not asked about the project registry"
teardown_case
setup_release compose-forgejo-nofile
cutover_plan "${HAPPY_PLAN[@]}"
FORGEJO_TOKEN_FILE="${FAKE_ROOT}/absent" run_release ship "${RVER}"
assert_eq "${RREL_RC}" "2" "no token file: refused"
assert_contains "${FAKE_ROOT}/release.out" "${FAKE_ROOT}/absent" "the path is named"
assert_eq "$(calls_count 'git tag')$(calls_count 'git push')" "00" "before the tag and the push"
teardown_case
case_end

# ---------------------------------------------------------------- compose-check и стенд e2e
harness_call() { grep '^compose-e2e ' "${FAKE_ROOT}/state/calls.log" || true; }
SKIPS="--allow-skip update_between_releases --allow-skip update_retry_after_failure --allow-skip updater_between_releases --allow-skip updater_restores_on_init_failure --allow-skip updater_no_restore_after_migrations --allow-skip updater_cross_version"
# Выпуски GitHub: «тег вид» (compose — с compose.yaml, plain — без, draft, pre).
gh_releases() {
    local spec out='[]'
    for spec in "$@"; do
        out="$(jq -c --arg tag "${spec%%:*}" --arg kind "${spec#*:}" '. + [{tag_name: $tag, draft: ($kind == "draft"), prerelease: ($kind == "pre"),
            assets: (if $kind == "plain" then [{name: "install.sh"}] else [{name: "install.sh"}, {name: "compose.yaml"}] end)}]' <<<"${out}")"
    done
    printf '%s\n' "${out}" >"${FAKE_ROOT}/state/gh-releases.json"
}
# compose.yaml прежнего выпуска: digest образов начинаются с цифры $2; hub — в трёх службах.
previous_compose() {
    local dir="${FAKE_ROOT}/state/gh-previous/$1" n i=0
    mkdir -p "${dir}"
    {
        echo 'services:'
        for n in hub web worker speech hub; do
            i=$((i + 1))
            local k=1
            [ "${n}" != web ] || k=2
            [ "${n}" != worker ] || k=3
            [ "${n}" != speech ] || k=4
            # shellcheck disable=SC2016 # подстановка compose, а не оболочки
            printf '  s%s:\n    image: ${CANTERLOT_REGISTRY:-ghcr.io/fenicu}/canterlot-%s@sha256:%s%063d\n' "${i}" "${n}" "$2" "${k}"
        done
        # shellcheck disable=SC2016 # подстановка compose, а не оболочки
        printf '  speech-model:\n    image: ${CANTERLOT_REGISTRY:-ghcr.io/fenicu}/canterlot-speech-model:${CANTERLOT_SPEECH_MODEL:-gigaam-ml2-int8}\n'
    } >"${dir}/compose.yaml"
}

# compose.updater.yaml прежнего выпуска: закреплённый updater и его SHA256SUMS.
previous_updater() {
    local dir="${FAKE_ROOT}/state/gh-previous/$1"
    mkdir -p "${dir}"
    # shellcheck disable=SC2016 # подстановка compose, а не оболочки
    printf 'services:\n  updater:\n    image: ${CANTERLOT_REGISTRY:-ghcr.io/fenicu}/canterlot-updater@%s\n' "$2" \
        >"${dir}/compose.updater.yaml"
    ( cd "${dir}" && printf '%s  compose.updater.yaml\n' "$(sha256sum compose.updater.yaml | cut -d' ' -f1)" >SHA256SUMS )
}

case_begin "compose-check on the first compose release allows exactly the update and button cases to be skipped"
for variant in none plain; do
    setup_release "compose-first-${variant}"
    cutover_plan "${HAPPY_PLAN[@]}"
    [ "${variant}" = none ] || gh_releases v1.0.0:plain v0.9.0:plain
    run_release ship "${RVER}"
    assert_eq "${RREL_RC}" "0" "[${variant}] exit 0"
    assert_contains "${FAKE_ROOT}/state/calls.log" "${SKIPS}" "[${variant}] every update case allowed to be skipped"
    assert_eq "$(harness_call | grep -c -- '--previous-images' || true)" "0" "[${variant}] no previous images"
    assert_eq "$(harness_call | grep -o -- '--allow-skip' | wc -l)" "6" "[${variant}] nothing else may be skipped"
    assert_eq "$(calls_count 'docker local pull')" "1" "[${variant}] only the model is pulled"
    teardown_case
done
case_end

case_begin "compose-check passes the images of the previous compose release, taken by the digests of its compose.yaml"
setup_release compose-previous
cutover_plan "${HAPPY_PLAN[@]}"
gh_releases v2.0.0:compose v1.0.9:draft v1.0.8:plain v1.0.7:pre v1.0.5:compose v0.9.0:compose
previous_compose v1.0.5 5
previous_compose v0.9.0 9
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
[ "${RREL_RC}" = "0" ] || tail -20 "${FAKE_ROOT}/release.out"
assert_contains "${FAKE_ROOT}/state/calls.log" "gh release download v1.0.5 " "the newest published compose release below this one"
assert_eq "$(harness_call | grep -c -- '--previous-images' || true)" "1" "previous images passed"
assert_eq "$(harness_call | grep -o -- '--allow-skip' | wc -l)" "4" "only the button cases are skipped"
assert_contains "${FAKE_ROOT}/state/calls.log" "--allow-skip updater_between_releases" "the first button case is skipped by name"
assert_eq "$(jq -r '._updater' "${FAKE_ROOT}/state/compose-e2e-previous.json" 2>/dev/null)" "false" \
    "the previous release has no updater image"
k=0
for n in hub web worker speech; do
    k=$((k + 1))
    DIGEST="$(printf 'sha256:5%063d' "${k}")"
    assert_contains "${FAKE_ROOT}/state/calls.log" "docker local pull ghcr.io/fenicu/canterlot-${n}@${DIGEST}" "${n} pulled by the released digest"
    assert_eq "$(jq -r --arg n "${n}" '.[$n].id' "${FAKE_ROOT}/state/compose-e2e-previous.json" 2>/dev/null)" \
        "sha256:$(printf '%s' "pulled ghcr.io/fenicu/canterlot-${n}@${DIGEST}" | sha256sum | cut -d' ' -f1)" "${n}: the local image id"
done
# Прежний выпуск вышел до updater: его compose.yaml не закрепляет этот образ. Стенду он
# нужен только чтобы отрендерить общий набор файлов, а старый стек его не запускает.
assert_eq "$(jq -r '.updater.id' "${FAKE_ROOT}/state/compose-e2e-previous.json" 2>/dev/null)" \
    "$(rstate image_updater_id)" "updater of the previous render is the candidate image"
assert_eq "$(calls | grep -c 'docker local pull .*canterlot-updater' || true)" "0" "no previous updater image is pulled"
teardown_case
case_end

case_begin "compose-check takes the updater image of the previous release from its compose.updater.yaml"
setup_release compose-previous-updater
cutover_plan "${HAPPY_PLAN[@]}"
gh_releases v2.0.0:compose v1.0.5:compose
previous_compose v1.0.5 5
UPD_DIGEST="sha256:$(printf '7%063d' 7)"
previous_updater v1.0.5 "${UPD_DIGEST}"
run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
[ "${RREL_RC}" = "0" ] || tail -20 "${FAKE_ROOT}/release.out"
assert_contains "${FAKE_ROOT}/state/calls.log" "gh release view v1.0.5 " "the previous release assets are listed"
assert_contains "${FAKE_ROOT}/state/calls.log" "gh release download v1.0.5 " "the updater asset of the previous release is downloaded"
assert_eq "$(jq -r '._updater' "${FAKE_ROOT}/state/compose-e2e-previous.json" 2>/dev/null)" "true" \
    "the previous release has an updater image"
assert_eq "$(harness_call | grep -o -- '--allow-skip' | wc -l)" "0" "no case may be skipped"
assert_eq "$(jq -r '.updater.digest' "${FAKE_ROOT}/state/compose-e2e-previous.json" 2>/dev/null)" \
    "${UPD_DIGEST}" "the updater digest of the previous release, not the candidate"
assert_contains "${FAKE_ROOT}/state/calls.log" "docker local pull ghcr.io/fenicu/canterlot-updater@${UPD_DIGEST}" \
    "the previous updater image is pulled by its released digest"
assert_eq "$(jq -r '.updater.id' "${FAKE_ROOT}/state/compose-e2e-previous.json" 2>/dev/null)" \
    "sha256:$(printf '%s' "pulled ghcr.io/fenicu/canterlot-updater@${UPD_DIGEST}" | sha256sum | cut -d' ' -f1)" \
    "the local image id of the previous updater"
teardown_case
case_end

case_begin "a previous updater asset without a digest may not fall back to the candidate image"
setup_release compose-previous-updater-bad
cutover_plan "${HAPPY_PLAN[@]}"
gh_releases v2.0.0:compose v1.0.5:compose
previous_compose v1.0.5 5
previous_updater v1.0.5 "canterlot-updater:latest"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/compose-check" "stopped at the compose check"
assert_contains "${FAKE_ROOT}/release.out" "does not pin the updater image by one digest" "the reason names the updater pin"
assert_eq "$(harness_call | grep -c . || true)$(calls_count 'docker local push')" "00" "[bad updater] harness not run, nothing pushed"
teardown_case
case_end

case_begin "compose-check does not take a failure to read the previous release for the first release"
for variant in api-error no-digest; do
    setup_release "compose-previous-${variant}"
    cutover_plan "${HAPPY_PLAN[@]}"
    gh_releases v1.0.0:compose
    previous_compose v1.0.0 5
    [ "${variant}" != api-error ] || : >"${FAKE_ROOT}/state/gh-api-error"
    [ "${variant}" != no-digest ] || sed -i '/canterlot-worker@/d' "${FAKE_ROOT}/state/gh-previous/v1.0.0/compose.yaml"
    run_release ship "${RVER}"
    assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/compose-check" "[${variant}] stopped"
    assert_eq "$(harness_call | grep -c . || true)$(calls_count 'docker local push')" "00" "[${variant}] harness not run, nothing pushed"
    teardown_case
done
case_end

case_begin "a denied pull of the speech model image stops compose-check and names the package"
setup_release compose-model-denied
cutover_plan "${HAPPY_PLAN[@]}"
: >"${FAKE_ROOT}/state/pull-denied-canterlot-speech-model"
run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(rres status)/$(rres phase)" "1/failed_before_cutover/compose-check" "stopped at the compose check"
assert_contains "${FAKE_ROOT}/release.out" "cannot pull ghcr.io/fenicu/canterlot-speech-model:gigaam-ml2-int8 without a login" "the reason"
assert_contains "${FAKE_ROOT}/release.out" "https://github.com/users/fenicu/packages/container/canterlot-speech-model/settings" "the settings page"
assert_eq "$(harness_call | grep -c . || true)$(calls_count 'docker local push')" "00" "harness not run, nothing pushed"
rm -f "${FAKE_ROOT}/state/pull-denied-canterlot-speech-model"
run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "--continue after the package is public"
teardown_case
case_end

case_begin "the harness runs under a gate lease with the released model repository"
setup_release compose-lease
cutover_plan "${HAPPY_PLAN[@]}"
CANTERLOT_E2E_SPEECH_MODEL_REPO=ghcr.io/other/model run_release ship "${RVER}"
assert_eq "${RREL_RC}" "0" "exit 0"
assert_contains "${FAKE_ROOT}/state/calls.log" "canterlot-worker lease run --kind gate --label compose-e2e --" "under a gate lease"
in_order "${FAKE_ROOT}/state/calls.log" "canterlot-worker lease run" "compose-e2e --images" && case_ok "the lease wraps the harness" || case_fail "harness outside the lease"
assert_eq "$(cat "${FAKE_ROOT}/state/compose-e2e-env")" "model-repo=" "an override of the model repository does not reach the harness"
teardown_case
setup_release compose-lease-held
cutover_plan "${HAPPY_PLAN[@]}"
CANTERLOT_LEASE_HELD=outer run_release ship "${RVER}"
assert_eq "${RREL_RC}/$(calls_count 'canterlot-worker lease run')" "0/0" "inside a lease no second one is taken"
teardown_case
case_end

case_begin "a missing host tool stops the release before the tag and the push"
setup_release compose-tools
cat >"${FAKE_ROOT}/hide-tool.sh" <<'HIDE'
command() { if [ "${1:-}" = -v ] && [ "${2:-}" = "${HIDE_TOOL:-}" ]; then return 1; fi; builtin command "$@"; }
HIDE
for tool in docker jq python3 node espeak-ng regctl gh; do
    BASH_ENV="${FAKE_ROOT}/hide-tool.sh" HIDE_TOOL="${tool}" run_release ship "${RVER}"
    assert_eq "${RREL_RC}" "2" "[${tool}] refused"
    assert_contains "${FAKE_ROOT}/release.out" "tools missing on this machine: ${tool}" "[${tool}] the tool is named"
    assert_eq "$(calls_count 'git tag')$(calls_count 'git push')" "00" "[${tool}] no tag, no push"
done
[ ! -e "${RDIR}/release-${RVER}.state" ] && case_ok "no state written" || case_fail "state written"
teardown_case
# После compose-check эти программы стенду уже не нужны: --continue не держится за них.
setup_release compose-tools-continue
cutover_plan "rehearse fail fail_codes=unknown" "rehearse pass" "execute done"
run_release ship "${RVER}"
cat >"${FAKE_ROOT}/hide-tool.sh" <<'HIDE'
command() { if [ "${1:-}" = -v ] && [ "${2:-}" = "${HIDE_TOOL:-}" ]; then return 1; fi; builtin command "$@"; }
HIDE
BASH_ENV="${FAKE_ROOT}/hide-tool.sh" HIDE_TOOL=espeak-ng run_release ship "${RVER}" --continue
assert_eq "${RREL_RC}" "0" "--continue past the compose check does not need espeak-ng"
teardown_case
case_end

# Настоящий publish-release.sh по dist после выпуска стенда: Forgejo — подмена curl, GitHub —
# fake-bin/gh.
setup_publish() {
    setup_release "$1"
    cutover_plan "${HAPPY_PLAN[@]}"
    run_release ship "${RVER}"
    assert_eq "${RREL_RC}" "0" "the fixture release is done"
    cp "${REPO_ROOT}/scripts/publish-release.sh" "${RREPO}/scripts/publish-release.real.sh"
    echo fixture-forgejo-token >"${FAKE_ROOT}/forgejo-token"
    git -C "${RREPO}" rev-parse HEAD >"${FAKE_ROOT}/state/gh-sha"
    mkdir -p "${FAKE_ROOT}/state/forgejo"
    cat >"${FAKE_ROOT}/fake-bin/curl" <<'FAKECURL'
#!/usr/bin/env bash
# Forgejo выпуска: файлы лежат в state/forgejo.
store="${FAKE_ROOT}/state/forgejo"
printf '%s\n' "$*" >>"${FAKE_ROOT}/state/curl-argv"
url="" out="" file="" authorized=no
# Заголовок — строкой или файлом (-H @файл), как у настоящего curl.
header() {
    local line="$1"
    if [[ "${line}" == @* ]]; then
        [ "$(stat -c %a "${line#@}")" = 600 ] || echo "mode of ${line#@}" >>"${FAKE_ROOT}/state/curl-bad-mode"
        line="$(cat "${line#@}")"
    fi
    [ "${line}" != "Authorization: token fixture-forgejo-token" ] || authorized=yes
}
while (($#)); do
    case "$1" in
        -o) out="$2"; shift ;;
        -F) file="${2#attachment=@}"; shift ;;
        -H) header "$2"; shift ;;
        -X | -d) shift ;;
        -*) ;;
        *) url="$1" ;;
    esac
    shift
done
echo "forgejo ${url}" >>"${FAKE_ROOT}/state/calls.log"
[ "${authorized}" = yes ] || { echo "fake-forgejo: 401 for ${url}" >&2; exit 22; }
case "${url}" in
    */releases/tags/*)
        for f in "${store}"/*; do
            [ -e "${f}" ] && printf '{"name":"%s","browser_download_url":"https://forge.test/dl/%s"}\n' "${f##*/}" "${f##*/}"
        done | jq -s '{id: 1, assets: .}'
        ;;
    */assets\?name=*)
        # state/forgejo-fail-after — после стольких загрузок соединение рвётся.
        if [ -f "${FAKE_ROOT}/state/forgejo-fail-after" ] && [ "$(find "${store}" -type f | wc -l)" -ge "$(cat "${FAKE_ROOT}/state/forgejo-fail-after")" ]; then
            echo "fake-forgejo: upload interrupted" >&2
            exit 22
        fi
        cp "${file}" "${store}/${url##*name=}"
        ;;
    https://forge.test/dl/*) cp "${store}/${url##*/}" "${out}" ;;
    */push_mirrors-sync) ;;
    *) echo "fake-forgejo: unknown ${url}" >&2; exit 22 ;;
esac
FAKECURL
    chmod +x "${FAKE_ROOT}/fake-bin/curl"
    : >"${FAKE_ROOT}/state/calls.log"
}
run_publish() {
    PUB_RC=0
    (cd "${RREPO}" && FORGEJO_API=https://forge.test/api FORGEJO_TOKEN_FILE="${FAKE_ROOT}/forgejo-token" CANTERLOT_DIST_ROOT="${RDIR}/dist" \
        CANTERLOT_GITHUB_REPO=fixture/canterlot bash ${PUB_BASH_FLAGS:+"${PUB_BASH_FLAGS}"} scripts/publish-release.real.sh "v${RVER}") >"${FAKE_ROOT}/publish.out" 2>&1 || PUB_RC=$?
}

case_begin "publish-release.sh uploads exactly the inventory and verifies the remote content on resume"
setup_publish publish-inventory
D="$(dist_dir)"
echo stray >"${D}/publish/stray.txt"
run_publish
assert_eq "${PUB_RC}" "0" "exit 0"
[ "${PUB_RC}" = "0" ] || tail -20 "${FAKE_ROOT}/publish.out"
WANT="$(LC_ALL=C sort "${D}/assets.inventory" | paste -sd' ')"
assert_eq "$(find "${FAKE_ROOT}/state/forgejo" -type f -printf '%f\n' | LC_ALL=C sort | paste -sd' ')" "${WANT}" "Forgejo: exactly the inventory, no stray file"
assert_eq "$(find "${FAKE_ROOT}/state/gh-release" -type f -printf '%f\n' | LC_ALL=C sort | paste -sd' ')" "${WANT}" "GitHub: exactly the inventory"
: >"${FAKE_ROOT}/state/calls.log"
run_publish
assert_eq "${PUB_RC}" "0" "resume: identical content is accepted"
assert_eq "$(calls_count 'gh release upload')$(calls_count 'assets?name=')" "00" "resume: nothing uploaded again"
echo other >"${FAKE_ROOT}/state/forgejo/compose.yaml"
run_publish
[ "${PUB_RC}" != "0" ] && case_ok "a differing asset on Forgejo refuses" || case_fail "a differing Forgejo asset was accepted by name"
assert_contains "${FAKE_ROOT}/publish.out" "compose.yaml" "the asset is named"
cp "${D}/publish/compose.yaml" "${FAKE_ROOT}/state/forgejo/compose.yaml"
echo other >"${FAKE_ROOT}/state/gh-release/env.example"
run_publish
[ "${PUB_RC}" != "0" ] && case_ok "a differing asset on GitHub refuses" || case_fail "a differing GitHub asset was accepted by name"
assert_contains "${FAKE_ROOT}/publish.out" "env.example" "the asset is named"
teardown_case
case_end

case_begin "the Forgejo token never reaches a command line, an xtrace or a left-over file"
setup_publish publish-token
PUB_BASH_FLAGS=-x run_publish
assert_eq "${PUB_RC}" "0" "exit 0, every Forgejo request carried the token"
[ "${PUB_RC}" = "0" ] || tail -20 "${FAKE_ROOT}/publish.out"
assert_not_contains "${FAKE_ROOT}/publish.out" "fixture-forgejo-token" "the token is in no output, even under bash -x"
# Второй прогон скачивает уже опубликованное: и там токен не в аргументах и не в выводе.
PUB_BASH_FLAGS=-x run_publish
assert_eq "${PUB_RC}" "0" "resume: exit 0"
assert_not_contains "${FAKE_ROOT}/publish.out" "fixture-forgejo-token" "resume: the token is in no output"
[ -s "${FAKE_ROOT}/state/curl-argv" ] && case_ok "curl calls recorded" || case_fail "no curl call recorded"
assert_not_contains "${FAKE_ROOT}/state/curl-argv" "fixture-forgejo-token" "the token is on no curl command line"
[ ! -e "${FAKE_ROOT}/state/curl-bad-mode" ] && case_ok "the header file is 0600" || case_fail "header file mode"
assert_eq "$(grep -rl fixture-forgejo-token "${TMPDIR}" 2>/dev/null || true)" "" "no copy of the token is left behind"
teardown_case
case_end

# Загрузка оборвалась на середине: повтор сверяет уже лежащее, досылает недостающее и
# останавливается на файле с другим содержимым.
case_begin "an interrupted partial upload is resumed: published files compared, missing uploaded, different bytes stop"
for service in forgejo gh; do
    for outcome in resume differs; do
        setup_publish "publish-partial-${service}-${outcome}"
        D="$(dist_dir)"
        store="${FAKE_ROOT}/state/forgejo"
        [ "${service}" = forgejo ] || store="${FAKE_ROOT}/state/gh-release"
        echo 3 >"${FAKE_ROOT}/state/${service}-fail-after"
        run_publish
        [ "${PUB_RC}" != "0" ] && case_ok "[${service}/${outcome}] the interrupted publication fails" || case_fail "[${service}/${outcome}] interrupted run succeeded"
        mapfile -t HAD < <(find "${store}" -type f -printf '%f\n' | LC_ALL=C sort)
        assert_eq "${#HAD[@]}" "3" "[${service}/${outcome}] three assets stored before the break"
        TOTAL="$(wc -l <"${D}/assets.inventory")"
        rm -f "${FAKE_ROOT}/state/${service}-fail-after"
        [ "${outcome}" = resume ] || printf 'cut' >"${store}/${HAD[1]}"
        : >"${FAKE_ROOT}/state/calls.log"
        run_publish
        if [ "${service}" = forgejo ]; then
            uploads="$(calls_count 'assets?name=')"
            compared() { calls_count "forgejo https://forge.test/dl/$1\$"; }
        else
            uploads="$(calls_count 'gh release upload')"
            compared() { calls_count "gh release download .*--pattern $1 "; }
        fi
        if [ "${outcome}" = resume ]; then
            assert_eq "${PUB_RC}" "0" "[${service}] resume: exit 0"
            for name in "${HAD[@]}"; do
                assert_eq "$(compared "${name}")" "1" "[${service}] ${name}: compared, not trusted by name"
            done
            assert_eq "${uploads}" "$((TOTAL - 3))" "[${service}] only the missing ones uploaded"
            while read -r f; do
                cmp -s "${D}/publish/${f}" "${store}/${f}" || case_fail "[${service}] ${f} differs after the resume"
            done <"${D}/assets.inventory"
        else
            [ "${PUB_RC}" != "0" ] && case_ok "[${service}] different bytes stop the publication" || case_fail "[${service}] different bytes accepted"
            assert_contains "${FAKE_ROOT}/publish.out" "${HAD[1]}" "[${service}] the differing asset is named"
            assert_eq "${uploads}" "0" "[${service}] nothing uploaded after the difference"
            assert_eq "$(cat "${store}/${HAD[1]}")" "cut" "[${service}] the published asset is not replaced"
        fi
        teardown_case
    done
done
case_end

case_begin "publish-release.sh refuses a dist without the asset inventory"
setup_publish publish-noinventory
rm -f "$(dist_dir)/assets.inventory"
(cd "$(dist_dir)" && { grep -v ' \./assets\.inventory$' SHA256SUMS >SHA256SUMS.new || true; } && mv SHA256SUMS.new SHA256SUMS)
run_publish
[ "${PUB_RC}" != "0" ] && case_ok "refused" || case_fail "published without an inventory"
assert_contains "${FAKE_ROOT}/publish.out" "assets.inventory" "the missing file is named"
assert_eq "$(calls_count forgejo)" "0" "nothing sent"
teardown_case
case_end

printf 'release harness: %s passed, %s failed (cumulative)\n' "${PASS_COUNT}" "${FAIL_COUNT}"
[ "${FAIL_COUNT}" = "0" ]
