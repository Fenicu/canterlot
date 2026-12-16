#!/usr/bin/env bash
# Только ветка --fast контейнера и запуск с обработкой результата у раннера.
# Вместо Docker и scripts/check.sh — локальные подмены, без git, базы и сборки.
set -euo pipefail
export LC_ALL=C
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
src=$(mktemp -d)
trap 'rm -rf -- "$src"' EXIT
mkdir "$src/scripts"
export src fast_head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa fast_base=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb

sed -n '/^# --- быстрый прогон:/,/^fi$/p' scripts/gate/in-container.sh >"$src/fast"
sed -n '/^die() /p; /^gate_code=0/,$p' scripts/gate/runner-fast.sh >"$src/runner"
[[ -s "$src/fast" ]] && grep -qx 'gate_code=0' "$src/runner" || exit 1
cat >"$src/scripts/check.sh" <<'EOF'
cat "$input"
exit "$status"
EOF
cat >"$src/stub" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$1" == create ]]; then
    if [[ "$scenario" == create ]]; then echo 'create failed' >&2; exit 125; fi
    exit 0
fi
[[ "$1" == start ]]
case "$scenario" in
    start) echo 'container startup failed' >&2; exit 125 ;;
    interrupted) cp "$input" "$out/check.log"; exit 137 ;;
    partial) cp "$input" "$out/check.log"; echo "head=$fast_head" >"$out/result.txt"; exit 1 ;;
    missing|link)
        printf 'head=%s\nbase=%s\nexit=0\n' "$fast_head" "$fast_base" >"$out/result.txt"
        if [[ "$scenario" == link ]]; then ln -s "$input" "$out/check.log"; fi
        exit 0 ;;
esac
phase() { :; }
phase_done() { :; }
fast=1 started=$SECONDS
source "$src/fast"
EOF
chmod +x "$src/stub"

failed=0
fail() { printf 'FAIL %s: %s\n' "$scenario" "$*" >&2; failed=1; }
run() {
    export scenario=$1 status=$2 input=$src/$1.log out=$src/$1
    mkdir "$out"
    output=$src/$1.stdout
    local rc=0
    (
        export sha=$fast_head sha12=${fast_head:0:12} base=$fast_base name=fixture image=fixture docker_cmd=$src/stub CANTERLOT_RUNNER_NAME=fixture
        bash -euo pipefail -c 'run_args=(); log() { echo "$*"; }; source "$src/runner"'
    ) >"$output" 2>&1 || rc=$?
    if [[ $rc != "$status" ]]; then head -n 3 "$output" >&2; fail "exit $rc, expected $status"; fi
}

# Ровно последние 80 строк, в том числе два одинаковых сообщения подряд.
{
    printf 'fixture: %03d\n' {1..98}
    printf 'fixture: same\nfixture: same\n'
} >"$src/success.log"
run success 0
cmp "$input" "$out/check.log" || fail 'changed log'
grep -qx 'runner=fixture' "$out/result.txt" || fail 'missing runner'
grep '^fixture:' "$output" >"$src/printed" || fail 'missing tail'
printf 'fast output fixture (success): %s lines, %s bytes of check.log\n' "$(wc -l <"$src/printed")" "$(wc -c <"$src/printed")"
tail -n 80 "$input" | cmp - "$src/printed" || fail 'wrong tail'

# Линт дописывает свои 80 строк после nextest, длиннее уведомления хаба.
{
    echo '        FAIL [   0.028s] (1/2) fixture tests::broken'
    echo "    thread 'tests::broken' panicked at src/lib.rs:1:2:"
    echo '    expected blue, got red'
    echo '--- линт упал ---'
    printf 'lint: %0100d\n' {1..79}
    echo 'error: lint failed'
} >"$src/concurrent.log"
run concurrent 3
cmp "$input" "$out/check.log" || fail 'changed failure log'
grep -qx 'exit=3' "$out/result.txt" || fail 'lost exit'
grep -E '^(lint:|error: lint failed)' "$output" >"$src/printed" || fail 'missing lint tail'
headers=$(grep -c 'FAIL .*tests::broken' "$output" || true)
printf 'fast output fixture (concurrent): %s lint lines, %s nextest headers\n' "$(wc -l <"$src/printed")" "$headers"
tail -n 80 "$input" | cmp - "$src/printed" || fail 'wrong lint tail'
[[ $headers == 1 ]] || fail 'lost or repeated nextest header'
tail -c 8192 "$output" >"$src/message"
for marker in 'FAIL [' 'tests::broken' 'panicked at' 'expected blue, got red' 'error: lint failed'; do
    grep -qF "$marker" "$src/message" || fail "missing $marker"
done

# nextest повторяет подробности после Summary. Второе падение из сводки
# должно поместиться целиком, даже если у тестов одинаковые строки ошибки.
finding() {
    echo "        FAIL [   0.028s] ($1/3) fixture tests::$2"
    printf '  stdout ───\n\n    running 1 test\n  stderr ───\n\n'
    echo "    thread 'tests::$2' panicked at src/lib.rs:1:2:"
    printf '    assertion failed\n      left: blue\n     right: %s\n' "$3"
}
{
    finding 1 first red
    echo '     Summary [   0.105s] 3 tests run: 1 passed, 2 failed'
    echo '        SLOW [   0.060s] (2/3) fixture tests::slow'
    finding 1 first red
    finding 3 second green
    echo 'error: test run failed'
    echo '--- линт упал ---'
    tail -n 80 "$src/concurrent.log"
} >"$src/summary.log"
run summary 3
cmp "$input" "$out/check.log" || fail 'changed nextest log'
tail -c 8192 "$output" >"$src/message"
for marker in '(1/3) fixture tests::first' "thread 'tests::first'" 'right: red' \
    '(3/3) fixture tests::second' "thread 'tests::second'" 'right: green' 'error: lint failed'; do
    [[ $(grep -cF "$marker" "$src/message") == 1 ]] || fail "lost or repeated $marker"
done
[[ $(grep -cF 'left: blue' "$output") == 2 ]] || fail 'lost shared context'

for case_name in short interrupted partial; do
    printf 'error: repeated\nerror: repeated' >"$src/$case_name.log"
    run "$case_name" 1
    [[ $(grep -c 'error: repeated' "$output") == 2 ]] || fail 'wrong count in short log'
    cmp "$input" "$out/check.log" || fail 'changed short log'
    if [[ $case_name != short ]]; then grep -q 'result.txt' "$output" || fail 'missing validation error'; fi
done
for case_name in missing link; do
    echo 'do not print' >"$src/$case_name.log"
    run "$case_name" 1
    grep -q 'check.log' "$output" || fail 'missing log error'
    if grep -q 'do not print' "$output"; then fail 'followed link'; fi
done
for case_name in create start; do
    run "$case_name" 1
    for marker in failed 125 result.txt; do
        grep -qF "$marker" "$output" || fail "missing $marker"
    done
done
exit "$failed"
