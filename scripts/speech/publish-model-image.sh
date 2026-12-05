#!/usr/bin/env bash
# Образ canterlot-speech-model:<id> с пакетом модели диктовки. Собирается один раз на
# версию модели из готового пакета (export-gigaam.py, затем quantize-gigaam-cpu.py);
# выпуски Canterlot экспорт не повторяют.
#
#   scripts/speech/publish-model-image.sh --package <каталог> --local <тег>
#   scripts/speech/publish-model-image.sh --package <каталог> --push
#
# --local только собирает и помечает образ. --push собирает, отправляет
# git.fenicu.com/fenicu/canterlot-speech-model:<id> и копирует тот же манифест по digest в
# ghcr.io/fenicu/canterlot-speech-model:<id>; запускает его оператор под своей уже
# выполненной авторизацией docker в обоих реестрах (regctl берёт её оттуда же) — скрипт в
# реестры не входит.
#
# id берётся из docker/compose/speech/speech-models.json, и манифест пакета обязан
# совпадать с записанным там sha256: этот же файл образ speech сверяет при запуске.
# SPEECH_MODELS_JSON — другой список, только для тестов.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
image_dir=$repo/docker/compose/speech/model-image
list=${SPEECH_MODELS_JSON:-$repo/docker/compose/speech/speech-models.json}
registry_image=git.fenicu.com/fenicu/canterlot-speech-model
mirror_image=ghcr.io/fenicu/canterlot-speech-model

usage() {
    echo "usage: publish-model-image.sh --package <dir> (--local <tag> | --push)" >&2
    exit 2
}
die() {
    echo "publish-model-image: $*" >&2
    exit 1
}

package=""
tag=""
push=0
while (($#)); do
    case $1 in
        --package) (($# >= 2)) || usage; package=$2; shift 2 ;;
        --local) (($# >= 2)) || usage; tag=$2; shift 2 ;;
        --push) push=1; shift ;;
        *) usage ;;
    esac
done
[[ -n "$package" ]] || usage
# Ровно один режим: отправка в реестр никогда не подразумевается.
if ((push)); then
    [[ -z "$tag" ]] || usage
else
    [[ -n "$tag" ]] || usage
fi

id=$(jq -er .default "$list") || die "no default model in $list"
expected=$(jq -er --arg id "$id" '.models[] | select(.id == $id) | .manifest_sha256' "$list") \
    || die "no manifest sha256 for $id in $list"
# Веса GigaAM под MIT: образ без текста лицензии не публикуется.
license=$image_dir/GIGAAM-LICENSE
[[ -s "$license" ]] || die "no license text: $license"
manifest=$package/manifest.json
[[ -f "$manifest" ]] || die "no manifest.json in $package"
actual=$(sha256sum "$manifest" | cut -d' ' -f1)
[[ "$actual" == "$expected" ]] \
    || die "manifest sha256 is $actual, speech-models.json expects $expected for $id"

context=$(mktemp -d "${TMPDIR:-/tmp}/canterlot-speech-model.XXXXXX")
trap 'rm -rf -- "$context"' EXIT
mkdir "$context/model"
cp "$image_dir/Dockerfile" "$image_dir/copy-model.sh" "$license" "$context/"

# Только манифест и перечисленные в нём файлы, каждый со сверенным sha256: отчёты
# экспорта и прочее из каталога пакета не публикуются.
files=$(jq -er '.files | to_entries[] | "\(.value)  \(.key)"' "$manifest") \
    || die "manifest.json lists no files"
while read -r _ name; do
    [[ "$name" != */* && "$name" != .* ]] || die "unsafe file name in manifest.json: $name"
done <<<"$files"
(cd "$package" && sha256sum --quiet -c - <<<"$files") >&2 \
    || die "package files differ from manifest.json"
while read -r _ name; do
    # Жёсткая ссылка не копирует 1,5 ГБ; на другой файловой системе — копия.
    cp -l -- "$package/$name" "$context/model/$name" 2>/dev/null \
        || cp -- "$package/$name" "$context/model/$name"
done <<<"$files"
cp -- "$manifest" "$context/model/manifest.json"

# Без regctl образ остался бы только в первом реестре.
((!push)) || command -v regctl >/dev/null || die "regctl is not installed: it copies the pushed image to $mirror_image"
((push)) && tag=$registry_image:$id
docker build --platform linux/amd64 --build-arg "MODEL_ID=$id" -t "$tag" "$context"
if ((push)); then
    docker push "$tag" | tee "$context/push.log"
    # Digest — из вывода самого push: тег в реестре изменяем.
    digest=$(sed -n "s/^$id: digest: \(sha256:[0-9a-f]\{64\}\) size: .*/\1/p" "$context/push.log" | sed -n '$p')
    [[ -n "$digest" ]] || die "docker push $tag reported no digest"
    regctl image copy "$registry_image@$digest" "$mirror_image:$id" \
        || die "cannot copy to $mirror_image:$id (a first push to a new GHCR package may be denied once: run again)"
    mirrored=$(regctl image digest "$mirror_image:$id") || die "cannot read the digest of $mirror_image:$id"
    [[ "$mirrored" == "$digest" ]] || die "$mirror_image:$id is $mirrored and differs from $digest in $registry_image"
    echo "publish-model-image: $mirror_image:$id ($digest)"
fi
echo "publish-model-image: $tag ($id, manifest sha256 $actual)"
