#!/usr/bin/env bash
# Запуск части X1 из корня испытаний, внутри одноразового контейнера без сети.
set -euo pipefail

if [[ $# != 2 ]] || [[ $(id -u) == 0 ]] || [[ $(ls /sys/class/net) != lo ]]; then
    echo 'X1 setup requires an old hub binary, a new output directory and a nonroot loopback-only container' >&2
    exit 2
fi
source_root=$(git rev-parse --show-toplevel)
source_status=$(git -C "$source_root" --no-optional-locks status --porcelain)
if [[ -n $source_status ]]; then
    echo 'X1 setup requires a clean source checkout' >&2
    exit 2
fi
export X1_OLD_HUB
X1_OLD_HUB=$(realpath -e -- "$1")
test -x "$X1_OLD_HUB"
output=$(realpath -m -- "$2")
if [[ $output == "$source_root" || $output == "$source_root/"* ]]; then
    echo 'X1 evidence directory must be outside the source checkout' >&2
    exit 2
fi
mkdir -- "$2"
root=$(mktemp -d /tmp/x1-pg.XXXXXXXX)
export TMPDIR=/tmp X1_PGDATA="$root/data" X1_EVIDENCE="$output/observations"
export CANTERLOT_TEST_PG_PORT=55685 DATABASE_URL=postgres://canterlot@127.0.0.1:55685/postgres
unset PGHOST PGHOSTADDR PGPORT PGDATABASE PGUSER PGPASSWORD PGPASSFILE PGSERVICE PGSERVICEFILE PGOPTIONS

trap '
    if [[ -f $X1_PGDATA/postmaster.pid ]]; then
        pg_ctl -D "$X1_PGDATA" -m fast -w stop
    fi
' EXIT

# Прямой вход нужен Cargo только внутри одноразовой копии.
revision=$(git -C "$source_root" rev-parse --verify HEAD)
mkdir "$root/source"
git -C "$source_root" archive "$revision" | tar -xf - -C "$root/source"
cd "$root/source"
tests=crates/canterlot-hub/tests
fixture="$tests/x1_first_transition"
cp "$fixture/entry.rs" "$tests/x1_first_transition.rs"
printf '%s\n' "$revision" >"$output/source-revision"
sha256sum "$tests/x1_first_transition.rs" "$fixture"/{entry.rs,fixture.rs,sample.rs,receiver.py} \
    >"$output/staged-source.sha256"
# Nextest хранит отчёты относительно корня рабочей копии.
export CARGO_TARGET_DIR="$PWD/target"

pg_version=$(pg_ctl --version)
[[ $pg_version == 'pg_ctl (PostgreSQL) 18.'* ]]
printf '%s\n' "$pg_version" >"$output/postgres-version"
sha256sum "$X1_OLD_HUB" >"$output/product-binary.sha256"
"$X1_OLD_HUB" --version | tee "$output/product-version"
"$X1_OLD_HUB" migrations manifest --json >"$output/product-migrations.json"
initdb -D "$X1_PGDATA" -U canterlot --auth=trust --no-sync -E UTF8 --locale=C >"$output/initdb.log" 2>&1
pg_ctl -D "$X1_PGDATA" -l "$output/postgres.log" -o "-h 127.0.0.1 -p 55685 -k $root -F" -w start

status=0
cargo nextest run --profile default --offline --locked --all-features -p canterlot-hub \
    --test x1_first_transition --no-fail-fast --no-tests=fail >"$output/nextest.log" 2>&1 || status=$?
junit="$CARGO_TARGET_DIR/nextest/default/junit.xml"
if [[ -f $junit ]]; then
    cp "$junit" "$output/nextest.xml"
fi
printf 'nextest_exit=%s\n' "$status" | tee "$output/status"
tail -45 "$output/nextest.log"
exit "$status"
