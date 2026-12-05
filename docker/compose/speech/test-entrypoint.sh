#!/usr/bin/env bash
# Проверки entrypoint образа speech с подставным canterlot-speech: рендер speech.toml,
# выбор модели, сверка манифеста пакета и группа сокета. Docker не нужен.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../../.."
speech=docker/compose/speech
entrypoint=$speech/entrypoint.sh

# Свой каталог на каждый прогон: параллельные прогоны не удаляют файлы друг друга.
tmp=$(mktemp -d /tmp/canterlot-aio-speech-entrypoint-test.XXXXXX)
trap 'rm -rf -- "$tmp"' EXIT
mkdir -p "$tmp/bin"

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
ok() { printf 'ok %s\n' "$*"; }

capture=$tmp/capture
chgrp_log=$tmp/chgrp
out=$tmp/out
err=$tmp/err

# Служба только записывает свои аргументы: entrypoint заканчивается exec на неё.
cat >"$tmp/bin/canterlot-speech" <<'STUB'
#!/bin/sh
printf '%s\n' "$*" >"$CAPTURE"
STUB
# Тест не входит в группу 980: chgrp записывается, а не выполняется.
cat >"$tmp/bin/chgrp" <<'STUB'
#!/bin/sh
printf '%s\n' "$*" >>"$CHGRP_LOG"
exit "${CHGRP_STATUS:-0}"
STUB
chmod 0755 "$tmp/bin/canterlot-speech" "$tmp/bin/chgrp"

root=
models=
package=
config=
manifest_sha=
# Чистое дерево контейнера под временным корнем с пакетом модели в томе.
fresh_root() {
    root=$tmp/root.$1
    models=$root/var/lib/canterlot-speech/models
    package=$models/gigaam-ml2-int8
    config=$root/run/canterlot-speech-config/speech.toml
    mkdir -p "$root/usr/share/canterlot" "$package" "$root/run/canterlot-speech" \
        "$root/run/canterlot-speech-config" "$root/var/cache/canterlot-speech"
    chmod 0755 "$root/run/canterlot-speech"
    printf '{"model_id":"gigaam-ml2-e2e-s320-int8-cpu"}\n' >"$package/manifest.json"
    manifest_sha=$(sha256sum "$package/manifest.json" | cut -d' ' -f1)
    jq --arg sha "$manifest_sha" '.models[0].manifest_sha256 = $sha' \
        "$speech/speech-models.json" >"$root/usr/share/canterlot/speech-models.json"
}

status=0
run() {
    : >"$capture"
    : >"$chgrp_log"
    : >"$out"
    : >"$err"
    status=0
    env -i PATH="$tmp/bin:$PATH" CAPTURE="$capture" CHGRP_LOG="$chgrp_log" \
        CANTERLOT_SPEECH_ROOT="$root" "$@" sh "$entrypoint" >"$out" 2>"$err" || status=$?
}

expect_refusal() {
    local want=$1
    [[ $status -ne 0 ]] || fail "отказа нет: $want"
    [[ ! -s "$capture" ]] || fail "служба запущена при отказе: $(cat "$capture")"
    grep -qF -- "$want" "$err" || fail "в сообщении нет «$want»: $(cat "$err")"
}

# Эталон speech.toml: пути контейнера без временного корня.
golden() {
    local threads=$1
    sed -e "s/@THREADS@/$threads/" -e "s/@MANIFEST@/$manifest_sha/" \
        "$speech/testdata/speech.toml.golden"
}

expect_toml() {
    local threads=$1
    [[ -f "$config" ]] || fail "speech.toml не записан: $(cat "$err")"
    diff <(golden "$threads") <(sed "s|$root||g" "$config") \
        || fail "speech.toml для $threads потоков не совпадает с эталоном"
    [[ "$(cat "$capture")" == "serve --config $config" ]] \
        || fail "служба запущена не так: $(cat "$capture")"
}

speech_toml_for_model() {
    fresh_root toml4
    run
    [[ $status -eq 0 ]] || fail "запуск по умолчанию отказал: $(cat "$err")"
    expect_toml 4
    # Compose передаёт незаданные переменные пустыми.
    fresh_root toml-empty
    run CANTERLOT_SPEECH_MODEL= CANTERLOT_SPEECH_THREADS=
    [[ $status -eq 0 ]] || fail "пустые переменные отказали: $(cat "$err")"
    expect_toml 4
    fresh_root toml8
    run CANTERLOT_SPEECH_MODEL=gigaam-ml2-int8 CANTERLOT_SPEECH_THREADS=8
    [[ $status -eq 0 ]] || fail "8 потоков отказали: $(cat "$err")"
    expect_toml 8
    ok speech_toml_for_model
}

speech_refuses_bad_threads() {
    local value
    for value in 0 257 four 4x -1 '4
socket = "/tmp/x"'; do
        fresh_root threads
        run CANTERLOT_SPEECH_THREADS="$value"
        expect_refusal "CANTERLOT_SPEECH_THREADS must be an integer from 1 to 256"
        rm -rf -- "$root"
    done
    ok speech_refuses_bad_threads
}

speech_refuses_unknown_model() {
    fresh_root unknown
    run CANTERLOT_SPEECH_MODEL=parakeet
    expect_refusal "unknown CANTERLOT_SPEECH_MODEL 'parakeet'; this image offers: gigaam-ml2-int8"
    [[ ! -e "$config" ]] || fail "speech.toml записан для неизвестной модели"
    ok speech_refuses_unknown_model
}

speech_refuses_manifest_mismatch() {
    fresh_root mismatch
    printf '{"model_id":"other"}\n' >"$package/manifest.json"
    local got
    got=$(sha256sum "$package/manifest.json" | cut -d' ' -f1)
    run
    expect_refusal "manifest sha256 is $got, this image expects $manifest_sha"
    expect_refusal "docker compose pull speech-model speech && docker compose up -d"
    [[ ! -e "$config" ]] || fail "speech.toml записан при чужом пакете"
    ok speech_refuses_manifest_mismatch
}

# Пакет лежит в <том>/<id>/: файлы в корне тома не считаются пакетом.
speech_package_found_in_model_dir() {
    fresh_root layout
    run
    [[ $status -eq 0 ]] || fail "пакет в <том>/<id>/ не найден: $(cat "$err")"
    grep -qxF "model_dir = \"$package\"" "$config" || fail "model_dir не $package"
    fresh_root flat
    mv "$package/manifest.json" "$models/manifest.json"
    run
    expect_refusal "model package not found: $package/manifest.json"
    expect_refusal "docker compose up -d"
    ok speech_package_found_in_model_dir
}

speech_socket_group_is_hub() {
    fresh_root group
    run
    [[ $status -eq 0 ]] || fail "запуск отказал: $(cat "$err")"
    local run_dir=$root/run/canterlot-speech
    [[ "$(cat "$chgrp_log")" == "980 $run_dir" ]] \
        || fail "каталог сокета не отдан группе 980: $(cat "$chgrp_log")"
    # setgid: сокет, созданный службой, получает группу каталога.
    [[ "$(stat -c %a "$run_dir")" == 2750 ]] \
        || fail "права каталога сокета $(stat -c %a "$run_dir"), нужны 2750"
    grep -qxF "socket = \"$run_dir/speech.sock\"" "$config" || fail "сокет не в speech-run"

    fresh_root group-refused
    run CHGRP_STATUS=1
    expect_refusal "cannot give $root/run/canterlot-speech to group 980"
    ok speech_socket_group_is_hub
}

# Пути и sha256, зашитые в entrypoint, обязаны совпадать с тем, что кладёт образ.
speech_entrypoint_matches_image() {
    local dockerfile=$speech/Dockerfile vad ort
    vad=$(sed -n 's/^ARG VAD_SHA256=//p' "$dockerfile")
    [[ ${#vad} -eq 64 ]] || fail "в Dockerfile нет ARG VAD_SHA256"
    grep -qF "sha256 = \"$vad\"" "$speech/testdata/speech.toml.golden" \
        || fail "sha256 VAD в speech.toml не тот, что проверяет Dockerfile"
    ort=$(sed -n 's/^onnxruntime = "\(.*\)"$/\1/p' "$speech/testdata/speech.toml.golden")
    grep -qF -- "$ort" "$dockerfile" || fail "Dockerfile не кладёт ONNX Runtime в $ort"
    grep -qF -- /usr/share/canterlot/silero-vad-v6.2.gguf "$dockerfile" \
        || fail "Dockerfile не кладёт VAD"
    grep -qE '^USER canterlot-speech$' "$dockerfile" || fail "образ speech работает от root"
    jq -e '.default == "gigaam-ml2-int8"
        and (.models | length == 1)
        and .models[0].id == .default
        and (.models[0].manifest_sha256 | test("^[0-9a-f]{64}$"))
        and .models[0].engine == "gigaam"
        and .models[0].threads == 4
        and .models[0].mem_limit == "3g"' "$speech/speech-models.json" >/dev/null \
        || fail "speech-models.json не по контракту"
    ok speech_entrypoint_matches_image
}

speech_toml_for_model
speech_refuses_bad_threads
speech_refuses_unknown_model
speech_refuses_manifest_mismatch
speech_package_found_in_model_dir
speech_socket_group_is_hub
speech_entrypoint_matches_image
