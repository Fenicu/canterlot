#!/usr/bin/env bash
# Отдельные PID, сеть, профиль и только один доступный для записи каталог опыта.
set -euo pipefail
src=$(realpath "$(dirname "$0")")
root=$E2E_ROOT
box=(bwrap --unshare-all --die-with-parent --new-session --clearenv
    --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64
    --symlink "$(realpath /usr/bin/awk)" /bin-tools/awk --proc /proc --dev /dev --tmpfs /tmp --dir /tmp/home --setenv HOME /tmp/home
    --setenv PATH /bin-tools:/usr/bin:/bin --setenv LC_ALL C.UTF-8 --setenv SHA "$E2E_SHA"
    --ro-bind "$src" /tests --ro-bind "$root/driver" /driver --ro-bind "$root/repo" /product)
if [[ $1 == setup ]]; then
    exec "${box[@]}" --ro-bind "$root/inputs" /inputs --chdir /product -- bash -eu -o pipefail <<'CHECK'
[[ $(git rev-parse HEAD) == "$SHA" && -z $(git status --porcelain) ]]
[[ ! -e /run/docker.sock && ! -e /home && ! -e /root ]]
[[ $(readlink /proc/self/ns/net) != "$(< /inputs/host-network)" ]]
scripts/check-version.sh
jq -e '.info.version == "1.78.1"' docs/api/openapi.json
sha256sum cli/cli-manifest.json cli/locks/*/package-lock.json
jq -r '.clis[] | [.name,.package,.version,.lock] | @tsv' cli/cli-manifest.json |
while read -r name package version lock; do
    jq -e --arg key "node_modules/$package" --arg v "$version" '.packages[$key].version == $v' "cli/$lock"
    printf '%s %s\n' "$name" "$version"
done
old=/inputs/old-pair-rehearsal.json
runner=scripts/compose-e2e/runner.sh
bash "$runner" input --rehearsal --version 1.78.1 --sha "$SHA" --prepare-id "$(jq -r .prepare_id "$old")" \
    --images /inputs/images.json --previous-images /inputs/previous-images.json --out /tmp/old.json
cmp /tmp/old.json "$old"
bash "$runner" encode --input /tmp/old.json | base64 -d | cmp - "$old"
jq -e --slurpfile list /inputs/matrix.json '.matrix == $list[0]' "$old"
CHECK
fi
exec "${box[@]}" --bind "$PWD" /work --chdir /work -- bash /tests/dispatch.sh "$@"
