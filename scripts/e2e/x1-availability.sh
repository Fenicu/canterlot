#!/usr/bin/env bash
# Из корня: bash scripts/e2e/x1-availability.sh test
set -euo pipefail
umask 077
here=scripts/e2e/x1-availability
uv=$(command -v uv)
python=("$uv" run --offline --no-cache --no-project --no-config --python /usr/bin/python3 python -B -E -S)
if [[ $* == test ]]; then
    source scripts/e2e/fixture.sh
    fixture_init availability 1.78.1 96f3b4955a691110bcaa38ad2e38bfcc7ce1a82b "$(git rev-parse HEAD)"
    printf 'observer fixture: %s\n' "$E2E_ROOT"
    trap 'printf "%s\n" "$?" >"$E2E_ROOT/results/exit"' EXIT
    printf '%s\n' 'bash scripts/e2e/x1-availability.sh test' >"$E2E_ROOT/inputs/command"
    printf '%s\n' 'synthetic sockets and traces only; product not running' >"$E2E_ROOT/inputs/scope"
    sha256sum "$here.sh" "$here"/*.py >"$E2E_ROOT/inputs/files.sha256"
    env -i PATH="${uv%/*}:/usr/bin:/bin" HOME="$E2E_ROOT/home" TMPDIR="$E2E_ROOT/tmp" \
        "${python[@]}" "$here/test_availability.py" "$E2E_ROOT"
else
    exec "${python[@]}" "$here/availability.py" "$@"
fi
