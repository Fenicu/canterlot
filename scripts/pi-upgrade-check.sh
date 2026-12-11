#!/usr/bin/env bash
# Проверка обновления Pi: поставить выпуск пакета во временный префикс npm,
# переписать фикстуры stage-0 во временный каталог, сравнить их с закоммиченными
# и прогнать живой набор pi-live.
#
#   scripts/pi-upgrade-check.sh [<версия>|latest]
#
# latest — `npm view @earendil-works/pi-coding-agent version`. Установка идёт с
# --prefix во временный каталог, поэтому ~/.pi/ и глобальный префикс npm не
# меняются. Код выхода: 0 — живые тесты прошли, фикстуры не изменились;
# 2 — живые тесты прошли, фикстуры изменились; 1 — ошибка или упавшие тесты.
set -euo pipefail

source ~/.cargo/env 2>/dev/null || true

usage() {
    echo 'Использование: scripts/pi-upgrade-check.sh [<версия>|latest]' >&2
}

if (($# > 1)); then
    usage
    exit 1
fi

package="@earendil-works/pi-coding-agent"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

# Временный каталог создаёт mktemp; уборка трогает только его точный путь и
# только если путь не пуст и лежит в том же временном корне. Корень всегда
# короткий: длинный TMPDIR ломает сокет стенда (SUN_LEN), а каталог внутри
# домашнего каталога владельца даёт Pi прочитать его CLAUDE.md при поиске вверх.
tmp_base=/tmp
tmp_root=""
cleanup() {
    local dir=${tmp_root:-}
    if [ -z "$dir" ] || [ ! -d "$dir" ]; then
        return
    fi
    case "$dir" in
        "$tmp_base"/pi-upgrade.*) rm -rf -- "$dir" ;;
        *) echo "refusing to remove unexpected path: $dir" >&2 ;;
    esac
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
tmp_root="$(mktemp -d "$tmp_base/pi-upgrade.XXXXXX")"
mkdir -p "$tmp_root/tmp"
# Стенд создаёт временные каталоги через TempDir: короткий TMPDIR держит путь
# сокета в пределе SUN_LEN и не уводит поиск контекстных файлов Pi в HOME.
export TMPDIR="$tmp_root/tmp"

case "${1:-latest}" in
    latest | "") version="$(npm view "$package" version)" ;;
    *) version="$1" ;;
esac
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$ ]]; then
    echo "bad version: ${version:-<empty>}" >&2
    exit 1
fi

prefix="$tmp_root/prefix"
mkdir -p "$prefix"
echo "installing $package@$version into $prefix"
npm_config_cache="$tmp_root/npm-cache" \
    npm install --prefix "$prefix" --no-save --no-package-lock --no-audit --no-fund \
    --loglevel=error "$package@$version"

executable="$prefix/node_modules/.bin/pi"
manifest="$prefix/node_modules/$package/package.json"
if [ ! -x "$executable" ] || [ ! -f "$manifest" ]; then
    echo "installed package is missing $executable" >&2
    exit 1
fi
installed="$(node -e 'process.stdout.write(require(process.argv[1]).version)' "$manifest")"
echo "installed: $installed"

fixtures="$tmp_root/fixtures"
mkdir -p "$fixtures"
echo "recording fixtures with pi $installed"
if ! CANTERLOT_PI_RECORD=1 \
    CANTERLOT_PI_EXECUTABLE="$executable" \
    CANTERLOT_PI_FIXTURE_DIR="$fixtures" \
    cargo test -p canterlot-worker --features pi-live --test it pi_record -- \
    --ignored --test-threads=1; then
    echo "verdict: pi $installed: fixture recording failed"
    exit 1
fi

# Сравнение идёт по нормализованному JSONL: ids, метки времени, пути, порты
# заглушки и длительности в контракт не входят.
changed="$(
    python3 - "$root/docs/stage0/evidence/pi" "$fixtures" <<'PY'
import difflib
import json
import re
import sys
from pathlib import Path

committed = Path(sys.argv[1])
recorded = Path(sys.argv[2])

uuid_re = re.compile(
    r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-"
    r"[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"
)
iso_re = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}[-:]\d{2}[-:]\d{2}[-.:]\d{3}Z")
port_re = re.compile(r"\b(127\.0\.0\.1|localhost):\d+\b")
bash_log_re = re.compile(r"pi-bash-[0-9a-f]+\.log\b")
wall_time_re = re.compile(r"Wall time \d+\.\d+ seconds")
request_id_re = re.compile(r"^c\d+$")
entry_id_re = re.compile(r"^[0-9a-f]{8}$")

number_keys = {
    "timestamp",
    "durationMs",
    "wall_time_seconds",
    "estimatedTokensAfter",
}


def normalise_text(text):
    # Закрытие открытого confirm зависит от гонки ответа и abort: текст результата
    # бывает «Blocked by test» или «Operation aborted», ошибка хода — двух видов.
    for value, tag in (
        ("Operation aborted", "<closed>"),
        ("Blocked by test", "<closed>"),
        ("This operation was aborted", "<aborted>"),
        ("Request aborted", "<aborted>"),
    ):
        text = text.replace(value, tag)
    text = uuid_re.sub("<uuid>", text)
    text = iso_re.sub("<timestamp>", text)
    text = port_re.sub(lambda match: match.group(1) + ":<port>", text)
    text = bash_log_re.sub("pi-bash-<id>.log", text)
    text = wall_time_re.sub("Wall time <duration> seconds", text)
    return text


def normalise(value, key=None, entry=False):
    if isinstance(value, dict):
        # Записи сессии Pi нумеруются случайным 8-hex id: он меняется от прогона
        # к прогону, поэтому внутри `entry_appended` сравниваются только поля.
        appended = value.get("type") == "entry_appended"
        return {
            name: normalise(item, name, entry or (appended and name == "entry"))
            for name, item in value.items()
            # 1.9 добавил в системную подсказку раздел `model` с выбранной моделью.
            # Это не часть RPC-контракта и меняется вместе с моделью стенда.
            if not (key == "sections" and name == "model")
        }
    if isinstance(value, list):
        return [normalise(item, key, entry) for item in value]
    if isinstance(value, str):
        if entry and key in ("id", "parentId", "targetId") and entry_id_re.match(value):
            return "<entry-id>"
        if key == "id" and request_id_re.match(value):
            return "<request-id>"
        if key == "firstKeptEntryId":
            return "<entry-id>"
        return normalise_text(value)
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if key in number_keys:
            return "<number>"
        return value
    return value


def normalise_file(path):
    lines = []
    # Только \n: splitlines() режет и по U+2028/U+2029 внутри строки кадра.
    text = path.read_text()
    if text.endswith("\n"):
        text = text[:-1]
    for raw in text.split("\n") if text else []:
        marker = ""
        body = raw
        if body.startswith("> "):
            marker = "> "
            body = body[2:]
        try:
            value = json.loads(body)
        except json.JSONDecodeError:
            lines.append(marker + normalise_text(body))
        else:
            # Промежуточные кадры хода инструмента приходят по таймеру: их число и
            # накопленный вывод зависят от скорости машины. Итог несёт tool_execution_end.
            if isinstance(value, dict) and value.get("type") == "tool_execution_update":
                continue
            lines.append(
                marker + json.dumps(normalise(value), ensure_ascii=False, sort_keys=True)
            )
    return lines


names = sorted(
    {path.name for path in committed.glob("*.jsonl")}
    | {path.name for path in recorded.glob("*.jsonl")}
)
for name in names:
    first = committed / name
    second = recorded / name
    if not first.is_file() or not second.is_file():
        print(name)
        print(f"only one side exists: {name}", file=sys.stderr)
        continue
    before = normalise_file(first)
    after = normalise_file(second)
    if before != after:
        print(name)
        diff = difflib.unified_diff(
            before,
            after,
            fromfile=f"committed/{name}",
            tofile=f"recorded/{name}",
            lineterm="",
            n=1,
        )
        print("\n".join(diff), file=sys.stderr)
PY
)"

fixtures_changed=0
if [ -n "$changed" ]; then
    fixtures_changed=1
    echo "fixtures changed:"
    printf '%s\n' "$changed" | sed 's/^/  /'
else
    echo "fixtures identical"
fi

echo "running pi-live with pi $installed"
# Проба лимитов Kimi читает настоящий вход владельца и ходит в сеть. Проверка
# обновления не должна касаться ни того, ни другого: её стенд — временный HOME.
live=0
if ! CANTERLOT_PI_EXECUTABLE="$executable" \
    cargo test -p canterlot-worker --features pi-live --test it pi_live -- \
    --ignored --test-threads=1 --skip kimi_usage_probe_reads_two_windows_from_the_real_pi; then
    live=1
fi

if ((live)); then
    echo "verdict: pi $installed: live tests failed"
    exit 1
fi
if ((fixtures_changed)); then
    echo "verdict: pi $installed: live tests passed, fixtures changed"
    exit 2
fi
echo "verdict: pi $installed: live tests passed, fixtures identical"
exit 0
