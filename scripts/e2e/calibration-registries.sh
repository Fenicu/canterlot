#!/usr/bin/env bash
# Точка входа локального опыта. Полномочия и файлы выпуска в стенд не передаются.
set -euo pipefail
umask 077
here=$(dirname -- "$(realpath -- "${BASH_SOURCE[0]}")")
exec /usr/bin/env -i PATH=/usr/bin:/bin LC_ALL=C /usr/bin/python3 -IB \
    "$here/calibration-registries/prepare.py" "$@"
