#!/usr/bin/env bash
# Раздельный прогон сквозной проверки compose-выпуска по задачам воркера: вход, доставка
# образов, исполнение части в задаче и проверка собранных результатов перед stage.
# Интерфейс, окружение и привязка к job_run — в runner.md рядом.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
exec python3 -B -u "$here/runner.py" "$@"
