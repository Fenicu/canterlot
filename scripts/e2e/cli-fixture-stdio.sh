#!/usr/bin/env bash
# Из корня: bash scripts/e2e/cli-fixture-stdio.sh pi /srv/fixtures/pi control
set -euo pipefail
umask 077
source scripts/e2e/fixture.sh
case ${1-} in
    pi) entry=@earendil-works/pi-coding-agent/dist/bundle/cli.js
        digest=e79626f2dd6f94aa45d30f3fa63cd84319a6eefcd150b353cfaf274366926774 ;;
    codex) entry=@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex
        digest=09896056e5ecc23fa753f5bc300cdde6bf0226f5d09aa2fe9f3e7271bfc72d5e ;;
    claude) entry=@anthropic-ai/claude-code-linux-x64/claude
        digest=a2df1f41bb00250992926420d0063f89b127cb81abdd284dbefb80c50ff1d026 ;;
    *) exit 2 ;;
esac
[[ $# == 3 && -d $2 && ! -L $2 && $3 =~ ^(control|active|wrong-id)$ ]] || exit 2
fixture_init "$1" 1.78.1 96f3b4955a691110bcaa38ad2e38bfcc7ce1a82b "$(git rev-parse HEAD)"
echo "evidence: $E2E_ROOT"
cmp "cli/locks/$1/package-lock.json" "$2/package-lock.json" || exit 2
version=$(python3 -I - "$1" <<'PY'
import json
import sys
from pathlib import Path
pins = json.loads(Path('cli/cli-manifest.json').read_text())['clis']
cli = next(c for c in pins if c['name'] == sys.argv[1])
lock = json.loads((Path('cli') / cli['lock']).read_text())
if lock['packages']['node_modules/' + cli['package']]['version'] != cli['version']:
    sys.exit('unexpected release pin')
print(cli['version'])
PY
) || exit 2
printf 'mode=%s\nversion=%s\nsha256=%s\n' "$3" "$version" "$digest" >>"$E2E_ROOT/inputs/identity"
sha256sum scripts/e2e/cli-fixture-stdio.{sh,py} scripts/compose-e2e/stub.py "cli/locks/$1/package-lock.json" >"$E2E_ROOT/inputs/files"
stdlib=$(python3 -I -c 'import sysconfig; print(sysconfig.get_path("stdlib"))')
[[ $stdlib =~ ^/usr/lib/python3\.[0-9]+$ ]] || exit 2
rc=0
bwrap --unshare-all --unshare-user --unshare-net --die-with-parent --new-session --clearenv \
    --setenv PATH /usr/bin --setenv HOME /profile --setenv E2E_ROOT "$E2E_ROOT" --setenv E2E_ROLE "$1" \
    --ro-bind /usr/bin /usr/bin --ro-bind /usr/lib64 /usr/lib64 --ro-bind "$stdlib" "$stdlib" \
    --ro-bind /usr/lib/x86_64-linux-gnu /usr/lib/x86_64-linux-gnu \
    --symlink usr/lib /lib --symlink usr/lib64 /lib64 --symlink usr/bin /bin \
    --proc /proc --dev /dev --tmpfs /tmp --dir /etc --dir /profile --dir /work --chdir /work \
    --bind "$E2E_ROOT/sender" "$E2E_ROOT/sender" --bind "$E2E_ROOT/receiver" "$E2E_ROOT/receiver" \
    --ro-bind scripts/e2e/fixture.sh /fixture.sh --ro-bind scripts/compose-e2e/stub.py /stub.py \
    --ro-bind scripts/e2e/cli-fixture-stdio.py /fixture.py --ro-bind "$2/node_modules" /dist/node_modules \
    python3 -u /fixture.py "$1" "/dist/node_modules/$entry" "$digest" "$version" "$3" \
    >"$E2E_ROOT/journal/events.jsonl" || rc=$?
case $rc in
    0) echo "observed $3 on $1 $version" ;;
    41) echo 'receiver mismatch' >&2; rc=1 ;;
    *) echo "fixture incomplete ($rc)" >&2; rc=2 ;;
esac
printf '%s\n' "$rc" >"$E2E_ROOT/results/status"
exit "$rc"
