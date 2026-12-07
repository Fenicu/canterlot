#!/usr/bin/env bash
# Публикует собранный заранее выпуск на Forgejo и на зеркале GitHub: файлы publish/,
# перечисленные в assets.inventory (архивы, install.sh, compose-файлы, SHA256SUMS), и
# раздел CHANGES.rst как описание. Ничего не собирает: берёт каталог
# .superpowers/deploy/dist/<sha12>/, который кладёт scripts/build-release.sh и дополняет
# фаза stage-assets scripts/release.sh (scripts/compose/release-assets.sh). Повторный
# запуск скачивает уже опубликованные файлы и сверяет их содержимое с локальным; при
# расхождении отказывает, ничего не заменяя.
#
#   scripts/publish-release.sh v1.11.0             опубликовать
#   scripts/publish-release.sh v1.11.0 --dry-run   показать файлы и описание без сети
#
# Каталог сборок можно указать в CANTERLOT_DIST_ROOT (по умолчанию в этой рабочей копии).
# Токен Forgejo с правом write:repository читается из FORGEJO_TOKEN_FILE
# (по умолчанию ~/.config/forgejo/canterlot-release.token), никуда не печатается и не
# попадает в аргументы команд.
# GitHub: репозиторий из CANTERLOT_GITHUB_REPO (по умолчанию Fenicu/canterlot, пустое значение
# выключает шаг), вход — через `gh`. Тег приходит туда push-зеркалом Forgejo: скрипт запускает
# синхронизацию и ждёт тег до GITHUB_TAG_WAIT секунд (по умолчанию 180).
set -euo pipefail

tag=${1:-}
dry_run=0
[[ "${2:-}" == --dry-run ]] && dry_run=1
if [[ ! "$tag" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    echo 'Использование: scripts/publish-release.sh vX.Y.Z [--dry-run]' >&2
    exit 2
fi
version=${BASH_REMATCH[1]}
api=${FORGEJO_API:-https://git.fenicu.com/api/v1/repos/Fenicu/canterlot}
token_file=${FORGEJO_TOKEN_FILE:-$HOME/.config/forgejo/canterlot-release.token}

cd "$(dirname "${BASH_SOURCE[0]}")/.."
sha=$(git rev-parse --verify "$tag^{commit}")
dist=${CANTERLOT_DIST_ROOT:-.superpowers/deploy/dist}/${sha:0:12}
[[ -f "$dist/SHA256SUMS" ]] || { echo "нет сборки $dist: соберите выпуск scripts/build-release.sh $tag" >&2; exit 1; }
grep -qx "source=$sha" "$dist/RELEASE" || { echo "$dist/RELEASE собран не из $tag" >&2; exit 1; }
(cd "$dist" && sha256sum --quiet -c SHA256SUMS) || { echo "$dist не сходится с SHA256SUMS" >&2; exit 1; }
for bin in hub/bin/canterlot-hub worker/bin/canterlot-worker; do
    got=$("$dist/$bin" --version | awk '{print $NF}')
    [[ "$got" == "$version" ]] || { echo "$bin --version = $got, ожидалась $version" >&2; exit 1; }
done

# Загружаем ровно то, что собрал in-container.sh, без переупаковки.
out=$dist/publish
triple=x86_64-linux-gnu
[[ -f "$out/SHA256SUMS" ]] || { echo "нет $out/SHA256SUMS: соберите выпуск scripts/build-release.sh $tag" >&2; exit 1; }
(cd "$out" && sha256sum --quiet -c SHA256SUMS) || { echo "$out не сходится с SHA256SUMS" >&2; exit 1; }
inventory=$dist/assets.inventory
[[ -f "$inventory" ]] || {
    echo "нет $inventory: список файлов выпуска составляет фаза stage-assets scripts/release.sh (scripts/compose/release-assets.sh)" >&2
    exit 1
}
mapfile -t assets <"$inventory"
for f in install.sh "canterlot-hub-$version-$triple.tar.gz" \
    "canterlot-worker-$version-$triple.tar.gz" "canterlot-web-$version.tar.gz" \
    "canterlot-csp-$version.txt" "canterlot-$version-x86_64-linux.tar.gz" \
    compose.yaml compose.grpc.yaml compose.sandbox.yaml compose.updater.yaml env.example SHA256SUMS; do
    grep -qxF "$f" "$inventory" || { echo "в $inventory нет $f" >&2; exit 1; }
done
for name in "${assets[@]}"; do
    [[ "$name" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ && -f "$out/$name" ]] \
        || { echo "assets.inventory: нет файла '$name' в $out" >&2; exit 1; }
    [[ "$name" == SHA256SUMS ]] || awk -v n="$name" '$2 == n { found = 1 } END { exit !found }' "$out/SHA256SUMS" \
        || { echo "$name нет в $out/SHA256SUMS" >&2; exit 1; }
done

# Раздел выпуска из CHANGES.rst: заголовки разделов RST превращаются в заголовки Markdown.
body=$(awk -v start=".. _$tag:" '
    $0 == start { inside = 1; skip = 3; next }
    inside && /^\.\. _v/ { exit }
    inside && skip > 0 { skip--; next }
    inside { print }
' CHANGES.rst | awk '
    /^~+$/ { if (prev != "") { lines[n-1] = "### " prev }; prev = ""; next }
    { lines[n++] = $0; prev = $0 }
    END { for (i = 0; i < n; i++) print lines[i] }
')
[[ -n "${body//[[:space:]]/}" ]] || { echo "в CHANGES.rst нет раздела $tag" >&2; exit 1; }
body+=$'\n\n### Файлы\n\nХаб и воркер собраны для x86_64 под glibc Debian 13 (2.41) и новее. PWA — статические файлы для Caddy, `canterlot-csp-*.txt` — заголовок CSP для них с примером домена из сборки. Утилита лежит в `canterlot-X-x86_64-linux.tar.gz`, однострочная установка — в `install.sh`. `compose.yaml`, `compose.grpc.yaml`, `compose.sandbox.yaml`, `compose.updater.yaml` и `env.example` — запуск всего сервиса в Docker из образов `ghcr.io/fenicu/canterlot-*`; те же образы с теми же digest лежат в `git.fenicu.com/fenicu/canterlot-*` (`CANTERLOT_REGISTRY`). `compose.updater.yaml` — необязательное обновление по кнопке: контейнеру нужен сокет Docker, то есть root на хосте. Контрольные суммы — в `SHA256SUMS`.'

if ((dry_run)); then
    (cd "$out" && ls -l -- "${assets[@]}")
    printf '%s\n' "$body"
    exit 0
fi

[[ -s "$token_file" ]] || { echo "нет токена $token_file" >&2; exit 1; }
work=$(mktemp -d "${TMPDIR:-/tmp}/canterlot-publish.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
# Заголовок с токеном — только в файле 0600 своего каталога, curl читает его сам (-H @файл):
# аргументы командной строки видны всем в ps. Трассировка при этом выключена.
set +x
(umask 077 && { printf 'Authorization: token ' && tr -d '\n' <"$token_file" && printf '\n'; } >"$work/auth")
auth=(-H "@$work/auth")
# Имя совпало — этого мало: опубликованный файл обязан быть тем же самым.
differs() {
    echo "$1: опубликованный $2 отличается от $out/$2; разберитесь и удалите его из выпуска руками, затем повторите" >&2
    exit 1
}

release=$(curl -fsS "${auth[@]}" "$api/releases/tags/$tag" 2>/dev/null || true)
if [[ -z "$release" ]]; then
    release=$(jq -n --arg tag "$tag" --arg name "canterlot $version" --arg body "$body" \
        '{tag_name: $tag, name: $name, body: $body, draft: false, prerelease: false}' |
        curl -fsS "${auth[@]}" -H 'Content-Type: application/json' -X POST "$api/releases" -d @-)
    echo "создан выпуск $tag"
fi
id=$(jq -r .id <<<"$release")
have=$(jq -r '.assets[]?.name' <<<"$release")
# Токен уходит при скачивании только на тот же сервер, что и API.
[[ "$api" =~ ^(https?://[^/]+/) ]] || { echo "неверный FORGEJO_API: $api" >&2; exit 1; }
origin=${BASH_REMATCH[1]}
for name in "${assets[@]}"; do
    file=$out/$name
    if grep -qxF "$name" <<<"$have"; then
        url=$(jq -r --arg name "$name" 'first(.assets[] | select(.name == $name)) | .browser_download_url' <<<"$release")
        download_auth=()
        [[ "$url" != "$origin"* ]] || download_auth=("${auth[@]}")
        curl -fsSL "${download_auth[@]}" -o "$work/asset" "$url" \
            || { echo "Forgejo: не скачивается $name для сверки" >&2; exit 1; }
        cmp -s "$work/asset" "$file" || differs Forgejo "$name"
        echo "уже есть: $name"
        continue
    fi
    curl -fsS "${auth[@]}" -X POST -F "attachment=@$file" \
        "$api/releases/$id/assets?name=$name" >/dev/null
    echo "загружен: $name"
done
echo "https://git.fenicu.com/Fenicu/canterlot/releases/tag/$tag"

github_repo=${CANTERLOT_GITHUB_REPO-Fenicu/canterlot}
[[ -n "$github_repo" ]] || exit 0
curl -fsS "${auth[@]}" -X POST "$api/push_mirrors-sync" >/dev/null || echo "не удалось запустить синхронизацию зеркала" >&2
deadline=$((SECONDS + ${GITHUB_TAG_WAIT:-180}))
until [[ "$(gh api "repos/$github_repo/commits/$tag" --jq .sha 2>/dev/null)" == "$sha" ]]; do
    ((SECONDS < deadline)) || { echo "тег $tag не дошёл до GitHub $github_repo" >&2; exit 1; }
    sleep 5
done
if ! gh release view "$tag" --repo "$github_repo" >/dev/null 2>&1; then
    gh release create "$tag" --repo "$github_repo" --verify-tag --title "canterlot $version" --notes "$body" >/dev/null
    echo "создан выпуск $tag на GitHub"
fi
have=$(gh release view "$tag" --repo "$github_repo" --json assets --jq '.assets[].name')
mkdir "$work/github"
for name in "${assets[@]}"; do
    file=$out/$name
    if grep -qxF "$name" <<<"$have"; then
        gh release download "$tag" --repo "$github_repo" --pattern "$name" --dir "$work/github" >/dev/null \
            || { echo "GitHub: не скачивается $name для сверки" >&2; exit 1; }
        cmp -s "$work/github/$name" "$file" || differs GitHub "$name"
        echo "уже есть на GitHub: $name"
        continue
    fi
    gh release upload "$tag" "$file" --repo "$github_repo" >/dev/null
    echo "загружен на GitHub: $name"
done
echo "https://github.com/$github_repo/releases/tag/$tag"
