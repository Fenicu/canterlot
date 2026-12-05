#!/bin/sh
# Команда образа canterlot-speech-model (busybox): кладёт пакет модели из /model в том
# speech-models, смонтированный в /target, как /target/<id>/. Копирует только при
# расхождении манифеста, через временный каталог и переименование, поэтому прерванный
# запуск не оставляет службе половину пакета.
#
# id модели испечён в образ (CANTERLOT_SPEECH_MODEL_BAKED). Compose может назвать
# его аргументом или CANTERLOT_SPEECH_MODEL: чужой id — это перепутанный тег.
# CANTERLOT_MODEL_SOURCE и CANTERLOT_MODEL_TARGET — только для test-model-image.sh.
set -eu

die() {
    echo "canterlot-speech-model: $*" >&2
    exit 1
}

baked=${CANTERLOT_SPEECH_MODEL_BAKED:?}
id=${1:-${CANTERLOT_SPEECH_MODEL:-$baked}}
[ "$id" = "$baked" ] || die "this image carries $baked, not $id; use the image tag :$id"

source=${CANTERLOT_MODEL_SOURCE:-/model}
target=${CANTERLOT_MODEL_TARGET:-/target}
[ -f "$source/manifest.json" ] || die "no model package in $source"
[ -d "$target" ] || die "$target is not mounted"

package=$target/$id
partial=$package.partial
old=$package.old
rm -rf -- "$partial" "$old"

if cmp -s "$source/manifest.json" "$package/manifest.json"; then
    echo "canterlot-speech-model: $id is up to date"
    exit 0
fi

mkdir "$partial"
cp -R "$source/." "$partial/"
# Читает пакет служба от своего пользователя.
chmod -R u=rwX,go=rX "$partial"
# Переименование не должно пережить сбой питания раньше самих данных.
sync
[ ! -e "$package" ] || mv "$package" "$old"
mv "$partial" "$package"
rm -rf -- "$old"
echo "canterlot-speech-model: $id copied"
