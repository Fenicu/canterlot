#!/usr/bin/env bash
# Из корня: bash scripts/e2e/cli-fixture-poll.sh /path/to/canterlot-worker pi|opencode|overlap poll|report local|beta
# Проверяет сам опрос по GoUsagePoll, а не публикацию снимка хабом.
set -euo pipefail
umask 077
source scripts/e2e/fixture.sh
[[ $# == 4 && -x $1 && -f $1 && ! -L $1 && $2 =~ ^(pi|opencode|overlap)$ &&
    $3 =~ ^(report|poll)$ && $4 =~ ^(local|beta)$ ]] || exit 2
fixture_init poll 1.78.1 96f3b4955a691110bcaa38ad2e38bfcc7ce1a82b "$(git rev-parse HEAD)"
echo "evidence: $E2E_ROOT"
sha256sum scripts/e2e/cli-fixture-poll.{sh,mjs} >"$E2E_ROOT/inputs/files"
# Порт 443 открыт лишь в новом пространстве сети. Права действуют только внутри
# отдельного пользовательского пространства; хостовые /etc и /tmp не монтируются.
rc=0
bwrap --unshare-all --unshare-user --unshare-net --die-with-parent --new-session --clearenv \
    --uid 0 --gid 0 --cap-add CAP_NET_BIND_SERVICE --setenv PATH /usr/bin --setenv HOME /profile \
    --ro-bind /usr/bin /usr/bin --ro-bind /usr/lib64 /usr/lib64 \
    --ro-bind /usr/lib/x86_64-linux-gnu /usr/lib/x86_64-linux-gnu \
    --symlink usr/lib /lib --symlink usr/lib64 /lib64 --symlink usr/bin /bin \
    --proc /proc --dev /dev --tmpfs /tmp --dir /etc --dir /profile --dir /work --chdir /work \
    --ro-bind-data 3 /etc/hosts 3<<<'127.0.0.1 localhost opencode.ai' \
    --ro-bind scripts/e2e/cli-fixture-poll.mjs /poll.mjs --ro-bind "$1" /worker \
    timeout -k 2 25 node /poll.mjs "$2" "$3" "$4" >"$E2E_ROOT/receiver/poll.jsonl" || rc=$?
if [[ $rc != 0 ]]; then echo "poll fixture incomplete ($rc)" >&2; rc=2; fi
printf '%s\n' "$rc" >"$E2E_ROOT/results/status"
exit "$rc"
