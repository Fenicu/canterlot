#!/usr/bin/env bash
# Из корня: bash scripts/e2e/observer.sh. Самопроверка стенда, не гейт.
set -euo pipefail
source scripts/e2e/fixture.sh
umask 077
product=96f3b4955a691110bcaa38ad2e38bfcc7ce1a82b
fixture_init observer 1.78.1 "$product" "$(git rev-parse HEAD)"
printf 'observer fixture: %s\n' "$E2E_ROOT"
trap 'printf "%s\n" "$?" >"$E2E_ROOT/results/exit"' EXIT
trap 'echo "fixture setup failed" >&2; exit 2' ERR
printf '%s\n' 'bash scripts/e2e/observer.sh' >"$E2E_ROOT/inputs/command"
printf '%s\n' 'offline synthetic jobs, import and reader; no carrier, hub or gate' >"$E2E_ROOT/inputs/scope"
git show "$product:scripts/deploy/changed.sh" >"$E2E_ROOT/inputs/changed.sh"
cp scripts/e2e/observer{,-test}.py "$E2E_ROOT/inputs/"
uv=$(command -v uv)
cd "$E2E_ROOT"
sha256sum inputs/* >sender/inputs.sha256
trap - ERR
# Запуск вне рабочей копии. Три коммита образца воспроизводимы и не используют
# настройки автора, шаблоны, сетевые зависимости или кэш пользователя.
fixed='2000-01-01T00:00:00Z'
env -i PATH=/usr/bin:/bin HOME="$PWD/home" TMPDIR="$PWD/tmp" GIT_CONFIG_NOSYSTEM=1 \
    GIT_AUTHOR_DATE="$fixed" GIT_COMMITTER_DATE="$fixed" \
    "$uv" run --offline --no-config --no-project --python /usr/bin/python3 \
    python -B -S inputs/observer-test.py
