#!/usr/bin/env bash
# Собирает dist для образов compose из этой рабочей копии без тега (выпуск собирает
# scripts/build-release.sh, и ему нужен тег). Только для проверок: не публикуется.
#
#   scripts/compose-e2e/build-dist.sh <out-dir>
#
# <out-dir> не должен существовать или должен быть пуст. Раскладка та, что читает
# docker/compose/build-context.sh: publish/canterlot-csp-X.Y.Z.txt, ctl/bin/canterlot,
# web/, hub/bin/canterlot-{hub,speech}, worker/bin/canterlot-worker и SHA256SUMS.
#
# Бинарники собираются на этой машине, поэтому её glibc не должна быть новее, чем у
# базы образов (Debian 13). Служба речи — без CUDA, с теми же флагами CMake, что в
# выпуске. Сборка идёт под арендой build; CARGO_TARGET_DIR берётся из окружения.
set -euo pipefail
export LC_ALL=C

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../.." && pwd)
die() {
    printf 'build-dist: %s\n' "$*" >&2
    exit 1
}
usage() { sed -n '2,13p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; }

case "${1:-}" in
    -h | --help) usage; exit 0 ;;
    "" | -*) usage >&2; exit 2 ;;
esac
(($# == 1)) || { usage >&2; exit 2; }
out=$(realpath -m -- "$1")
if [[ -e "$out" ]]; then
    [[ -d "$out" ]] || die "$out is not a directory"
    [[ -z "$(ls -A "$out")" ]] || die "output directory $out is not empty"
fi

# shellcheck disable=SC1091 # путь к scripts/lease.sh задаётся рабочей копией
source "$repo/scripts/lease.sh"
lease_self_wrap build compose-build-dist bash "$here/build-dist.sh" "$out"

cd "$repo"
target=$(realpath -m -- "${CARGO_TARGET_DIR:-$repo/target}")
export CARGO_TARGET_DIR=$target
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n1)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "no version X.Y.Z in Cargo.toml: '$version'"
sha=$(git rev-parse --short=12 HEAD)
started=$SECONDS

# Раздельные вызовы cargo, как в выпуске: признаки пакетов не объединяются.
cargo build --release --locked -p canterlot-hub -p canterlot-worker
TRANSCRIBE_CMAKE_ARGS=${TRANSCRIBE_CMAKE_ARGS:--DGGML_NATIVE=OFF -DTRANSCRIBE_USE_SYSTEM_BLAS=OFF} \
    cargo build --release --locked -p canterlot-speech
cargo build --release --locked -p canterlot-ctl
(
    cd web
    unset PWA_BUILD_DIR
    npm ci
    PWA_VERSION="$sha" npm run build
)

mkdir -p "$out/hub/bin" "$out/worker/bin" "$out/ctl/bin" "$out/web" "$out/publish"
install -m 0755 "$target/release/canterlot-hub" "$target/release/canterlot-speech" "$out/hub/bin/"
install -m 0755 "$target/release/canterlot-worker" "$out/worker/bin/"
install -m 0755 "$target/release/canterlot" "$out/ctl/bin/"
cp -a web/build/. "$out/web/"
# Публикуемый CSP выпуска строится для адреса примера; контейнер web подставляет свой.
node web/scripts/print-csp.mjs https://chat.example.com >"$out/publish/canterlot-csp-$version.txt"
(
    cd "$out"
    # shellcheck disable=SC2094 # сам список исключён из обхода
    find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum >SHA256SUMS
)

printf 'build-dist: %s (%s, version %s) in %ds\n' "$out" "$sha" "$version" $((SECONDS - started))
