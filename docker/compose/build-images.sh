#!/usr/bin/env bash
# Собирает локальные образы compose-установки из dist выпуска и пишет images.json.
#
#   docker/compose/build-images.sh [--prefix canterlot-aio] [--out images.json] [--no-speech]
#                                  <dist-dir> <version>
#
# Образы: <prefix>-hub, <prefix>-web, <prefix>-worker, <prefix>-speech и <prefix>-updater
# с тегом <version>.
# images.json: { "<имя>": { "id": "sha256:…" } } — id локальных образов; digest реестра
# дописывает фаза публикации. Контекст каждого образа собирает build-context.sh (только
# разрешённые файлы), Dockerfile берётся из docker/compose/<имя>/. Базовые образы
# закреплены по digest в самих Dockerfile. Тестовые сборки берут префикс aio-test.
set -euo pipefail
export LC_ALL=C

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
prefix=canterlot-aio
images_out=images.json
speech=1
args=()
while (($#)); do
    case "$1" in
        --prefix) prefix=${2:?}; shift ;;
        --out) images_out=${2:?}; shift ;;
        --no-speech) speech=0 ;;
        -h | --help) sed -n '2,12p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        -*) echo "build-images: unknown option $1" >&2; exit 2 ;;
        *) args+=("$1") ;;
    esac
    shift
done
((${#args[@]} == 2)) || { echo "usage: build-images.sh [options] <dist-dir> <version>" >&2; exit 2; }
dist=${args[0]}
version=${args[1]}
die() {
    printf 'build-images: %s\n' "$*" >&2
    exit 1
}
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version must be X.Y.Z, got '$version'"
[[ "$prefix" =~ ^[a-z0-9][a-z0-9._-]*$ ]] || die "invalid prefix '$prefix'"
command -v docker >/dev/null || die "docker is not available"

names=(hub web worker updater)
context_args=()
if ((speech)); then
    names+=(speech)
else
    context_args+=(--no-speech)
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/canterlot-aio-context.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
bash "$repo/docker/compose/build-context.sh" "${context_args[@]}" "$dist" "$work/context"

revision=""
if [[ -f "$dist/RELEASE" ]]; then
    revision=$(sed -n 's/^source=//p' "$dist/RELEASE")
fi

json='{}'
for name in "${names[@]}"; do
    tag="$prefix-$name:$version"
    printf '\n==> %s\n' "$tag"
    docker build \
        --file "$repo/docker/compose/$name/Dockerfile" \
        --tag "$tag" \
        --label "org.opencontainers.image.title=canterlot-$name" \
        --label "org.opencontainers.image.version=$version" \
        --label "org.opencontainers.image.source=https://github.com/fenicu/canterlot" \
        --label "org.opencontainers.image.revision=$revision" \
        "$work/context/$name"
    id=$(docker image inspect --format '{{.Id}}' "$tag")
    [[ "$id" =~ ^sha256:[0-9a-f]{64}$ ]] || die "unexpected image id for $tag: $id"
    json=$(jq --arg name "$name" --arg id "$id" '.[$name] = { id: $id }' <<<"$json")
done
printf '%s\n' "$json" >"$images_out.tmp"
mv "$images_out.tmp" "$images_out"
printf '\nbuild-images: %s\n' "$images_out"
for name in "${names[@]}"; do
    docker image inspect --format "  $prefix-$name:$version {{.Id}} {{.Size}}" "$prefix-$name:$version"
done
