#!/usr/bin/env bash
# Два выпуска из этой рабочей копии для сквозной проверки обновления по кнопке.
#
#   scripts/compose-e2e/build-release-pair.sh <out-dir> [--prefix e2e536]
#
# Первый выпуск — текущая рабочая копия (версия из Cargo.toml). Второй — её копия с
# версией на патч выше и одной безвредной миграцией: у обновления появляется точка
# невозврата, как у настоящего выпуска. Сборка — только build-dist.sh и build-images.sh,
# ничего не публикуется и не коммитится.
#
# Пишет в <out-dir>: dist-1, dist-2, images-1.json, images-2.json и versions
# (две строки: версии выпусков). <out-dir> не должен существовать или должен быть пуст.
set -euo pipefail
export LC_ALL=C

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../.." && pwd)
die() {
    printf 'build-release-pair: %s\n' "$*" >&2
    exit 1
}

out=""
prefix="e2e536"
while (($#)); do
    case "$1" in
        --prefix) prefix=${2:?}; shift ;;
        -h | --help) sed -n '2,14p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        -*) die "unknown option $1" ;;
        *) [[ -z $out ]] || die "one output directory expected"; out=$1 ;;
    esac
    shift
done
[[ -n $out ]] || die "usage: build-release-pair.sh <out-dir>"
[[ "$prefix" =~ ^[a-z0-9][a-z0-9._-]*$ ]] || die "invalid prefix '$prefix'"
out=$(realpath -m -- "$out")
if [[ -e "$out" ]]; then
    [[ -d "$out" ]] || die "$out is not a directory"
    [[ -z "$(ls -A "$out")" ]] || die "output directory $out is not empty"
fi
mkdir -p "$out"

v1=$(sed -n 's/^version = "\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)"$/\1/p' "$repo/Cargo.toml" | head -n1)
[[ -n $v1 ]] || die "no workspace version in Cargo.toml"
v2=$(python3 - "$v1" <<'EOF'
import re, sys
major, minor, patch = (int(part) for part in sys.argv[1].split("."))
print(f"{major}.{minor}.{patch + 1}")
EOF
)
[[ "$v2" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "cannot bump $v1"

# Копия рабочей копии в отдельном worktree: версия меняется только здесь, коллекция
# ветки остаётся нетронутой. `git worktree add` даёт настоящий .git для build-dist.sh.
src2="$out/src2"
cleanup() {
    git -C "$repo" worktree remove --force "$src2" >/dev/null 2>&1 || true
    git -C "$repo" worktree prune >/dev/null 2>&1 || true
}
trap cleanup EXIT
git -C "$repo" worktree add --detach "$src2" HEAD >/dev/null
rsync -a --delete \
    --exclude '/.git' --exclude '/target' --exclude '/web/node_modules' \
    --exclude '/web/build' --exclude '/.superpowers' \
    "$repo/" "$src2/"

python3 - "$src2/Cargo.toml" "$v1" "$v2" <<'EOF'
import pathlib, sys
path, old, new = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
text = path.read_text()
needle = f'version = "{old}"'
if text.count(needle) < 1:
    raise SystemExit(f"Cargo.toml has no {needle}")
path.write_text(text.replace(needle, f'version = "{new}"', 1))
EOF
# Cargo.lock держит версии пакетов рабочей области: с --locked он обязан сойтись.
(
    cd "$src2"
    cargo update --workspace --offline >/dev/null 2>&1 || cargo update --workspace >/dev/null
)
migrations="$src2/crates/canterlot-hub/migrations"
last=$(for path in "$migrations"/*.sql; do basename "$path"; done | cut -d_ -f1 | sort -n | tail -n1)
next=$(printf '%04d' "$((10#$last + 1))")
cat >"$migrations/${next}_e2e_update_marker.sql" <<'SQL'
-- Миграция сквозной проверки обновления: у выпуска должна быть точка невозврата.
create table e2e_update_marker (
    id integer primary key
);
SQL

CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$repo/target}
export CARGO_TARGET_DIR
bash "$here/build-dist.sh" "$out/dist-1"
# Второй dist собирается из копии: версия и миграция живут только в её Cargo.toml и
# migrations, а build-dist.sh берёт исходники из своего каталога.
bash "$src2/scripts/compose-e2e/build-dist.sh" "$out/dist-2"
bash "$repo/docker/compose/build-images.sh" --prefix "$prefix-1" --out "$out/images-1.json" "$out/dist-1" "$v1"
bash "$repo/docker/compose/build-images.sh" --prefix "$prefix-2" --out "$out/images-2.json" "$out/dist-2" "$v2"
printf '%s\n%s\n' "$v1" "$v2" >"$out/versions"
printf 'build-release-pair: %s (%s -> %s)\n' "$out" "$v1" "$v2"
