#!/usr/bin/env bash
# Собирает образ espeak-ng для машин без системного движка. Делает это оператор один раз
# перед выпуском на настоящем раннере: в гейт и в выпуск сборка не входит.
#
#   scripts/compose-e2e/runner-speech/build.sh
#
# Печатает id образа; его экспортируют как CANTERLOT_E2E_ESPEAK_IMAGE для задач runner.sh
# run. База закреплена по digest — та же debian:trixie-slim, что у compose-образов.
# Тег нужен только docker build; дальше runner берёт исключительно id.
set -euo pipefail
export LC_ALL=C

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
base="${CANTERLOT_E2E_ESPEAK_BASE:-debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0}"
tag="${CANTERLOT_E2E_ESPEAK_TAG:-canterlot-compose-e2e-espeak:local}"
die() {
    printf 'runner-speech: %s\n' "$*" >&2
    exit 1
}

[[ "$base" =~ ^debian:[a-z0-9.-]+@sha256:[0-9a-f]{64}$ ]] \
    || die "the base must be a Debian image pinned by digest, got '$base'"
[[ "$tag" =~ ^[a-z0-9][a-z0-9._/-]*:[a-z0-9][a-z0-9._-]*$ ]] \
    || die "invalid local tag '$tag'"
command -v docker >/dev/null || die "docker is not available"

docker build --file "$here/Dockerfile" --build-arg "DEBIAN_BASE=$base" --tag "$tag" "$here" \
    || die "the espeak-ng image did not build"
id=$(docker image inspect --format '{{.Id}}' "$tag") \
    || die "cannot read the id of $tag"
[[ "$id" =~ ^sha256:[0-9a-f]{64}$ ]] || die "unexpected image id '$id'"
printf 'CANTERLOT_E2E_ESPEAK_IMAGE=%s\n' "$id"
