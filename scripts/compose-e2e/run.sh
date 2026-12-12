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
#   --jobs N             до N групп стендов параллельно (1..4, по умолчанию 1)
#   --recover            убрать только свои ресурсы по <report>.ownership.json
#   --check-ownership    проверить, что прерванный параллельный прогон ничего не оставил
#   --list               имена случаев
#
# Код выхода 0 — все выбранные случаи прошли или неприменимы. Пропущенный случай успехом
# не считается.
#
# При --jobs > 1 случаи делятся на группы по стенду и идут в нескольких процессах; 14
# основных случаев остаются одной группой. Каждый процесс получает свой nonce, порты,
# подсети и имена проекта, реестра и тегов, а общий кэш npm и публичная проекция только
# читаются. До создания ресурсов рядом с отчётом пишется <report>.ownership.json; после
# прогона родитель проверяет, что не осталось ни одного своего контейнера, тома, сети,
# тега или каталога. Если прогон убили, то же самое делают явно:
#   scripts/compose-e2e/run.sh --report F --check-ownership
#   scripts/compose-e2e/run.sh --report F --recover
# Уборка трогает только имена, выведенные из nonce этого прогона, и отвергает
# подменённый заголовок; чужие ресурсы и общий кэш не удаляются. Отчёт обычного прогона
# (--jobs 1) не меняется.
#
# Случаи обновления сравнивают схему прежнего выпуска со схемой кандидата:
#   update_between_releases     с миграцией — дамп pre-*, attempt.json и данные на новой
#                               схеме; без миграции — те же данные и образы кандидата, дампы
#                               и attempt.json не меняются (в деталях "migration": false);
#   update_retry_after_failure  повтор после упавшей миграции; без миграции ронять нечего —
#                               статус not_applicable, --allow-skip для него не нужен.
# Схема кандидата ниже прежней — провал обоих.
#
# Случаи обновления кнопкой (updater_*) ставят прежний выпуск с обновлялкой и ведут его на
# кандидата через локальный сервер выпусков (release-server.py) и локальный реестр образов:
#   updater_between_releases             заявка через API хаба; данные, версии всех служб,
#                                        *.prev и override владельца с ~ и относительным bind;
#   updater_restores_on_init_failure     init цели выходит 3 до миграций — файлы вернулись,
#                                        прежний выпуск работает;
#   updater_no_restore_after_migrations  init падает после успешного bootstrap (метка в
#                                        журнале init) — исход липкий, отката нет, следующая
#                                        цель получает no_restore, а повтор починенной цели
#                                        проходит; без миграции схема и backups не меняются;
#   updater_cross_version                старый serve запускает helper нового выпуска.
# Без --previous-images эти случаи пропускаются, как и при прежнем выпуске без updater
# (release.sh добавляет их в --allow-skip: это первый выпуск с кнопкой).
#
# Нужны docker с compose, jq, python3, node (случаи обновления берут команды из
# web/src/lib/updates/compose.ts), espeak-ng для клипа диктовки и setfacl: без
# DAC_OVERRIDE доступ updater'а к `.env` и оверлеям даётся ACL, а не режимом.
# Случаи updater_* сами поднимают реестр registry:2 на 127.0.0.1 и пушат в него образы
# кандидата.
# Окружение:
#   E2E_NPM_CACHE                     кэш локального реестра npm (/tmp/aio-test-npm-cache);
#   CANTERLOT_E2E_SPEECH_MODEL_REPO   репозиторий образа модели диктовки, по умолчанию
#                                     ghcr.io/fenicu/canterlot-speech-model;
#   E2E_KEEP=1                        не гасить стенды, реестр и не удалять рабочий каталог;
#   E2E_TRACE=1                       печатать длительность каждой команды docker compose.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
exec python3 -B -u "$here/checks.py" "$@"
