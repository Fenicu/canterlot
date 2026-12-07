#!/usr/bin/env bash
# Собирает контексты сборки образов compose-установки из dist выпуска. В контекст
# попадают только перечисленные ниже файлы: в нём не бывает кэша npm, рабочей копии,
# секретов и всего, что случайно лежит рядом с dist.
#
#   docker/compose/build-context.sh [--no-speech] <dist-dir> <out-dir>
#
# <out-dir>/<образ>/ для hub, web, worker, speech и updater:
#   hub/     bin/canterlot-hub
#   web/     bin/canterlot, csp.txt (publish/canterlot-csp-X.Y.Z.txt), pwa/ (PWA выпуска),
#            entrypoint.sh
#   worker/  bin/canterlot-worker, cli/cli-manifest.json, cli/locks/<имя>/package-lock.json,
#            entrypoint.sh, worker-init.sh
#   speech/  bin/canterlot-speech, speech/entrypoint.sh, speech/speech-models.json
#            (Dockerfile — docker/compose/speech/Dockerfile)
#   updater/ bin/canterlot (serve, helper; Dockerfile — docker/compose/updater/Dockerfile)
# Dockerfile в контекст не кладётся: build-images.sh передаёт его через -f.
# dist сверяется со своим SHA256SUMS до копирования. --no-speech пропускает speech.
set -euo pipefail
export LC_ALL=C

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
compose="$repo/docker/compose"
speech=1
args=()
while (($#)); do
    case "$1" in
        --no-speech) speech=0 ;;
        -h | --help) sed -n '2,19p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        -*) echo "build-context: unknown option $1" >&2; exit 2 ;;
        *) args+=("$1") ;;
    esac
    shift
done
((${#args[@]} == 2)) || { echo "usage: build-context.sh [--no-speech] <dist-dir> <out-dir>" >&2; exit 2; }
dist=${args[0]}
out=${args[1]}
die() {
    printf 'build-context: %s\n' "$*" >&2
    exit 1
}

[[ -d "$dist" ]] || die "no dist directory $dist"
dist=$(cd "$dist" && pwd)
[[ -f "$dist/SHA256SUMS" ]] || die "$dist has no SHA256SUMS"
(cd "$dist" && sha256sum --quiet --strict -c SHA256SUMS) || die "$dist does not match its SHA256SUMS"
if [[ -e "$out" ]] && [[ -n "$(ls -A "$out")" ]]; then
    die "output directory $out is not empty"
fi
mkdir -p "$out"

# Один файл: обычный, не ссылка; режим задаётся здесь, а не берётся у источника.
put() {
    local src=$1 dst=$2 mode=$3
    [[ -f "$src" && ! -L "$src" ]] || die "missing or not a regular file: $src"
    install -D -m "$mode" "$src" "$dst"
}

# Дерево PWA: только обычные файлы и каталоги; ссылки, кэш npm и архивы пакетов — отказ.
put_tree() {
    local src=$1 dst=$2 path
    [[ -d "$src" ]] || die "missing directory $src"
    while IFS= read -r -d '' path; do
        die "unexpected entry in $src: ${path#"$src"/}"
    done < <(find "$src" \( ! -type f ! -type d \) -print0 -o \( -name node_modules -o -name '_cacache' -o -name '*.tgz' -o -name '.npm' \) -print0)
    mkdir -p "$dst"
    cp -R --no-preserve=all "$src/." "$dst/"
    find "$dst" -type d -exec chmod 0755 {} + -o -type f -exec chmod 0644 {} +
}

# --- hub ---
put "$dist/hub/bin/canterlot-hub" "$out/hub/bin/canterlot-hub" 0755

# --- web ---
mapfile -t csp < <(find "$dist/publish" -maxdepth 1 -type f -name 'canterlot-csp-*.txt' | sort)
((${#csp[@]} == 1)) || die "expected one publish/canterlot-csp-*.txt in $dist, found ${#csp[@]}"
put "$dist/ctl/bin/canterlot" "$out/web/bin/canterlot" 0755
put "${csp[0]}" "$out/web/csp.txt" 0644
put "$compose/web/entrypoint.sh" "$out/web/entrypoint.sh" 0755
put_tree "$dist/web" "$out/web/pwa"
[[ -f "$out/web/pwa/200.html" ]] || die "PWA in $dist/web has no 200.html"

# --- worker ---
put "$dist/worker/bin/canterlot-worker" "$out/worker/bin/canterlot-worker" 0755
put "$repo/cli/cli-manifest.json" "$out/worker/cli/cli-manifest.json" 0644
while IFS= read -r lock; do
    case "$lock" in
        locks/*/package-lock.json) ;;
        *) die "cli-manifest.json: unexpected lock path $lock" ;;
    esac
    put "$repo/cli/$lock" "$out/worker/cli/$lock" 0644
done < <(jq -r '.clis[].lock' "$repo/cli/cli-manifest.json")
put "$compose/worker/entrypoint.sh" "$out/worker/entrypoint.sh" 0755
put "$compose/worker/worker-init.sh" "$out/worker/worker-init.sh" 0755

# --- updater ---
put "$dist/ctl/bin/canterlot" "$out/updater/bin/canterlot" 0755

# --- speech ---
if ((speech)); then
    [[ -f "$compose/speech/Dockerfile" ]] || die "no docker/compose/speech/Dockerfile (use --no-speech to skip the speech image)"
    put "$dist/hub/bin/canterlot-speech" "$out/speech/bin/canterlot-speech" 0755
    put "$compose/speech/entrypoint.sh" "$out/speech/speech/entrypoint.sh" 0755
    put "$compose/speech/speech-models.json" "$out/speech/speech/speech-models.json" 0644
fi

for dir in "$out"/*/; do
    printf 'build-context: %s: %s files, %s\n' "$(basename "$dir")" \
        "$(find "$dir" -type f | wc -l)" "$(du -sh "$dir" | cut -f1)"
done
