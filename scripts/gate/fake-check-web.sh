#!/usr/bin/env bash
# Подмена scripts/check-web.sh для scripts/gate/test.sh: веб-шаг падает не по тестам
# и повторяется целиком.
set -euo pipefail
echo "check-web ${GATE_STEP_MODE:-full}" >>"$GATE_FAKE_CALLS"
exit 1
