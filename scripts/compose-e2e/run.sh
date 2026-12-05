#!/usr/bin/env bash
# Сквозная проверка compose-установки против заглушки провайдера. Тяжёлая: не входит в
# гейт, запускается перед публикацией выпуска и по запросу, под арендой gate:
#
#   canterlot-worker lease run --kind gate --label compose-e2e -- \
#       scripts/compose-e2e/run.sh --images images.json --report report.json
#
# Образы кандидата без тега: dist из рабочей копии, затем сборка образов.
#
#   scripts/compose-e2e/build-dist.sh /tmp/aio-e2e-dist
#   docker/compose/build-images.sh --prefix aio-test --out images.json /tmp/aio-e2e-dist X.Y.Z
#
#   --images F          images.json кандидата (docker/compose/build-images.sh)
#   --report F           куда писать JSON-отчёт; журналы упавших случаев — рядом в *-logs/
#   --case NAME          только этот случай (повторяемый)
#   --previous-images F  images.json прежнего выпуска для случаев обновления
#   --allow-skip NAME    пропуск этого случая не проваливает прогон (повторяемый)
#   --list               имена случаев
#
# Код выхода 0 — все выбранные случаи прошли или неприменимы. Пропущенный случай успехом
# не считается.
#
# Случаи обновления сравнивают схему прежнего выпуска со схемой кандидата:
#   update_between_releases     с миграцией — дамп pre-*, attempt.json и данные на новой
#                               схеме; без миграции — те же данные и образы кандидата, дампы
#                               и attempt.json не меняются (в деталях "migration": false);
#   update_retry_after_failure  повтор после упавшей миграции; без миграции ронять нечего —
#                               статус not_applicable, --allow-skip для него не нужен.
# Схема кандидата ниже прежней — провал обоих.
#
# Нужны docker с compose, jq, python3, node (случаи обновления берут команды из
# web/src/lib/updates/compose.ts) и espeak-ng для клипа диктовки.
# Окружение:
#   E2E_NPM_CACHE                     кэш локального реестра npm (/tmp/aio-test-npm-cache);
#   CANTERLOT_E2E_SPEECH_MODEL_REPO   репозиторий образа модели диктовки, по умолчанию
#                                     ghcr.io/fenicu/canterlot-speech-model;
#   E2E_KEEP=1                        не гасить стенды и не удалять рабочий каталог;
#   E2E_TRACE=1                       печатать длительность каждой команды docker compose.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
exec python3 -B -u "$here/checks.py" "$@"
