#!/usr/bin/env bash
# Проверки образа с пакетом модели: скрипт копирования в том speech-models и
# scripts/speech/publish-model-image.sh с подставными docker и regctl. Настоящий docker не
# нужен, реестры не вызываются.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../../.."
copy=docker/compose/speech/model-image/copy-model.sh
publish=scripts/speech/publish-model-image.sh

tmp=$(mktemp -d /tmp/canterlot-aio-speech-model-test.XXXXXX)
trap 'rm -rf -- "$tmp"' EXIT
mkdir -p "$tmp/bin"

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
ok() { printf 'ok %s\n' "$*"; }

out=$tmp/out
err=$tmp/err
status=0
id=gigaam-ml2-int8

# Пакет из двух файлов с манифестом того же вида, что у настоящего.
make_package() {
    local dir=$1 word=$2 sha_a sha_b
    mkdir -p "$dir"
    printf 'encoder %s\n' "$word" >"$dir/whole.int8.onnx"
    printf 'weights %s\n' "$word" >"$dir/weights.bin"
    sha_a=$(sha256sum "$dir/whole.int8.onnx" | cut -d' ' -f1)
    sha_b=$(sha256sum "$dir/weights.bin" | cut -d' ' -f1)
    printf '{"files":{"whole.int8.onnx":"%s","weights.bin":"%s"}}\n' "$sha_a" "$sha_b" \
        >"$dir/manifest.json"
}

source_dir=
target=
run_copy() {
    status=0
    env -i PATH="$PATH" CANTERLOT_SPEECH_MODEL_BAKED="$id" CANTERLOT_MODEL_SOURCE="$source_dir" \
        CANTERLOT_MODEL_TARGET="$target" "$@" >"$out" 2>"$err" || status=$?
}

no_leftovers() {
    local left
    left=$(find "$target" -mindepth 1 -maxdepth 1 ! -name "$id" -printf '%f ')
    [[ -z "$left" ]] || fail "в томе остались: $left"
}

same_package() {
    diff -r "$source_dir" "$target/$id" || fail "пакет в томе не совпадает с образом"
}

copy_into_empty_volume() {
    source_dir=$tmp/copy/model target=$tmp/copy/target
    make_package "$source_dir" one
    mkdir -p "$target"
    # Права из экспорта не должны закрыть пакет от пользователя службы.
    chmod 0600 "$source_dir"/*
    run_copy sh "$copy"
    [[ $status -eq 0 ]] || fail "копирование отказало: $(cat "$err")"
    same_package
    no_leftovers
    [[ "$(stat -c %a "$target/$id")" == 755 ]] || fail "каталог пакета не 0755"
    [[ "$(stat -c %a "$target/$id/weights.bin")" == 644 ]] || fail "файл пакета не 0644"
    ok copy_into_empty_volume
}

copy_does_nothing_on_same_manifest() {
    local before after
    before=$(stat -c '%n %i %y' "$target/$id" "$target/$id"/*)
    run_copy sh "$copy"
    [[ $status -eq 0 ]] || fail "повторный запуск отказал: $(cat "$err")"
    after=$(stat -c '%n %i %y' "$target/$id" "$target/$id"/*)
    [[ "$before" == "$after" ]] || fail "при том же манифесте пакет переписан"
    grep -qF "up to date" "$out" || fail "нет сообщения об актуальном пакете: $(cat "$out")"
    ok copy_does_nothing_on_same_manifest
}

copy_replaces_on_changed_manifest() {
    printf 'stale\n' >"$target/$id/old-file"
    # Прерванный прошлый запуск оставляет недокопированный каталог.
    mkdir -p "$target/$id.partial" "$target/$id.old"
    printf 'half\n' >"$target/$id.partial/weights.bin"
    rm -rf -- "$source_dir"
    make_package "$source_dir" two
    run_copy sh "$copy"
    [[ $status -eq 0 ]] || fail "обновление отказало: $(cat "$err")"
    same_package
    no_leftovers
    ok copy_replaces_on_changed_manifest
}

copy_takes_the_model_id_from_compose() {
    run_copy CANTERLOT_SPEECH_MODEL="$id" sh "$copy"
    [[ $status -eq 0 ]] || fail "id из окружения отказал: $(cat "$err")"
    run_copy sh "$copy" "$id"
    [[ $status -eq 0 ]] || fail "id аргументом отказал: $(cat "$err")"
    run_copy CANTERLOT_SPEECH_MODEL=parakeet sh "$copy"
    [[ $status -ne 0 ]] || fail "образ с $id принял чужой id"
    grep -qF "this image carries $id, not parakeet" "$err" || fail "сообщение: $(cat "$err")"
    [[ ! -e "$target/parakeet" ]] || fail "создан каталог чужой модели"
    ok copy_takes_the_model_id_from_compose
}

# Подставные docker и regctl записывают вызовы; docker — ещё и состав контекста сборки.
digest=sha256:$(printf '%064d' 5)
cat >"$tmp/bin/docker" <<'STUB'
#!/bin/sh
printf '%s\n' "$*" >>"$DOCKER_LOG"
if [ "$1" = build ]; then
    for last; do :; done
    (cd "$last" && find . -type f | LC_ALL=C sort) >"$CONTEXT_LOG"
fi
if [ "$1" = push ]; then
    echo "${2##*:}: digest: sha256:0000000000000000000000000000000000000000000000000000000000000005 size: 856"
fi
STUB
cat >"$tmp/bin/regctl" <<'STUB'
#!/bin/sh
printf 'regctl %s\n' "$*" >>"$DOCKER_LOG"
if [ "$1 $2" = "image digest" ]; then
    echo "${MIRROR_DIGEST:-sha256:0000000000000000000000000000000000000000000000000000000000000005}"
fi
STUB
chmod 0755 "$tmp/bin/docker" "$tmp/bin/regctl"

docker_log=$tmp/docker
context_log=$tmp/context
package=$tmp/publish/package
list=$tmp/publish/speech-models.json
make_package "$package" product
printf 'note\n' >"$package/reference.json"
jq --arg sha "$(sha256sum "$package/manifest.json" | cut -d' ' -f1)" \
    '.models[0].manifest_sha256 = $sha' docker/compose/speech/speech-models.json >"$list"

run_publish() {
    : >"$docker_log"
    : >"$context_log"
    status=0
    env -i PATH="$tmp/bin:$PATH" TMPDIR="$tmp/publish" DOCKER_LOG="$docker_log" \
        CONTEXT_LOG="$context_log" SPEECH_MODELS_JSON="$list" MIRROR_DIGEST="${mirror_digest:-}" \
        bash "$publish" "$@" >"$out" 2>"$err" || status=$?
}

publish_local_builds_without_push() {
    run_publish --package "$package" --local aio-test-speech-model
    [[ $status -eq 0 ]] || fail "--local отказал: $(cat "$err")"
    grep -qE '^build .*-t aio-test-speech-model ' "$docker_log" \
        || fail "образ не собран с тегом: $(cat "$docker_log")"
    grep -qF -- "--build-arg MODEL_ID=$id" "$docker_log" || fail "id модели не передан в сборку"
    ! grep -qE '^(push|login)' "$docker_log" || fail "--local обращается к реестру"
    # В образ идут только манифест и файлы из него.
    diff "$context_log" - <<'EOF' || fail "лишнее или недостающее в контексте сборки"
./Dockerfile
./GIGAAM-LICENSE
./copy-model.sh
./model/manifest.json
./model/weights.bin
./model/whole.int8.onnx
EOF
    [[ -z "$(find "$tmp/publish" -maxdepth 1 -name 'canterlot-speech-model.*')" ]] \
        || fail "временный контекст не убран"
    ok publish_local_builds_without_push
}

# MIT требует отдавать веса вместе с текстом лицензии. Она лежит вне /model/, чтобы не
# менять пакет, его манифест и копирование в том.
publish_ships_the_model_license() {
    local image_dir=docker/compose/speech/model-image
    grep -qxF 'COPY GIGAAM-LICENSE /licenses/GigaAM-LICENSE' "$image_dir/Dockerfile" \
        || fail "образ не кладёт лицензию в /licenses/"
    grep -qF 'Permission is hereby granted' "$image_dir/GIGAAM-LICENSE" 2>/dev/null \
        || fail "в репозитории нет текста лицензии GigaAM"

    # Копия скрипта и каталога образа без лицензии.
    local bare=$tmp/publish/repo
    mkdir -p "$bare/scripts/speech" "$bare/$image_dir"
    cp "$publish" "$bare/scripts/speech/"
    cp "$image_dir/Dockerfile" "$image_dir/copy-model.sh" "$bare/$image_dir/"
    local publish=$bare/scripts/speech/publish-model-image.sh
    run_publish --package "$package" --push
    [[ $status -ne 0 ]] || fail "образ без лицензии принят"
    grep -qF "GIGAAM-LICENSE" "$err" || fail "сообщение не называет лицензию: $(cat "$err")"
    [[ ! -s "$docker_log" ]] || fail "docker вызван без лицензии"
    ok publish_ships_the_model_license
}

# Сначала реестр проекта, затем копия того же манифеста в GHCR и сверка digest.
publish_push_fills_both_registries() {
    local image=git.fenicu.com/fenicu/canterlot-speech-model mirror=ghcr.io/fenicu/canterlot-speech-model
    run_publish --package "$package" --push
    [[ $status -eq 0 ]] || fail "--push отказал: $(cat "$err")"
    grep -qF -- "-t $image:$id " "$docker_log" || fail "образ не собран как $image:$id"
    diff <(grep -v '^build ' "$docker_log") - <<EOF || fail "не те обращения к реестрам: $(cat "$docker_log")"
push $image:$id
regctl image copy $image@$digest $mirror:$id
regctl image digest $mirror:$id
EOF
    ok publish_push_fills_both_registries
}

publish_push_refuses_a_different_mirror() {
    mirror_digest=sha256:$(printf '%064d' 6) run_publish --package "$package" --push
    [[ $status -ne 0 ]] || fail "другой digest в зеркале принят"
    grep -qF "differs" "$err" || fail "сообщение: $(cat "$err")"
    ok publish_push_refuses_a_different_mirror
}

# Без regctl копию в GHCR не сделать: отказ до сборки и отправки в первый реестр.
publish_push_needs_regctl() {
    local dir=$tmp/publish/noregctl tool
    # PATH только из названного: настоящий regctl машины не должен находиться.
    mkdir -p "$dir"
    for tool in bash sh jq sha256sum cut mktemp cp mkdir rm dirname sed tee find sort; do
        ln -sf "$(command -v "$tool")" "$dir/$tool"
    done
    cp "$tmp/bin/docker" "$dir/docker"
    : >"$docker_log"
    status=0
    env -i PATH="$dir" TMPDIR="$tmp/publish" DOCKER_LOG="$docker_log" CONTEXT_LOG="$context_log" \
        SPEECH_MODELS_JSON="$list" "$dir/bash" "$publish" --package "$package" --push >"$out" 2>"$err" || status=$?
    [[ $status -ne 0 ]] || fail "--push без regctl прошёл"
    grep -qF "regctl is not installed" "$err" || fail "сообщение: $(cat "$err")"
    [[ ! -s "$docker_log" ]] || fail "docker вызван без regctl: $(cat "$docker_log")"
    ok publish_push_needs_regctl
}

publish_needs_an_explicit_mode() {
    local args
    for args in "--package $package" "--local x" "--package $package --local x --push"; do
        # shellcheck disable=SC2086 # аргументы разделяются намеренно
        run_publish $args
        [[ $status -eq 2 ]] || fail "«$args» не отказал с usage: $status $(cat "$err")"
        [[ ! -s "$docker_log" ]] || fail "docker вызван при «$args»"
    done
    ok publish_needs_an_explicit_mode
}

publish_refuses_a_package_that_does_not_match() {
    local bad=$tmp/publish/bad
    make_package "$bad" other
    run_publish --package "$bad" --push
    [[ $status -ne 0 ]] || fail "чужой манифест принят"
    grep -qF "speech-models.json expects" "$err" || fail "сообщение: $(cat "$err")"
    [[ ! -s "$docker_log" ]] || fail "docker вызван с чужим пакетом"
    rm -rf -- "$bad"
    cp -r "$package" "$bad"
    printf 'corrupt\n' >"$bad/weights.bin"
    run_publish --package "$bad" --push
    [[ $status -ne 0 ]] || fail "повреждённый файл принят"
    grep -qF "weights.bin" "$err" || fail "сообщение не называет файл: $(cat "$err")"
    [[ ! -s "$docker_log" ]] || fail "docker вызван с повреждённым пакетом"
    ok publish_refuses_a_package_that_does_not_match
}

copy_into_empty_volume
copy_does_nothing_on_same_manifest
copy_replaces_on_changed_manifest
copy_takes_the_model_id_from_compose
publish_local_builds_without_push
publish_ships_the_model_license
publish_push_fills_both_registries
publish_push_refuses_a_different_mirror
publish_push_needs_regctl
publish_needs_an_explicit_mode
publish_refuses_a_package_that_does_not_match
