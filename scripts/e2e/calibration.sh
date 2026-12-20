#!/usr/bin/env bash
# Только порядок старого драйвера на двойниках. Не готовит выпуск и не пишет аттестацию.
set -euo pipefail
umask 077
if [[ $# != 2 || ! $2 =~ ^[0-9a-f]{64}$ ]]; then
    echo 'usage: bash scripts/e2e/calibration.sh CONTROL_DIR MANIFEST_SHA256' >&2
    exit 2
fi
source scripts/e2e/fixture.sh
product=96f3b4955a691110bcaa38ad2e38bfcc7ce1a82b
fixture_init calibration 1.78.1 "$product" "$(git rev-parse HEAD)"
root=$E2E_ROOT
printf 'offline dispatch only: %s\n' "$root"
trap 'echo "setup failed at line $LINENO" >&2; exit 2' ERR
control=$(realpath -e "$1")
uv=$(command -v uv)
export HOME=$root/home TMPDIR=$root/tmp PATH=/usr/bin:/bin GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null GIT_NO_REPLACE_OBJECTS=1
src=$PWD/scripts/e2e/calibration
# Идентичность тестов в inputs не должна указывать на другой код.
if [[ -n $(git status --porcelain -- scripts/e2e/{calibration.sh,calibration,fixture.sh}) ]]; then
    echo 'setup requires committed calibration sources' >&2
    exit 2
fi
(cd "$control" && printf '%s  SHA256SUMS\n' "$2" | sha256sum --strict -c - &&
    sha256sum --strict -c SHA256SUMS && cd github && sha256sum --strict -c SHA256SUMS) >"$root/inputs/checks"
# Сравниваем и состав, и байты, и режимы файлов. До сверки архив не распаковываем.
gzip -dc "$control/driver-1781.tar.gz" >"$root/inputs/driver.tar"
git get-tar-commit-id <"$root/inputs/driver.tar" | grep -Fx "$product"
git archive "$product" scripts/{build-release.sh,compose-e2e,compose,deploy,gate.sh,release.sh} |
    cmp - "$root/inputs/driver.tar"
mkdir "$root/driver"
tar -xf "$root/inputs/driver.tar" -C "$root/driver"
cp "$control"/{images.json,previous-images.json,old-pair-rehearsal.json,matrix.json} "$root/inputs/"
(cd "$root/inputs" && sha256sum driver.tar ./*.json) >"$root/inputs/hashes"
(cd "$control" && sha256sum driver-1781.tar.gz SHA256SUMS github/SHA256SUMS) >"$root/inputs/source"
sha256sum scripts/e2e/{calibration.sh,fixture.sh} scripts/e2e/calibration/*.{sh,py} >"$root/inputs/tests"
# Переносим только дерево и объект одного коммита, без ссылок, хуков и настроек исходной копии.
git init --quiet -b main "$root/repo"
{
    printf '%s\n' "$product" "$(git rev-parse "$product^{tree}")"
    git ls-tree -rt --format='%(objectname)' "$product"
} | git pack-objects --stdout | git -C "$root/repo" index-pack --stdin >"$root/inputs/pack"
printf '%s\n' "$product" >"$root/repo/.git/shallow"
git -C "$root/repo" checkout --quiet -b main "$product"
export E2E_SHA=$product
readlink /proc/self/ns/net >"$root/inputs/host-network"
{ nproc; free -b; df -B1 /tmp; } >"$root/inputs/resources"
bash "$src/sandbox.sh" setup >"$root/inputs/preflight.log"
printf '%s\n' 'setup passed: exact driver, clean old product, version, pins and rehearsal input'
trap - ERR
# Включаем в опись и оборванный опыт, но не называем его успешным.
status=0
env -i HOME="$HOME" TMPDIR="$TMPDIR" PATH="$PATH" E2E_ROOT="$root" E2E_SHA="$product" UV_NO_CACHE=1 \
    "$uv" run --offline --no-config --no-project --python /usr/bin/python3 python -IB "$src/observer.py" || status=$?
printf '%s\n' "$status" >"$root/results/exit"
(cd "$root" && find inputs journal receiver results sender -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum >trace.sha256 && sha256sum trace.sha256)
exit "$status"
