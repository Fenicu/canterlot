#!/usr/bin/env bash
# Быстрые проверки аргументов и предусловий scripts/build-release.sh: без сети,
# без docker и без сборки. Полную сборку проверяет scripts/build-release.sh --local.
set -euo pipefail
export LC_ALL=C

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
build=scripts/build-release.sh
# Литеральный путь: тест удаляет только свой каталог и только с меткой.
tmp=/tmp/canterlot-release-build-test
if [[ -e "$tmp" ]]; then
    [[ -f "$tmp/.canterlot-release-build-test" ]] || {
        echo "FATAL: $tmp занят не этим тестом" >&2
        exit 1
    }
    rm -rf /tmp/canterlot-release-build-test
fi
mkdir -p /tmp/canterlot-release-build-test
: >/tmp/canterlot-release-build-test/.canterlot-release-build-test
trap 'rm -rf /tmp/canterlot-release-build-test' EXIT

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
out="$tmp/log"
run() {
    local want=$1
    shift
    local got=0
    ( "$@" ) >"$out" 2>&1 || got=$?
    [[ "$got" == "$want" ]] || { cat "$out" >&2; fail "ожидался код $want, получен $got: $*"; }
}

run 2 bash "$build"
grep -q 'Использование' "$out" || fail "нет подсказки при пустых аргументах"

run 2 bash "$build" 1.2.3
run 2 bash "$build" v1.2
run 2 bash "$build" v1.2.3.4
run 0 bash "$build" --help
grep -q 'Использование' "$out" || fail "--help не печатает подсказку"

run 1 bash "$build" v0.0.0 --local
grep -q 'локального тега v0.0.0 нет' "$out" || fail "нет отказа для отсутствующего тега"

# --gate: проверочная сборка HEAD без тега (её зовёт гейт). С тегом не сочетается; без docker (или на
# грязном дереве, тогда отказ раньше) падает, не обращаясь ни к origin, ни к сети.
run 2 bash "$build" --gate v1.2.3
grep -q 'не сочетается с тегом' "$out" || { cat "$out" >&2; fail "--gate принял тег"; }
run 1 env CANTERLOT_DOCKER=/nonexistent/canterlot-docker bash "$build" --gate
grep -qE 'нет docker|рабочая копия грязная' "$out" || { cat "$out" >&2; fail "--gate без docker не отказал"; }
if grep -q 'ls-remote\|origin:' "$out"; then fail "--gate обратился к origin"; fi
# Тег, origin и dist проверочной сборке не нужны, а публикующие шаги в ней не достижимы.
# shellcheck disable=SC2016 # ищется буквальный текст скрипта
grep -qF 'if ((gate_build)); then
    rm -rf -- "$staging"' "$build" || fail "--gate оставляет результат в dist"

tag=$(git tag -l 'v*' --sort=-v:refname | sed -n '1p')
if [[ -z "$tag" ]]; then
    echo 'пропуск проверок с тегом: в репозитории нет тегов v*'
    exit 0
fi
sha12=$(git rev-parse --short=12 "$tag^{commit}")

# Существующий dist отказывается до обращения к docker и к сети: CANTERLOT_DOCKER
# заведомо несуществующий, и сообщение должно быть именно про каталог.
mkdir -p "$tmp/dist/$sha12"
: >"$tmp/dist/$sha12/marker"
run 1 env CANTERLOT_DIST_ROOT="$tmp/dist" CANTERLOT_DOCKER=/nonexistent/canterlot-docker \
    bash "$build" "$tag" --local
grep -q 'уже существует' "$out" || { cat "$out" >&2; fail "нет отказа для существующего dist"; }

# --local без docker: пустой dist, docker подменён на несуществующий путь.
mkdir -p "$tmp/dist-empty"
run 1 env CANTERLOT_DIST_ROOT="$tmp/dist-empty" CANTERLOT_DOCKER=/nonexistent/canterlot-docker \
    bash "$build" "$tag" --local
grep -q 'нет docker' "$out" || { cat "$out" >&2; fail "нет отказа без docker"; }

# Неизвестный аргумент — ошибка использования, а не тихая сборка.
run 2 bash "$build" "$tag" --remote

# Аргументы in-container.sh проверяются до docker и сборки.
mkdir -p "$tmp/src" "$tmp/outdir"
run 2 bash scripts/release-build/in-container.sh
run 1 bash scripts/release-build/in-container.sh --src "$tmp/src" --out "$tmp/outdir" \
    --sha not-a-sha --commit 2f1ebd179c9b77cc4e822366d27c40ff3207f690
run 1 bash scripts/release-build/in-container.sh --src "$tmp/src" --out "$tmp/outdir" \
    --sha 2f1ebd179c9b --commit 0000000000000000000000000000000000000000
grep -q 'не начало --commit' "$out" || fail "нет отказа при несовпадении --sha и --commit"
run 1 env -u CARGO_TARGET_DIR bash scripts/release-build/in-container.sh \
    --src "$tmp/src" --out "$tmp/outdir" \
    --sha 2f1ebd179c9b --commit 2f1ebd179c9b77cc4e822366d27c40ff3207f690
grep -q 'CARGO_TARGET_DIR не задан' "$out" || fail "нет отказа без CARGO_TARGET_DIR"

# Публикуемый CSP обязан содержать адрес примера, а не настоящий адрес пилота:
# утилита ищет в нём wss://chat.example.com, а публикация не должна течь домен.
ic=scripts/release-build/in-container.sh
die() { printf 'FATAL: %s\n' "$*" >&2; exit 1; }
eval "$(sed -n '/^publish_csp() {$/,/^}$/p' "$ic")"
eval "$(sed -n '/^check_published_csp() {$/,/^}$/p' "$ic")"
mkdir -p "$tmp/publish" "$tmp/fakebin"
cat >"$tmp/fakebin/node" <<'EOF'
#!/bin/sh
printf '%s\n' "default-src 'self'; connect-src 'self' wss://chat.example.com https://hub.example.internal"
EOF
chmod +x "$tmp/fakebin/node"
(
    export PATH="$tmp/fakebin:$PATH"
    publish_csp "$tmp" "$tmp/src" 1.2.3
)
grep -qF 'wss://chat.example.com' "$tmp/publish/canterlot-csp-1.2.3.txt" \
    || fail "publish_csp не вызвал print-csp.mjs с адресом примера"
printf '%s\n' "default-src 'self'; connect-src 'self' wss://chat.example.com" >"$tmp/good-csp"
run 0 check_published_csp "$tmp/good-csp" https://hub.example.internal
run 1 check_published_csp "$tmp/publish/canterlot-csp-1.2.3.txt" https://hub.example.internal
grep -q 'адрес пилота' "$out" || fail "проверка не отказывает на адрес пилота"
# В CSP домен пилота стоит со схемой wss://, а не https://: сверяется хост.
printf '%s\n' "connect-src 'self' wss://chat.example.com wss://hub.example.internal" >"$tmp/wss-csp"
run 1 check_published_csp "$tmp/wss-csp" https://hub.example.internal
grep -q 'адрес пилота' "$out" || fail "проверка не видит домен пилота с wss://"
printf '%s\n' "connect-src wss://chat.example.com wss://chat.example.com" >"$tmp/two-csp"
run 1 check_published_csp "$tmp/two-csp" https://hub.example.internal
grep -q 'ровно один' "$out" || fail "проверка не отказывает на два адреса примера"

# В контейнере /src — рабочая копия git, чей .git ведёт на путь хоста, которого там нет:
# git внутри не работает, время коммита для архивов приходит с хоста в SOURCE_DATE_EPOCH.
grep -nE '^[^#]*\bgit\b' "$ic" && fail "in-container.sh вызывает git, а в контейнере его репозитория нет"
[[ "$(grep -c 'SOURCE_DATE_EPOCH=' "$build")" = "2" ]] \
    || fail "build-release.sh не передаёт SOURCE_DATE_EPOCH в обе команды docker run"
# Архив PWA пакуется из $out/web: дерево должно лечь туда раньше упаковки.
# shellcheck disable=SC2016 # ищется буквальный текст скрипта
web_copy=$(grep -nF 'cp -a "$src/web/build/." "$out/web/"' "$ic" | cut -d: -f1)
# shellcheck disable=SC2016 # ищется буквальный текст скрипта
web_pack=$(grep -nF 'pack "canterlot-web-$version.tar.gz" "$out/web"' "$ic" | cut -d: -f1)
[[ -n "$web_copy" && -n "$web_pack" ]] || fail "в in-container.sh не найдены копирование или упаковка PWA"
((web_copy < web_pack)) || fail "PWA пакуется до копирования в \$out/web: архив выйдет пустым"
# Общий SHA256SUMS выпуска покрывает и publish/, но не себя и не свой временный файл.
eval "$(sed -n '/^dist_sums() {$/,/^}$/p' "$ic")"
declare -F dist_sums >/dev/null || fail "в in-container.sh нет dist_sums"
mkdir -p "$tmp/dist/publish"
printf 'a\n' >"$tmp/dist/RELEASE"
printf 'b\n' >"$tmp/dist/publish/SHA256SUMS"
(dist_sums "$tmp/dist") || fail "dist_sums завершился с ошибкой"
(cd "$tmp/dist" && sha256sum --quiet -c SHA256SUMS) || fail "SHA256SUMS после dist_sums не сходится"
grep -q 'publish/SHA256SUMS' "$tmp/dist/SHA256SUMS" || fail "dist_sums не учёл publish/SHA256SUMS"
grep -q 'SHA256SUMS.new' "$tmp/dist/SHA256SUMS" && fail "dist_sums посчитал свой временный файл"
[[ ! -e "$tmp/dist/SHA256SUMS.new" ]] || fail "dist_sums оставил SHA256SUMS.new"
eval "$(sed -n '/^commit_mtime() {$/,/^}$/p' "$ic")"
declare -F commit_mtime >/dev/null || fail "в in-container.sh нет commit_mtime"
[[ "$(SOURCE_DATE_EPOCH=1795756995 commit_mtime)" = "1795756995" ]] || fail "commit_mtime не вернул SOURCE_DATE_EPOCH"
run 1 env -u SOURCE_DATE_EPOCH bash -c "$(declare -f die commit_mtime); commit_mtime"
run 1 env SOURCE_DATE_EPOCH=abc bash -c "$(declare -f die commit_mtime); commit_mtime"
run 0 check_published_csp "$tmp/good-csp" https://chat.example.com

# EXPECT пишется до SHA256SUMS, иначе он не попадёт в суммы выпуска.
# shellcheck disable=SC2016 # ищется буквальный текст скрипта
expect_line=$(grep -nF '>"$out/EXPECT"' "$ic" | cut -d: -f1)
# shellcheck disable=SC2016 # ищется буквальный текст скрипта
sums_line=$(grep -nxF 'dist_sums "$out"' "$ic" | cut -d: -f1)
[[ -n "$expect_line" && -n "$sums_line" ]] || fail "в in-container.sh нет записи EXPECT или SHA256SUMS"
((expect_line < sums_line)) || fail "EXPECT пишется после SHA256SUMS"

# Проверка на этой машине знает про каждый файл, который пишет контейнер: иначе готовый выпуск отбраковывается.
grep -qF 'csp.txt EXPECT; do' "$build" || fail "build-release.sh не требует EXPECT в выпуске"

# expect_of из in-container.sh на поддельном воркере: формат EXPECT и отказ на чужой строке.
expect_of_with() {
    printf '#!/bin/sh\nprintf "%s"\n' "$1" >"$tmp/fake-worker"
    chmod +x "$tmp/fake-worker"
    (
        # shellcheck disable=SC2317 # die вызывает expect_of из eval
        die() { printf 'FATAL: %s\n' "$*" >&2; exit 1; }
        eval "$(sed -n '/^expect_of() {$/,/^}$/p' "$ic")"
        expect_of "$tmp/fake-worker"
    )
}
run 0 expect_of_with 'capability a_v1\ncapability b_v1\nharness x\nharness y\n'
printf 'format=1\ncapabilities=a_v1 b_v1\nharnesses=x y\n' | cmp -s - "$out" \
    || { cat "$out" >&2; fail "expect_of печатает не тот EXPECT"; }
run 1 expect_of_with 'capability a_v1\nunknown z\n'
grep -q 'неожиданная строка' "$out" || fail "expect_of не отказывает на чужой строке"
run 1 expect_of_with ''

# Кэш нативной сборки: ключ зависит от id образа и флагов CMake, prune убирает
# только каталоги-ключи и никогда — текущий.
cache=scripts/release-build/cache.sh
id_a="sha256:$(printf 'a%.0s' $(seq 64))"
id_b="sha256:$(printf 'b%.0s' $(seq 64))"
settings='-DCMAKE_CUDA_ARCHITECTURES=70 -DGGML_NATIVE=OFF -DTRANSCRIBE_USE_SYSTEM_BLAS=OFF'
key=$(bash "$cache" key "$id_a" "$settings")
[[ "$key" =~ ^[0-9a-f]{16}$ ]] || fail "ключ кэша не 16 hex: $key"
[[ "$(bash "$cache" key "$id_a" "$settings")" == "$key" ]] || fail "ключ кэша нестабилен"
[[ "$(bash "$cache" key "$id_b" "$settings")" != "$key" ]] || fail "ключ кэша не зависит от образа"
[[ "$(bash "$cache" key "$id_a" "$settings -DX=1")" != "$key" ]] || fail "ключ кэша не зависит от флагов"
[[ "$(bash "$cache" key "$id_a" "$settings" | wc -c)" == 17 ]] || fail "ключ кэша длиннее строки"
run 1 bash "$cache" key not-an-image-id "$settings"
grep -q 'не id образа' "$out" || fail "cache.sh берёт не id образа"
run 1 bash "$cache" prune "$tmp/cache" not-a-key

croot="$tmp/cache/target"
mkdir -p "$croot/$key" "$croot/0123456789abcdef" "$croot/release" "$croot/nothex"
: >"$croot/key-file"
run 0 bash "$cache" prune "$croot" "$key"
[[ -d "$croot/$key" && -d "$croot/release" && -d "$croot/nothex" && -f "$croot/key-file" ]] \
    || fail "prune тронул не только чужие ключи"
[[ ! -e "$croot/0123456789abcdef" ]] || fail "prune не удалил старый ключ"
grep -q 'старый кэш нативной сборки удалён' "$out" || fail "prune не сказал, что удалил"

# build-release.sh обязан: держать блокировку кэша, передавать флаги CMake и в
# ключ, и в контейнер, а in-container.sh — принимать их из окружения.
grep -q 'flock' "$build" || fail "build-release.sh не блокирует кэш"
grep -q 'cache.sh' "$build" || fail "build-release.sh не зовёт cache.sh"
grep -q 'TRANSCRIBE_CMAKE_ARGS' "$build" || fail "build-release.sh не передаёт флаги CMake"
grep -q 'TRANSCRIBE_CMAKE_ARGS' scripts/release-build/in-container.sh \
    || fail "in-container.sh не принимает TRANSCRIBE_CMAKE_ARGS"

if command -v shellcheck >/dev/null 2>&1; then
    shellcheck scripts/build-release.sh scripts/release-build/in-container.sh scripts/release-build/cache.sh \
        scripts/release-build/test.sh || fail "shellcheck"
fi

printf 'все быстрые проверки прошли\n'
