#!/usr/bin/env bash
# Рендерит compose-файлы выпуска из docker/compose/templates: подставляет образы, версию
# и предел памяти службы речи. Пишет compose.yaml, compose.grpc.yaml,
# compose.sandbox.yaml, compose.updater.yaml и env.example в пустой каталог.
#
#   scripts/compose/render.sh --images images.json --out DIR [--release] [--version X.Y.Z]
#                             [--registry ghcr.io/fenicu] [--speech-model-repo REPO]
#
# images.json — вывод docker/compose/build-images.sh: { "<имя>": { "id": "sha256:…" } }
# для hub, web, worker, speech и updater; после публикации у каждого образа ещё "digest".
# Без --release образы ссылаются на локальные id (проверки и e2e до публикации), с
# --release — на `${CANTERLOT_REGISTRY:-<registry>}/canterlot-<имя>@<digest>`: реестр
# выбирается при запуске, digest одинаков во всех реестрах выпуска. Образ модели диктовки
# идёт по тегу модели: `<repo>:${CANTERLOT_SPEECH_MODEL:-gigaam-ml2-int8}`, где repo —
# canterlot-speech-model того же реестра или --speech-model-repo.
set -euo pipefail
export LC_ALL=C

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
templates="$repo/docker/compose/templates"
# Базовый образ PostgreSQL — только по digest; тег для человека.
postgres_image="postgres:18.6-trixie@sha256:e3d24f6906d0760bf4da0dae872415391ededefad23fd471c47dc53b0ddf3c42"
default_model="gigaam-ml2-int8"
names=(hub web worker speech updater)

usage() {
    sed -n '2,13p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' >&2
    exit 2
}
die() {
    printf 'render: %s\n' "$*" >&2
    exit 1
}

images=""
out=""
release=0
version=""
registry="ghcr.io/fenicu"
model_repo=""
while (($#)); do
    case "$1" in
        --images) images=${2:?}; shift ;;
        --out) out=${2:?}; shift ;;
        --release) release=1 ;;
        --version) version=${2:?}; shift ;;
        --registry) registry=${2:?}; shift ;;
        --speech-model-repo) model_repo=${2:?}; shift ;;
        -h | --help) usage ;;
        *) usage ;;
    esac
    shift
done
[[ -n "$images" && -n "$out" ]] || usage
[[ -f "$images" ]] || die "no images file $images"
if [[ -n "$version" && ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    die "version must be X.Y.Z, got '$version'"
fi
if [[ -e "$out" ]] && [[ -n "$(ls -A "$out")" ]]; then
    die "output directory $out is not empty"
fi
for value in "$registry" "${model_repo:-$registry}"; do
    [[ "$value" =~ ^[a-z0-9][a-z0-9._/:-]*$ ]] || die "invalid image repository '$value'"
done

# Реестр в файле выпуска — переменная compose со значением по умолчанию.
if ((release)); then
    prefix="\${CANTERLOT_REGISTRY:-$registry}"
else
    prefix=$registry
fi
model_repo=${model_repo:-$prefix/canterlot-speech-model}

declare -A ref
for name in "${names[@]}"; do
    if ((release)); then
        field=digest
    else
        field=id
    fi
    value=$(jq -r --arg name "$name" --arg field "$field" '.[$name][$field] // empty' "$images") \
        || die "cannot read $images"
    [[ -n "$value" ]] || die "image $name has no $field in $images"
    [[ "$value" =~ ^sha256:[0-9a-f]{64}$ ]] || die "image $name: $field is not sha256:<hex>: $value"
    if ((release)); then
        ref[$name]="$prefix/canterlot-$name@$value"
    else
        ref[$name]=$value
    fi
done

# Предел памяти службы речи — из speech-models.json образа speech (модель по умолчанию).
mem_limit=3g
models_file="$repo/docker/compose/speech/speech-models.json"
if [[ -f "$models_file" ]]; then
    mem_limit=$(jq -r '.default as $d | .models[] | select(.id == $d) | .mem_limit' "$models_file")
    [[ "$mem_limit" =~ ^[0-9]+[kmg]$ ]] || die "speech-models.json: invalid mem_limit '$mem_limit'"
fi

label=${version:-local build}
mkdir -p "$out"
for file in compose.yaml compose.grpc.yaml compose.sandbox.yaml compose.updater.yaml env.example; do
    sed \
        -e "s|@IMAGE_HUB@|${ref[hub]}|g" \
        -e "s|@IMAGE_WEB@|${ref[web]}|g" \
        -e "s|@IMAGE_WORKER@|${ref[worker]}|g" \
        -e "s|@IMAGE_SPEECH@|${ref[speech]}|g" \
        -e "s|@IMAGE_UPDATER@|${ref[updater]}|g" \
        -e "s|@IMAGE_SPEECH_MODEL@|$model_repo:\${CANTERLOT_SPEECH_MODEL:-$default_model}|g" \
        -e "s|@IMAGE_POSTGRES@|$postgres_image|g" \
        -e "s|@SPEECH_MEM_LIMIT@|$mem_limit|g" \
        -e "s|@VERSION@|$label|g" \
        "$templates/$file" >"$out/$file"
    if grep -n '@[A-Z_]*@' "$out/$file" >&2; then
        die "unfilled placeholder in $file"
    fi
done
printf 'render: %s (%s)\n' "$out" "$( ((release)) && echo release || echo local)"
