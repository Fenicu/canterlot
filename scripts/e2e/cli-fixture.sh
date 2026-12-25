#!/usr/bin/env bash
# Из корня: bash scripts/e2e/cli-fixture.sh /path/to/opencode 2.6.3 control
# 0 — наблюдение получено, 1 — несовпадение, 2 — стенд не доказан.
set -euo pipefail
umask 077
source scripts/e2e/fixture.sh
base=96f3b4955a691110bcaa38ad2e38bfcc7ce1a82b
fixture_init cli 1.78.1 "$base" "$(git rev-parse HEAD)"
echo "evidence: $E2E_ROOT"
case ${2-} in
    2.6.3) digest=ad17f7241abb4b8d564e5fd8e494568262d9dc4690054047b572019dae4f302d ;;
    2.6.5) digest=e28957f7e74e5e4776cfad70361363d436e0b5bbe744f4dc73d8e046604b6662 ;;
    2.6.7) digest=e92f7128630d206bd32ae5a8e9adfed106b1c97082ffdc591e742ae6a396d34f ;;
    *) echo 'expected an approved OpenCode version' >&2; exit 2 ;;
esac
case ${3-} in
    control|wrong-id|queue|manual|long) ;;
    *) echo 'expected control, wrong-id, queue, manual or long' >&2; exit 2 ;;
esac
[[ $# == 3 && -f $1 && -x $1 && ! -L $1 ]] || exit 2
# Хеш распакованного входа не заменяет проверку integrity исходного npm-архива.
python3 -I - >"$E2E_ROOT/inputs/pins" <<'PY' || exit 2
import json, sys
from pathlib import Path
manifest = json.loads(Path('cli/cli-manifest.json').read_text())
for cli in manifest['clis']:
    lock = json.loads((Path('cli') / cli['lock']).read_text())['packages']
    package = lock['node_modules/' + cli['package']]
    if package['version'] != cli['version']:
        sys.exit('manifest and lock differ')
    print(cli['name'], cli['version'], package['integrity'])
    if cli['name'] == 'opencode':
        native = lock['node_modules/@opencode/cli-linux-x64']
        if native['version'] != cli['version'] or cli['version'] != '2.6.7':
            sys.exit('unexpected release pin')
        print('opencode-linux-x64', native['version'], native['integrity'])
if {cli['name'] for cli in manifest['clis']} != {'claude', 'codex', 'opencode', 'pi'}:
    sys.exit('missing release pin')
PY
printf 'mode=%s\nversion=%s\nsha256=%s\n' "$3" "$2" "$digest" >>"$E2E_ROOT/inputs/identity"
sha256sum scripts/e2e/cli-fixture.{sh,py} scripts/compose-e2e/stub.py >"$E2E_ROOT/inputs/files"
stdlib=$(python3 -I -c 'import sysconfig; print(sysconfig.get_path("stdlib"))')
[[ $stdlib =~ ^/usr/lib/python3\.[0-9]+$ ]] || exit 2
# У получателя нет пути к журналу на хосте. Запись через stdout остаётся и при сбое.
rc=0
bwrap --unshare-all --unshare-user --unshare-net --die-with-parent --new-session --clearenv \
    --setenv PATH /usr/bin --setenv HOME /profile --setenv E2E_ROOT "$E2E_ROOT" --setenv E2E_ROLE cli \
    --ro-bind /usr/bin /usr/bin --ro-bind /usr/lib64 /usr/lib64 --ro-bind "$stdlib" "$stdlib" \
    --ro-bind /usr/lib/x86_64-linux-gnu /usr/lib/x86_64-linux-gnu \
    --symlink usr/lib /lib --symlink usr/lib64 /lib64 --symlink usr/bin /bin \
    --proc /proc --dev /dev --tmpfs /tmp --dir /etc --dir /profile --dir /work --chdir /work \
    --bind "$E2E_ROOT/sender" "$E2E_ROOT/sender" --bind "$E2E_ROOT/receiver" "$E2E_ROOT/receiver" \
    --ro-bind scripts/e2e/fixture.sh /fixture.sh --ro-bind scripts/compose-e2e/stub.py /stub.py \
    --ro-bind scripts/e2e/cli-fixture.py /fixture.py --ro-bind "$1" /opencode \
    python3 -u /fixture.py "$digest" "$2" "$3" >"$E2E_ROOT/journal/events.jsonl" || rc=$?
case $rc in
    0) echo "observed $3 on $2" ;;
    41) echo 'receiver mismatch' >&2; rc=1 ;;
    *) echo "fixture incomplete ($rc)" >&2; rc=2 ;;
esac
printf '%s\n' "$rc" >"$E2E_ROOT/results/status"
exit "$rc"
