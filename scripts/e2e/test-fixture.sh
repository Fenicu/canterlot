#!/usr/bin/env bash
# Из корня: bash scripts/e2e/test-fixture.sh. Нужны Bash, Git, curl и Python 3.
# Проверяем только стенд: версия продукта — входной параметр, его код не запускается.
set -euo pipefail
source scripts/e2e/fixture.sh

product=96f3b4955a691110bcaa38ad2e38bfcc7ce1a82b
tests=$(git rev-parse HEAD)

# Отказ до отправки и до создания каталогов с неверной идентичностью.
rc=0
fixture_init m1 1.78.1 HEAD "$tests" 2>/dev/null || rc=$?
[[ $rc == 2 && ! -v E2E_ROOT ]]
for port in 0 65536 '8080@host.invalid'; do
    rc=0
    fixture_url "$port" 2>/dev/null || rc=$?
    [[ $rc == 2 ]]
done

run_case() {
    fixture_init m1 1.78.1 "$product" "$tests"
    printf '%s: %s\n' "$1" "$E2E_ROOT"
    [[ $E2E_ROOT == /tmp/e2e.???????? && $E2E_ROLE == m1 ]]
    for dir in home tmp db repo journal inputs sender receiver results; do
        [[ -d $E2E_ROOT/$dir ]]
    done
    grep -Fxq "product_sha=$product" "$E2E_ROOT/inputs/identity"
    grep -Fxq "test_sha=$tests" "$E2E_ROOT/inputs/identity"
    printf '%s\n' "$1" >"$E2E_ROOT/inputs/mode"
    printf '%s\n' 'bash scripts/e2e/test-fixture.sh' >"$E2E_ROOT/inputs/command"
    printf '%s\n' 'loopback HTTP receiver only; no product' >"$E2E_ROOT/inputs/scope"

    env -i PATH="$PATH" HOME="$E2E_ROOT/home" TMPDIR="$E2E_ROOT/tmp" \
        E2E_ROOT="$E2E_ROOT" E2E_ROLE="$E2E_ROLE" python3 -I -S - "$1" <<'PY'
import os, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

root = Path(os.environ["E2E_ROOT"])
broken = sys.argv[1] == "broken"
requests = root / "receiver/requests.log"
receipt = root / "receiver/control"

class Receiver(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass  # Пишем только метод и путь, без показаний системных часов.

    def do_GET(self):
        line = f"{self.command} {self.path}\n"
        with requests.open("a") as log:
            log.write(line)
        # Даже без квитанции клиент видит успех. Журнал входа остаётся независимым.
        if self.path.startswith("/control/") and not broken:
            with receipt.open("a") as log:
                log.write(line)
        self.send_response(204)
        self.end_headers()

server = ThreadingHTTPServer(("127.0.0.1", 0), Receiver)
threading.Thread(target=server.serve_forever, daemon=True).start()
try:
    done = subprocess.run(["bash", "-eu", "-c", '''
        source scripts/e2e/fixture.sh
        fixture_probe "$1" || exit $?
        curl -q --noproxy '*' -fsS -m 5 "$E2E_URL/sample"
    ''', "consumer", str(server.server_address[1])], capture_output=True, text=True)
finally:
    server.shutdown()
    server.server_close()

(root / "results/stderr").write_text(done.stderr)
(root / "results/exit").write_text(f"{done.returncode}\n")
expected = f"GET /control/m1/{root.name}\n"
assert (root / "sender/status").read_text() == "204\n"
assert done.returncode == (2 if broken else 0), done
if broken:
    assert "fixture setup: receiver record mismatch" in done.stderr, done
    assert not receipt.exists()
else:
    assert receipt.read_text() == expected
observed = requests.read_text()
assert observed == expected + ("" if broken else "GET /sample\n"), observed
print(f"HTTP 204, exit={done.returncode}, receipt={receipt.exists()}, requests={observed.splitlines()}")
PY
}

run_case healthy
first=$E2E_ROOT
run_case broken
[[ $first != "$E2E_ROOT" ]]
