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

python3 -B -c 'import ast, pathlib, sys
for path in sys.argv[1:]:
    ast.parse(pathlib.Path(path).read_text(), path)' "$here"/*.py

echo "test-list: ok"
