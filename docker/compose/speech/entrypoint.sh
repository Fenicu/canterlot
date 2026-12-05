#!/bin/sh
# Точка входа образа speech: выбирает модель из speech-models.json, сверяет манифест
# пакета в томе speech-models, пишет speech.toml и запускает canterlot-speech.
#
# Теги образов с моделью изменяемы, поэтому доверие даёт не тег, а sha256 манифеста,
# записанный в образе службы. Файлы самого пакета против манифеста сверяет
# `canterlot-speech serve` при старте.
#
# Окружение (контракт с compose.yaml):
#   CANTERLOT_SPEECH_MODEL    id модели, по умолчанию default из speech-models.json;
#   CANTERLOT_SPEECH_THREADS  потоки CPU, по умолчанию threads этой модели.
# CANTERLOT_SPEECH_ROOT — префикс всех путей, только для test-entrypoint.sh.
set -eu
# Диапазоны в шаблонах case — только ASCII, какая бы локаль ни пришла из окружения.
LC_ALL=C

die() {
    echo "canterlot-speech: $*" >&2
    exit 1
}

root=${CANTERLOT_SPEECH_ROOT-}
list=$root/usr/share/canterlot/speech-models.json
models_dir=$root/var/lib/canterlot-speech/models
run_dir=$root/run/canterlot-speech
config=$root/run/canterlot-speech-config/speech.toml
cache_dir=$root/var/cache/canterlot-speech
# Библиотеку и VAD кладёт и проверяет по sha256 сам Dockerfile.
onnxruntime=/usr/lib/canterlot-speech/libonnxruntime.so.1.23.2
vad=/usr/share/canterlot/silero-vad-v6.2.gguf
vad_sha256=0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6
# Группа хаба: через неё он подключается к сокету.
hub_gid=980

model=${CANTERLOT_SPEECH_MODEL-}
[ -n "$model" ] || model=$(jq -er .default "$list") || die "cannot read $list"
entry=$(jq -c --arg id "$model" '.models[] | select(.id == $id)' "$list") || die "cannot read $list"
if [ -z "$entry" ]; then
    offered=$(jq -r '[.models[].id] | join(", ")' "$list")
    die "unknown CANTERLOT_SPEECH_MODEL '$model'; this image offers: $offered"
fi
expected=$(printf '%s' "$entry" | jq -er .manifest_sha256)

threads=${CANTERLOT_SPEECH_THREADS-}
[ -n "$threads" ] || threads=$(printf '%s' "$entry" | jq -er .threads)
bad_threads="CANTERLOT_SPEECH_THREADS must be an integer from 1 to 256, got '$threads'"
case $threads in
    *[!0-9]* | 0* | ????*) die "$bad_threads" ;;
esac
[ "$threads" -le 256 ] || die "$bad_threads"

package=$models_dir/$model
manifest=$package/manifest.json
[ -f "$manifest" ] \
    || die "model package not found: $manifest; run 'docker compose up -d' so that the speech-model service copies it into the speech-models volume"
actual=$(sha256sum "$manifest")
actual=${actual%% *}
[ "$actual" = "$expected" ] \
    || die "model package $package: manifest sha256 is $actual, this image expects $expected; the speech and speech-model images do not match, run 'docker compose pull speech-model speech && docker compose up -d'"

# Служба ставит сокету права 0660, а группу он получает от каталога с setgid. Образ
# уже отдаёт каталог нужной группе; здесь это восстанавливается, если том заведён иначе.
share_run_dir() {
    [ "$(stat -c %g "$run_dir")" = "$hub_gid" ] || chgrp "$hub_gid" "$run_dir" || return 1
    [ "$(stat -c %a "$run_dir")" = 2750 ] || chmod 2750 "$run_dir"
}
share_run_dir \
    || die "cannot give $run_dir to group $hub_gid with mode 2750; the speech-run volume must belong to the speech user (uid 981) and the container needs group_add: [\"$hub_gid\"]"

cat >"$config" <<EOF
socket = "$run_dir/speech.sock"
device = "cpu"
threads = $threads
idle_unload = "30m"
cache_dir = "$cache_dir"

[asr]
model_dir = "$package"
manifest_sha256 = "$expected"
onnxruntime = "$onnxruntime"

[vad]
path = "$vad"
sha256 = "$vad_sha256"
EOF

exec canterlot-speech serve --config "$config"
