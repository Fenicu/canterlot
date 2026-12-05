#!/usr/bin/env bash
# Дешёвая проверка сквозного стенда без docker: имена случаев (их называет выпуск в --case и
# --allow-skip), отказ на неизвестном имени и разбор всех файлов Python.
set -euo pipefail
export LC_ALL=C

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

expected="fresh_bootstrap
signin_link
proxy_ok_worker_egress_blocked
turn_claude
turn_codex
turn_opencode
turn_pi
isolated_accept
codex_read_only_refused
dictation_live_and_final
worker_restart_mid_turn
compose_down_with_hub
restart_keeps_logins
uid_change
offline_first_start
partial_loss_hub_etc
partial_loss_pg_secret
origin_change
update_between_releases
update_retry_after_failure"

fail() {
    echo "test-list: $*" >&2
    exit 1
}

listed=$("$here/run.sh" --list)
[[ "$listed" == "$expected" ]] || fail "case list changed:
$(diff <(echo "$expected") <(echo "$listed") || true)"

status=0
"$here/run.sh" --images /dev/null --report /dev/null --case no_such_case >/dev/null 2>&1 || status=$?
[[ "$status" == 2 ]] || fail "an unknown case must exit 2, got $status"

# Случаи обновления: по схемам прежнего выпуска и кандидата выбирается, есть ли миграция;
# «неприменимо» успеху прогона не мешает, а пропуск — только разрешённый по имени.
PYTHONPATH="$here" python3 -B -c '
import checks

assert checks.update_migrates(159, 160) is True
assert checks.update_migrates(160, 160) is False
try:
    checks.update_migrates(160, 159)
except checks.Failure as error:
    assert "160" in str(error) and "159" in str(error), str(error)
else:
    raise AssertionError("a downgrade of the schema was accepted")

def ok(status, allowed=()):
    return checks.report_ok([{"name": "a", "status": "passed"}, {"name": "b", "status": status}], allowed)

assert ok("passed") and ok("not_applicable") and ok("skipped", ["b"])
assert not ok("skipped") and not ok("skipped", ["a"]) and not ok("failed", ["b"])
' || fail "the update decision or the report verdict is wrong"

# build-dist.sh: справка и отказ от непустого каталога наступают до аренды и сборки.
help=$("$here/build-dist.sh" --help) || fail "build-dist.sh --help failed"
[[ "$help" == *"build-dist.sh <out-dir>"* ]] || fail "build-dist.sh --help shows no usage:
$help"
busy=$(mktemp -d "${TMPDIR:-/tmp}/aio-test-list.XXXXXX")
trap 'rm -rf -- "$busy"' EXIT
touch "$busy/keep"
status=0
said=$("$here/build-dist.sh" "$busy" 2>&1) || status=$?
[[ "$status" == 1 && "$said" == *"is not empty"* ]] || fail "a non-empty out dir must be refused, got $status: $said"
[[ "$(ls -A "$busy")" == keep ]] || fail "build-dist.sh touched the refused directory"

python3 -B -c 'import ast, pathlib, sys
for path in sys.argv[1:]:
    ast.parse(pathlib.Path(path).read_text(), path)' "$here"/*.py

echo "test-list: ok"
