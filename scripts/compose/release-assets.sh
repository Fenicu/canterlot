#!/usr/bin/env bash
# Дополняет dist выпуска compose-файлами, закреплёнными по digest реестра, и составляет
# список файлов публикации. Зовёт его фаза stage-assets в scripts/release.sh.
#
#   scripts/compose/release-assets.sh --dist DIR --images images.json --version X.Y.Z
#
# В DIR/publish кладутся compose.yaml, compose.grpc.yaml, compose.sandbox.yaml,
# compose.updater.yaml и env.example; DIR/assets.inventory — по одному имени файла выпуска на строку, ровно их
# загружает scripts/publish-release.sh. Контрольные суммы переписываются по порядку:
# сначала внутренние (DIR/publish/SHA256SUMS — все файлы выпуска), потом внешние
# (DIR/SHA256SUMS — весь dist). Новые суммы получают только перечисленные здесь файлы:
# остальные до этого сверяются с прежними, а у архивов, install.sh и CSP строки обязаны
# быть в обоих списках, поэтому испорченный или неполный dist не «узаконивается».
# Повторный запуск (после прерывания тоже) даёт тот же результат.
set -euo pipefail
export LC_ALL=C

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
compose=(compose.yaml compose.grpc.yaml compose.sandbox.yaml compose.updater.yaml env.example)

usage() {
    echo "usage: release-assets.sh --dist DIR --images images.json --version X.Y.Z" >&2
    exit 2
}
die() {
    printf 'release-assets: %s\n' "$*" >&2
    exit 1
}

dist=""
images=""
version=""
while (($#)); do
    case "$1" in
        --dist) dist=${2:?}; shift ;;
        --images) images=${2:?}; shift ;;
        --version) version=${2:?}; shift ;;
        *) usage ;;
    esac
    shift
done
[[ -n "$dist" && -n "$images" && -n "$version" ]] || usage
[[ -f "$dist/SHA256SUMS" && -f "$dist/publish/SHA256SUMS" ]] || die "$dist is not a built dist (no SHA256SUMS)"
out=$dist/publish

# Обязательные файлы выпуска должны иметь строку в обоих списках. Сверка по списку не
# замечает пропавшей строки, а новые списки узаконили бы пропуск.
listed() { awk -v n="$1" '$2 == n { found = 1 } END { exit !found }' "$2"; }
for name in install.sh "canterlot-csp-$version.txt" "canterlot-$version-x86_64-linux.tar.gz" \
    "canterlot-hub-$version-x86_64-linux-gnu.tar.gz" "canterlot-worker-$version-x86_64-linux-gnu.tar.gz" \
    "canterlot-web-$version.tar.gz"; do
    listed "$name" "$out/SHA256SUMS" || die "$out/SHA256SUMS has no line for $name"
    listed "./publish/$name" "$dist/SHA256SUMS" || die "$dist/SHA256SUMS has no line for ./publish/$name"
done

work=$(mktemp -d "${TMPDIR:-/tmp}/canterlot-release-assets.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
bash "$repo/scripts/compose/render.sh" --images "$images" --out "$work/render" --release --version "$version" >/dev/null

# Прежние строки списков без тех, что сейчас будут заменены.
inner_skip=$(printf '%s\n' "${compose[@]}")
outer_skip=$(printf './publish/%s\n' "${compose[@]}" SHA256SUMS && printf './assets.inventory\n')
keep() {
    awk -v list="$1" 'BEGIN { n = split(list, s, "\n"); for (i = 1; i <= n; i++) skip[s[i]] = 1 } !($2 in skip)' "$2"
}
keep "$inner_skip" "$out/SHA256SUMS" >"$work/inner"
keep "$outer_skip" "$dist/SHA256SUMS" >"$work/outer"
(cd "$out" && sha256sum --quiet --strict -c "$work/inner") || die "$out does not match its SHA256SUMS"
(cd "$dist" && sha256sum --quiet --strict -c "$work/outer") || die "$dist does not match its SHA256SUMS"

for file in "${compose[@]}"; do
    install -m 0644 "$work/render/$file" "$out/$file"
done
(cd "$out" && sha256sum -- "${compose[@]}") >>"$work/inner"
# Список выпуска: всё из внутренних сумм и сам их файл.
{ awk '{print $2}' "$work/inner" && echo SHA256SUMS; } | sort -u >"$work/inventory"
cp "$work/inner" "$out/SHA256SUMS.new"
mv "$out/SHA256SUMS.new" "$out/SHA256SUMS"
cp "$work/inventory" "$dist/assets.inventory.new"
mv "$dist/assets.inventory.new" "$dist/assets.inventory"
(cd "$dist" && sha256sum -- "${compose[@]/#/./publish/}" ./publish/SHA256SUMS ./assets.inventory) >>"$work/outer"
cp "$work/outer" "$dist/SHA256SUMS.new"
mv "$dist/SHA256SUMS.new" "$dist/SHA256SUMS"

(cd "$out" && sha256sum --quiet --strict -c SHA256SUMS) || die "$out/SHA256SUMS does not verify"
(cd "$dist" && sha256sum --quiet --strict -c SHA256SUMS) || die "$dist/SHA256SUMS does not verify"
printf 'release-assets: %s assets listed in %s\n' "$(wc -l <"$dist/assets.inventory")" "$dist/assets.inventory"
