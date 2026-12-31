#!/usr/bin/env bash
# Изолированный набор helper подготовки обслуживания: только подменённый ssh в
# temp-каталогах, без настоящих ssh, docker, сети, базы и прод-путей.
set -euo pipefail
HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec python3 -I "${HARNESS_DIR}/maintenance-prepare-test.py" "$@"
