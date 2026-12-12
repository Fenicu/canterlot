#!/usr/bin/env bash
# Дешёвая проверка сквозного стенда: имена случаев (их называет выпуск в --case и
# --allow-skip), отказ на неизвестном имени и разбор всех файлов Python. Публичную
# проекцию артефактов для серверов от 65534 проверяет test-public-assets.py: его
# HTTP-часть идёт только при доступном docker и образе проверки.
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
update_retry_after_failure
updater_between_releases
updater_restores_on_init_failure
updater_no_restore_after_migrations
updater_cross_version"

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

# Схема после подстроенного отказа: ожидаемая миграция выбирается до прогона, а не по
# фактическому результату. Равные схемы — не ошибка, а отсутствие миграции.
assert checks.check_target_schema(False, 180, 180, 180, "test") is None
assert checks.check_target_schema(True, 180, 181, 181, "test") is None
for args, why in (
    ((True, 180, 180, 180), "the expected migration did not run"),
    ((False, 180, 181, 181), "the schema changed without a migration"),
    ((True, 180, 181, 180), "the candidate is"),
):
    try:
        checks.check_target_schema(*args, "test")
    except checks.Failure as error:
        assert why in str(error), str(error)
    else:
        raise AssertionError(f"an invalid target schema was accepted: {args}")

assert checks.check_no_backup_change([], None, [], None, "test") is None
assert checks.check_no_backup_change(["pre-1.dump"], "{}\n", ["pre-1.dump"], "{}\n", "test") is None
for args in (([], None, ["pre-1.dump"], None), ([], None, [], "{}\n")):
    try:
        checks.check_no_backup_change(*args, "test")
    except checks.Failure:
        pass
    else:
        raise AssertionError(f"a backup change without a migration was accepted: {args}")

assert checks.check_bootstrap_proof("bootstrap output\n" + checks.BOOTSTRAP_OK_MARKER + "\n", "test") is None
try:
    checks.check_bootstrap_proof("bootstrap failed at worker: io_error", "test")
except checks.Failure as error:
    assert checks.BOOTSTRAP_OK_MARKER in str(error), str(error)
else:
    raise AssertionError("a missing bootstrap proof was accepted")

# Доказательство читается у нового контейнера init: старый с той же меткой не годится.
class Done:
    def __init__(self, stdout=""):
        self.stdout, self.stderr, self.returncode = stdout, "", 0

def fake_run(args, **kwargs):
    if args[1:3] == ["ps", "-aq"]:
        return Done("old\nnew\n")
    if args[1] == "inspect":
        return Done("2026-01-01T00:00:00Z\n" if args[-1] == "old" else "2026-01-01T00:00:01Z\n")
    if args[1] == "logs":
        return Done("old log\n" if args[2] == "old" else "new log\n")
    raise AssertionError(args)

class Stack:
    project = "test-project"

original_run = checks.d.run
checks.d.run = fake_run
try:
    assert checks.fresh_init_logs(Stack(), "old") == "new log\n"
    try:
        checks.fresh_init_logs(Stack(), "new")
    except checks.Failure:
        pass
    else:
        raise AssertionError("the reused init container was accepted as the failed target")
finally:
    checks.d.run = original_run

def ok(status, allowed=()):
    return checks.report_ok([{"name": "a", "status": "passed"}, {"name": "b", "status": status}], allowed)

assert ok("passed") and ok("not_applicable") and ok("skipped", ["b"])
assert not ok("skipped") and not ok("skipped", ["a"]) and not ok("failed", ["b"])

# Версии выпусков: канонические, кандидат строго новее; подстроенные отказы цели меняют
# только нужную строку и пересчитывают SHA256SUMS.
assert checks.version_key("1.70.1") < checks.version_key("v1.70.2")
assert checks.next_version("1.70.9") == "1.70.10"
try:
    checks.version_key("v1.2")
except checks.Failure:
    pass
else:
    raise AssertionError("a short version was accepted")

import os, pathlib, subprocess, tempfile
assert checks.AFTER_MIGRATIONS_COMMAND == checks.AFTER_MIGRATIONS_SHELL.replace("$", "$$")
assert "$$?" in checks.AFTER_MIGRATIONS_COMMAND
with tempfile.TemporaryDirectory() as tmp:
    root = pathlib.Path(tmp)
    for name in checks.RELEASE_FILES:
        (root / name).write_text(f"# canterlot 1.70.2: test\nservices: {{}}\n")
    (root / "compose.yaml").write_text(
        "# canterlot 1.70.2: test\n"
        "services:\n  init:\n    environment:\n"
        "      CANTERLOT_RELEASE_CHECK: ${CANTERLOT_RELEASE_CHECK:-on}\n")
    checks.break_before_migrations(root)
    text = (root / "compose.yaml").read_text()
    assert "CANTERLOT_RELEASE_CHECK: maybe" in text, text
    (root / "compose.yaml").write_text(
        "# canterlot 1.70.2: test\n"
        "services:\n  init:\n    command: [\"canterlot-hub\", \"bootstrap\", \"run\"]\n")
    checks.break_after_migrations(root)
    text = (root / "compose.yaml").read_text()
    assert checks.BOOTSTRAP_OK_MARKER in text, text
    assert checks.AFTER_MIGRATIONS_COMMAND in text, text
    # Оболочка печатает метку только после успешного bootstrap и сразу падает кодом 1;
    # при отказе самого bootstrap метки нет, а его код выхода сохраняется.
    bindir = root / "bin"
    bindir.mkdir()
    hub = bindir / "canterlot-hub"
    hub.write_text("#!/bin/sh\nexit 0\n")
    hub.chmod(0o755)
    env = {**os.environ, "PATH": f"{bindir}:/usr/bin:/bin"}
    done = subprocess.run(["sh", "-c", checks.AFTER_MIGRATIONS_SHELL], env=env,
                          capture_output=True, text=True)
    assert done.returncode == 1, done
    assert done.stdout.count(checks.BOOTSTRAP_OK_MARKER) == 1, done
    hub.write_text("#!/bin/sh\nexit 7\n")
    done = subprocess.run(["sh", "-c", checks.AFTER_MIGRATIONS_SHELL], env=env,
                          capture_output=True, text=True)
    assert done.returncode == 7, done
    assert checks.BOOTSTRAP_OK_MARKER not in done.stdout + done.stderr, done
    sums = (root / "SHA256SUMS").read_text()
    assert checks.header_version(root / "compose.yaml") == "1.70.2"
    assert "  compose.yaml\n" in sums and "compose.updater.yaml" in sums, sums
' || fail "the update decision or the report verdict is wrong"

# Локальный сервер выпусков: API последнего выпуска, файл выпуска и переключение latest.
python3 -B -c '
import importlib.util, json, pathlib, sys, tempfile, threading, urllib.error, urllib.request
spec = importlib.util.spec_from_file_location("release_server", pathlib.Path(sys.argv[1]) / "release-server.py")
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
module.Handler.log_message = lambda *args, **kwargs: None
with tempfile.TemporaryDirectory() as tmp:
    root = pathlib.Path(tmp)
    for tag in ("v1.0.0", "v1.0.1"):
        (root / tag).mkdir()
        (root / tag / "compose.yaml").write_text("# canterlot " + tag[1:] + ": test\n")
        (root / tag / "SHA256SUMS").write_text("00  compose.yaml\n")
    server = module.ThreadingHTTPServer(("127.0.0.1", 0), module.Handler)
    server.root = str(root)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_address[1]}"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    latest = json.load(opener.open(base + "/repos/o/r/releases/latest"))
    assert latest["tag_name"] == "v1.0.1", latest
    assert [a["name"] for a in latest["assets"]] == ["SHA256SUMS", "compose.yaml"], latest
    body = opener.open(base + "/o/r/releases/download/v1.0.1/compose.yaml").read().decode()
    assert "1.0.1" in body, body
    for bad in ("/o/r/releases/download/v1.0.1/..", "/o/r/releases/download/v9.9.9/compose.yaml"):
        try:
            opener.open(base + bad)
        except urllib.error.HTTPError as error:
            assert error.code == 404, (bad, error.code)
        else:
            raise AssertionError(f"{bad} was served")
    (root / "latest").write_text("v1.0.0\n")
    latest = json.load(opener.open(base + "/repos/o/r/releases/latest"))
    assert latest["tag_name"] == "v1.0.0", latest
    server.shutdown()
    server.server_close()
' "$here" || fail "the local release server answers wrong"

# umask 077 у вызывающей оболочки не должен делать архивы npm, latest и файлы выпуска
# приватными для серверов от 65534. Здесь же проверяются свежий и прогретый каталоги.
python3 -B "$here/test-public-assets.py" -q || fail "the e2e servers cannot read public assets"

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

# build-release-pair.sh: справка и отказ от непустого каталога наступают до сборки.
help=$("$here/build-release-pair.sh" --help) || fail "build-release-pair.sh --help failed"
[[ "$help" == *"build-release-pair.sh <out-dir>"* ]] || fail "build-release-pair.sh --help shows no usage:
$help"
status=0
said=$("$here/build-release-pair.sh" "$busy" 2>&1) || status=$?
[[ "$status" == 1 && "$said" == *"is not empty"* ]] || fail "a non-empty out dir must be refused, got $status: $said"
[[ "$(ls -A "$busy")" == keep ]] || fail "build-release-pair.sh touched the refused directory"

python3 -B "$here/test-parallel.py" || fail "the parallel mode decisions are wrong"

python3 -B -c 'import ast, pathlib, sys
for path in sys.argv[1:]:
    ast.parse(pathlib.Path(path).read_text(), path)' "$here"/*.py

echo "test-list: ok"
