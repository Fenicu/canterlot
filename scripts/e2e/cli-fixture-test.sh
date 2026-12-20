#!/usr/bin/env bash
# Из корня: bash scripts/e2e/cli-fixture-test.sh /path/to/opencode 2.6.3
set -euo pipefail
run=(bash scripts/e2e/cli-fixture.sh "$1" "$2")
"${run[@]}" control
rc=0
"${run[@]}" wrong-id || rc=$?
if [[ $rc != 1 ]]; then
    echo "expected a receiver mismatch (1), got $rc" >&2
    exit 2
fi
"${run[@]}" queue
"${run[@]}" manual
