# Разработка и структура

Краткие правила для агентов, которые разрабатывают canterlot, — в [AGENTS.md](../AGENTS.md) (`CLAUDE.md` его импортирует); этот документ даёт подробности.

## Структура

| Путь | Назначение |
| --- | --- |
| `web/` | Статический клиент SvelteKit: токены, тема, примитивы, StageTrack, типизированный HTTP, журнал операций, черновики, загрузка вложений, синхронизация WSS в `src/lib/sync`, FakeHub в `testing/fake-hub`, лента чата, поле ввода, оболочка и список сессий, экраны машин, истории лимитов, настроек и истории изменений, платформа `src/lib/pwa` (установка, обновление по version.json, очистка), манифест и иконки приложения, unit и браузерные проверки |
| `crates/canterlot-journal/` | Локальный журнал команд и событий воркера |
| `crates/canterlot-pki/` | УЦ установки и сертификат gRPC хаба: общий код `canterlot-ctl` и `canterlot-hub bootstrap` |
| `crates/canterlot-dbtools/` | Проверенный дамп базы (`.partial`, `pg_restore --list`, полное чтение, переименование): общий код `canterlot-ctl` и `canterlot-hub bootstrap` |
| `crates/canterlot-ctl/` | Утилита `canterlot`: грамматика команд, расположение файлов установки, состояние хоста, записи операций и блокировка, загрузка и проверка релизов, запуск команд |
| `crates/canterlot-proto/` | Типы protobuf, контракты gRPC и локального IPC управляющей службы с сопровождением |
| `crates/canterlot-worker/` | Воркер: TLS-сеанс, журналы, сопровождение исполнений, адаптеры и `machine/{metrics,limits}` |
| `crates/canterlot-hub/` | Хаб: PostgreSQL, gRPC-сервер, диспетчер, outbox, факты агента и данные машин |
| `crates/canterlot-hub/src/{runs,limits}.rs` | Ходы, расход по моделям и агентам, снимки лимитов и история |
| `crates/canterlot-hub/src/provider_status.rs` | Опрос страниц статуса Anthropic и OpenAI (statuspage) и ленты статуса OpenCode, уровень по компонентам харнесса, хранение и событие `provider_status_changed` |
| `crates/canterlot-hub/src/{crunch.rs,http/crunch.rs}` | Правила лимитов: удержания «кранча», недельный резерв, пробуждение после сброса, опрос лимитов, `spend-reserve` |
| `crates/canterlot-hub/src/{machine_info,singleton}.rs` | Каталог и метрики машин, проекция доступности и блокировки фоновых служб |
| `crates/canterlot-hub/src/http/` | HTTP хаба на axum: вход по заголовку прокси, CSRF и Origin, ошибки, `healthz`/`readyz`, `me`, `config`, OpenAPI |
| `crates/canterlot-hub/src/{background,dberr}.rs` | Единое место запуска фоновых служб; безопасное описание ошибок базы данных |
| `crates/canterlot-hub/src/{activity,bus,scheduler}.rs` | Проекция активности и непрочитанного, шина уведомлений и транзакционный планировщик |
| `crates/canterlot-hub/src/rescue.rs`, `migrations/0116_hung_rescues.sql` | Спасение хода, зависшего в генерации: единое условие `activity::hung_turn`, окно наблюдения по выборкам CPU, эпизод по ходу и прогрессу, охранный interrupt, толчок автопинка теми же проверками, подтверждение квитанцией воркера, заметка родителю после фиксации, карточка с кнопками по эпизоду; таблица свидетельств по харнессам `evidence_policy` |
| `crates/canterlot-hub/src/{conversations,groups,preview}.rs` | Создание сессий, атрибуты, группы и их значки, список, превью последнего ответа и прочитанность |
| `crates/canterlot-hub/src/{search,http/search,session_tools/search}.rs` | Поиск по истории: ответы агента и сообщения ленты через частичные индексы GIN миграции 0075, `POST /api/v1/search` и инструмент `history_search` |
| `crates/canterlot-hub/src/{presets,http/presets,grpc/agent}.rs`, `migrations/0021_instruction_presets.sql`, `migrations/0022_conversation_presets.sql` | Пресеты инструкций: версии текста, CRUD API, события, снимок, стартовый пресет исполнителя и вызовы инструментов агента (`presets.list`, `presets.save`, `presets.apply`) |
| `crates/canterlot-worker/src/adapter/{canterlot_mcp/,codex/home.rs}` | MCP-сервер canterlot (разрешения, вопросы, лимиты, инструменты пресетов) и собственный `CODEX_HOME` для пресетов, кроме «Как у владельца», плюс изолированные дома делегированных сессий |
| `crates/canterlot-hub/src/http/{conversations,groups,machines,limits}.rs`, `migrations/0023_machine_workdirs.sql`, `migrations/0026_machine_home_dir.sql` | HTTP сессий и групп, чтение машин, лимитов и недавних каталогов: хаб запоминает до 20 проверенных каталогов на машину и отдаёт последние 3, домашний каталог воркера приходит в отчёте машины; лист «Как у владельца» читает глобальные файлы и память с живой машины (`GET /api/v1/machines/{id}/owner-instructions` и `.../file`, возможность `owner_instructions_v1`, в базе не кэшируется) |
| `crates/canterlot-hub/src/requests.rs`, `migrations/0018_requests.sql`, `migrations/0024_decision_unconfirmed.sql` | Запросы агента и разрешения: таблица requests (с состоянием `decision_unconfirmed`), первый ответ побеждает, команда `deliver_decision` через outbox, `POST /api/v1/conversations/{id}/requests/{id}/decision`, события `request_opened`, `request_decided`, `request_transmitting`, `request_closed`, удержание очереди и активность `WaitingForUser` |
| `crates/canterlot-hub/src/todos.rs`, `migrations/0028_agent_todos.sql` | Список задач агента: последний полный список каждой дорожки, отсечение устаревших ревизий, снимок и событие `todo_updated` (pilot.md §12.2) |
| `crates/canterlot-hub/src/background_tasks.rs`, `migrations/0033_background_tasks.sql` | Фоновые задачи агента: последнее состояние каждой задачи по `(conversation_id, task_id)`, связь с блоком вызова, отсечение устаревшего, признак хода, начатого самим CLI, в `executions.wake_turn` |
| `crates/canterlot-hub/migrations/{0019_blocks_approved_by,0025_blocks_approved_by_check}.sql` | Отметка блока `approved_by`: единственное допустимое значение `cli_policy` (действие разрешено политикой самого CLI без запроса), прочие при накате обнуляются, остальное отсекает CHECK |
| `crates/canterlot-hub/src/deletion.rs`, `migrations/0027_conversation_tombstones.sql` | Удаление остановленной сессии одной транзакцией: надгробие без содержимого, скрытые заглушки в журналах владельца, освобождение файлов после commit, подтверждение поздних записей журнала без применения; на машине остаются журналы, копии вложений и история CLI |
| `crates/canterlot-worker/src/exec/{group,lost}.rs`, `crates/canterlot-hub/migrations/0037_resolve_owner_lost.sql` | Выход из `owner_lost`: сверка группы после смерти сопровождения (сессия, метка в окружении, снимок `group.json`), доотправка его журнала, `failed(supervisor_died)` и `stopped(machine_rebooted)`, решение владельца `POST /api/v1/conversations/{id}/resolve-owner-lost` (возможность `owner_exit_v1`) |
| `crates/canterlot-hub/src/compactions.rs`, `migrations/{0038_compaction_timeline,0039_close_open_compactions}.sql` | Сжатие контекста строками ленты `compaction`, закрытие незавершённых у остановленных исполнений |
| `crates/canterlot-hub/migrations/0040_monthly_limits.sql` | Месячное окно лимитов (OpenCode Go) |
| `crates/canterlot-hub/migrations/0042_block_files.sql` | Файлы, отданные агентом через `share_file`: строка `block_files` и готовое вложение |
| `crates/canterlot-hub/migrations/{0043_run_working,0046_run_working_union}.sql` | Рабочее время хода: длительность без ожидания владельца (открытых запросов) внутри хода |
| `crates/canterlot-hub/migrations/{0044_steer_input,0045_input_revision}.sql` | «Отправить сейчас» (команда `steer_input`) и правка ввода в очереди по ревизии |
| `crates/canterlot-hub/migrations/{0041_queue_run_slot_since,0047_dispatch_claim}.sql` | Начало текущего хода для «Подвисла?» и граница выдачи: команду, выбранную outbox, больше не правят |
| `crates/canterlot-hub/src/session_tools/`, `crates/canterlot-hub/src/http/session_tools.rs`, `crates/canterlot-hub/migrations/0035_session_tools.sql` | Межсессионные инструменты модели (`pilot.md` §12): `settle` (устоявшееся состояние и отпечаток), `subs` (подписки), `jobs` и `summary` (событие и итог), `access`, `origin`, `read`, `send`, `spawn`, `whitelist`, `wait`, `accept`; белый список и приём результата по HTTP |
| `crates/canterlot-worker/src/worktree.rs`, `crates/canterlot-worker/src/supervisor/git_facts.rs` | Отдельная рабочая копия делегированной сессии (подготовка и уборка) и факты git на конец хода |
| `crates/canterlot-hub/src/session_tools/plan.rs`, `crates/canterlot-hub/migrations/0115_plan_tasks_archived.sql` | Архивация завершённых задач доски плана: `plan.archive` по номерам или сразу все, автоархивация старых и самых старых завершённых при нехватке места, компактный `plan_list` с `include_archived` и `number` |
| `crates/canterlot-worker/tests/it/session_tools_e2e.rs` | Сквозные сценарии межсессионных инструментов: запуск в копии, подписки, одобрение, приём, цикл и перезапуски |
| `crates/canterlot-hub/migrations/0020_midsession_effort.sql` | Признак `settings_midsession_effort` харнесса в каталоге машины: можно ли менять усилие у идущего исполнения (по умолчанию да; `false` присылают воркеры, чей харнесс меняет усилие только перезапуском) |
| `crates/canterlot-hub/build.rs` | Пересборка встроенных миграций при добавлении SQL-файла |
| `crates/canterlot-hub/src/{snapshot,history}.rs` | Транзакционные снимки с границей журнала, история по scope_seq, блоки, ходы и делегирование |
| `crates/canterlot-hub/src/{subscriptions.rs,http/ws.rs}` | WSS canterlot.v1: подписки по курсору, pull-based pump, слияние дельт и отключение зависшего клиента |
| `crates/canterlot-hub/src/http/{snapshot,history}.rs` | GET снимков, истории и диапазона событий с заглушками внутренних видов |
| `docs/api/events.schema.json` | JSON Schema 2020-12 событий браузера и кадров canterlot.v1 |
| `crates/canterlot-hub/src/http/scheduled.rs` | Создание, список, изменение и отмена отложенных сообщений |
| `crates/canterlot-hub/src/{attachments/,http/attachments.rs}` | Вложения хаба: загрузка частями в staging, проверенная надёжная публикация, метаданные, привязка к вводу, сборщик и безопасная выдача |
| `crates/canterlot-hub/src/grpc/attachments.rs` | Выдача вложений машине через `FetchAttachment`, возобновление по смещению и ограничение потоков |
| `crates/canterlot-worker/src/attachments.rs` | Загрузка вложений с возобновлением, проверка SHA-256 и надёжная публикация в каталоге исполнения |
| `crates/canterlot-hub/src/{media.rs,grpc/media.rs,http/media.rs}`, `migrations/0015_block_media.sql` | Картинки, на которые смотрел агент: приём `PutMedia`, надёжная публикация, ссылка из блока по записи `BlockMedia`, выдача `GET /api/v1/media/{id}` |
| `crates/canterlot-worker/src/media.rs` | Копия картинки в каталоге исполнения: тип по сигнатуре, размеры, SHA-256; загрузка на хаб с повторами |
| `crates/canterlot-worker/tests/it/exec_media.rs` | Сквозные проверки картинок: ссылка только после публикации, перезапуски хаба и воркера, пропуск крупных и чужих файлов, независимость SJ и управления |
| `crates/canterlot-worker/tests/it/pilot_e2e.rs` | Сквозные сценарии пилота через HTTP и WSS: настоящий хаб, воркер, сопровождение и синтетический CLI |
| `crates/canterlot-hub/tests/it/contract_coverage.rs` | Заморозка контракта: таблицы `api.md` против OpenAPI и схемы событий, ключ идемпотентности у каждого изменяющего маршрута |
| `docs/api/openapi.json` | Машиночитаемый контракт API, генерируется `scripts/gen-openapi.sh` |
| `scripts/{gen-openapi,check-proxy}.sh` | Перегенерация OpenAPI; приёмка Caddy и собственного входа хаба |
| `docs/adr/0004-browser-auth-forward-auth.md` | Вход браузера через прокси с forward-auth (заменено ADR-0005) |
| `docs/adr/0005-owner-sign-in.md` | Собственный вход владельца: сеансы, пароль, восстановление, защита от перебора |
| `spikes/` | Прототипы этапа 0, не продуктовый код |
| `docs/stage0/` | Отчёты этапа 0: матрица возможностей, доказательства, ограничения |
| `crates/canterlot-proto/src/harness.rs` | Единая таблица харнессов и провайдеров |
| `docs/design/api.md` | Контракт API пилота: представление данных, ошибки, маршруты, виды событий, покрытие экранов |
| `docs/design/` | Автоматы состояний, правила идемпотентности и протоколы восстановления |
| `docs/adr/` | Решения по архитектуре и их обоснования |
| `docs/features.md` | Полный перечень возможностей интерфейса и инструментов агента |
| `docs/deploy/` | Развёртывание: пилотный контур (`pilot.md`), установка из готовых архивов (`release-archives.md`), образец значений стенда |
| `docs/screenshots/`, `web/e2e/screenshots/readme.spec.ts` | Картинки README и спека, которая их снимает на выдуманных данных |

## Тулчейн

- Rust 1.100.0 (закреплён в `rust-toolchain.toml`)
- protoc 36.2
- Node.js 24 LTS (сборка PWA)

## Разработка

Проверки идут через `cargo-nextest` (`scripts/install-tools.sh` ставит готовый бинарник; `check.sh` делает это сам). Там же живёт закреплённый `hadolint` для образов compose: он ставится в версионированный каталог кэша (`$CANTERLOT_TOOLS_CACHE`, иначе каталог под домашним кэшем), а в контейнере гейта при `CARGO_HOME=/cache/cargo` — в `/cache/cargo/canterlot-tools` на смонтированном кэше, поэтому готовый бинарник переживает прогоны с эфемерным HOME. Уже лежащий в кэше файл перед использованием сверяется с закреплённой суммой: плохой, ссылочный или неисполняемый останавливает проверку, а не перезаписывается молча. Три уровня:

- `scripts/check.sh --fast` — для небольшой правки и для помощников по ходу задачи: fmt, clippy со всеми фичами, тесты изменённых крейтов и тех, кто от них зависит (для изменённого файла `tests/it/x.rs` только модуль `x` в бинарнике-группе `it_<group>`, корень группы и `support/` — все группы), первая же ошибка останавливает прогон; в вебе svelte-check, eslint, токены и vitest по изменённым файлам. Сгенерированные типы API сверяются только когда менялся контракт или сами типы.
- `scripts/check.sh` — полная, перед слиянием в main: сравнивает с main и пропускает Rust, если менялись только web или документы, и web, если менялся только Rust; файлы `docs/api/*` (сгенерированные контракты), `scripts/*` и `.config/*` включают обе половины. `--all` отключает выбор по путям, `--base REF` меняет основу сравнения. Один clippy `--all-targets --all-features` идёт в отдельном каталоге `${CARGO_TARGET_DIR:-target}/lint` одновременно с тестами (внешний `CARGO_TARGET_DIR` не оставляет `target` в рабочей копии); сборка без фич только проверяется `cargo check`, и из её тестов запускается единственный собственный: синтетический адаптер отключён. `canterlot-speech` идёт отдельно от прогонов `--all-features`: он собирает transcribe.cpp (нужны `cmake` и C++), а ONNX Runtime грузит в рантайме; его clippy и тесты запускаются `-p canterlot-speech`, в `--fast` — только когда менялся крейт, `Cargo.lock` или `scripts/check.sh`. Тест с настоящим пакетом GigaAM без переменных пропускается: `CANTERLOT_SPEECH_MODEL_DIR=<каталог gigaam-ml2-s320> CANTERLOT_SPEECH_ORT=<libonnxruntime.so.1.23.2> CANTERLOT_SPEECH_REFERENCE=<reference.json> [CANTERLOT_SPEECH_CLIPS_DIR=<клипы>] [CANTERLOT_SPEECH_DEVICE=cpu] cargo test -p canterlot-speech --release --test real_model -- --nocapture`.
- `scripts/check-web.sh` — сверка сгенерированных типов API, svelte-check, eslint, token lint, vitest, проверка сборки и прокрутки в Chromium. В режиме `--fast` нет сборки и браузера. Флаг `--stack` на состав проверок не влияет.

### Прокрутка в полном гейте

Перед первым локальным прогоном и при обновлении Playwright выполните в `web/` команды
`npm ci` и `node_modules/.bin/playwright install --with-deps --only-shell chromium`.
Для установки системных пакетов нужны права администратора. Если они уже установлены,
достаточно `node_modules/.bin/playwright install --only-shell chromium`.
В образе раннера браузер и библиотеки ставятся при сборке, пользователь гейта читает
их из `/opt/ms-playwright`. Контекст Docker ограничен каталогом `docker/gate`.
При обновлении Playwright меняйте `PLAYWRIGHT_VERSION` в его Dockerfile вместе
с `web/package-lock.json`. Сверка состава гейта проверяет совпадение версий,
а Dockerfile входит в тег образа.

После `vitest.build` скрипт `scripts/gate/scroll.py` проверяет версию свежей сборки
`VITE_UI_TESTS=1` и запускает только `e2e/ui/scroll-live-tail.spec.ts` в проекте
`phone` с одним процессом без повторов. Используется FakeHub. Сервер слушает
`127.0.0.1` на порту `PORT` (по умолчанию 4173), не переиспользует другой сервер
и не пересылает запросы или соединения WebSocket в хаб.

Обязательные метки перечислены в `scripts/gate/scroll-cases.txt` без начального
`@`. Для каждой нужен ровно один успешный результат в отчёте Playwright.
При добавлении сценария обновите и метку в тесте, и список по алфавиту.
Пропуск, пустая выборка или отсутствие браузера проваливают веб-шаг.
При `--from-job`, получении результата раннера и повторном использовании веб-шага
гейт сверяет `scroll_passed` в `web.log` и `state.tsv` со списком и проверяет
нулевой код веба в состоянии и сводке. Обе схемы выпуска требуют этот список
в аттестации. При потере доказательств нужен новый полный прогон.

Для отдельной сверки геометрии в Firefox установите его командой
`node_modules/.bin/playwright install --with-deps firefox` в `web/`.
На той же сборке выполните
`FAKE_HUB_ONLY=1 node_modules/.bin/playwright test e2e/ui/scroll-live-tail.spec.ts --project=desktop --grep '@(collapse|prepend|follow)-' --workers=1 --trace=off`.
Эта проверка не входит в гейт.

### Разовая проверка экрана в браузере

Через Playwright можно открыть любой экран в браузере без окна и снять снимок.

1. Соберите клиент: `cd web && npm run build`.
2. Установите нужные браузеры в `web/` командой `node_modules/.bin/playwright install chromium firefox`. Другой путь к кэшу задаёт переменная `PLAYWRIGHT_BROWSERS_PATH`.
3. Положите одноразовую спеку в `web/e2e/tmp/` (каталог не отслеживается git). Для вторичного экрана используйте `bootSecondary` из `e2e/ui/secondary-fixture.ts`, для любого экрана с готовыми данными — `bootScreen` и `SCREENS` из `e2e/parity/states.ts`.
4. Запустите её: `npx playwright test e2e/tmp/<name>.spec.ts --project=phone --workers=1` из `web/`.
5. Посмотрите снимок и удалите файл спеки.

### Скриншоты README

Картинки `docs/screenshots/*.png` снимает `web/e2e/screenshots/readme.spec.ts` на FakeHub с закреплёнными часами: `cd web && npm run build && npm run screenshots`. Кадры телефона — 390×844 при плотности 2, кадры стола — 1600×1000 при плотности 2 (от 1600 px ширины правая панель плана и делегатов открыта сама). Если установлен `oxipng`, спека сжимает PNG сама.

Данные в спеке выдуманы целиком: проект `lighthouse` (бэкенд интернет-магазина), машины `workstation` и `mini`, каталог `/srv/lighthouse`, каталог моделей OpenCode из `opencode-go` и OpenRouter. Ответы, которых FakeHub не знает (модели OpenCode и MCP-серверы на карточке машины), спека подставляет сама через `page.route`. Настоящие имена хостов, адреса, пути домашних каталогов и идентификаторы в спеку и на картинки не попадают. После прогона откройте каждый PNG: текст не обрезан, нет индикаторов загрузки и случайных пустых состояний, размеры кадров одинаковы. Файл, на который README больше не ссылается, удаляется из репозитория.

### Обвязка выката, храповик и пул тестов

Обвязка выката (`scripts/deploy/tests/run.sh`: юнит-проверки `lib.sh`, затем наборы параллельно, а рядом с ними фоном shellcheck, синтаксис python и статическая проверка pipe-lint; провал любой из них валит прогон) идёт несколько минут, поэтому в `--fast` она запускается только когда diff затронул `scripts/deploy/**`, `scripts/release.sh`, `scripts/check-proxy.sh`, `scripts/check-version.sh`, `scripts/lease.sh`, `scripts/publish-release.sh`, `scripts/compose/**` или `docker/compose/build-*.sh`; иначе печатается одна строка `deploy: skipped`. `scripts/gate.sh` запускает те же наборы отдельным шагом между `check.sh --all --no-web` и `check-web.sh`: они содержат тайминги и не должны идти рядом с тяжёлыми проверками. Diff для гейта берётся от последнего тега `vX.Y.Z`, а без тега наборы идут всегда. Аттестация гейта пишет `deploy_exit=0` или `deploy_exit=skipped`; `release.sh ship` принимает оба. Наборы быстрого пути выпуска без миграций — `fastpath`, `fastcutover`, `fastguards`, `release-fast`: в них только развилки быстрого пути, а общие с полным путём гарантии проверяют `cutover` (второй проход счастливого пути с `--fast`) и `release` (описание — §11.6 `docs/deploy/pilot.md`). Выбор проверяет `scripts/deploy/tests/test-changed.sh` (набор `changed`), а ограничить прогон можно `RUN_SUITES="…"`.

Проверки гейта без сети и docker (`scripts/gate/test.sh`, около 20 с) `scripts/check.sh` запускает в быстром и полном режиме, когда diff затронул `scripts/gate*`: `scripts/gate.sh`, `scripts/gate-coverage.sh`, `scripts/gate-remote.sh` или каталог `scripts/gate/`, — либо `scripts/deploy/traps.sh` (его подключает `runner-gate.sh`); при неизвестном diff — всегда; иначе печатается строка `gate tests: skipped`. В `--all`, то есть в самом гейте, их нет: правку гейта проверяет `check.sh` её автора.

Храповик флейковых паттернов (`scripts/flaky-ratchet.py`) не пускает в тесты новые рискованные конструкции: сон (`tokio::time::sleep`, `std::thread::sleep`), замер времени (`Instant::now`, `SystemTime::now`; `Utc::now` для данных в базе не считается), голый `#[ignore]`, `page.waitForTimeout`, `setTimeout` в ожидании, `test.skip`/`test.fixme` без причины, `retries` без пометки `QUARANTINE` в вебе и `.config/nextest.toml`. Счётчики лежат по правилу и файлу в `scripts/flaky-ratchet.baseline.json`: рост в любом файле валит проверку, уменьшение только печатает подсказку. `scripts/check.sh` гоняет храповик вместе с его самотестами (`scripts/test-flaky-ratchet.py`) в быстром и полном режиме. База переписывается только явно: `python3 scripts/flaky-ratchet.py update` сохраняет меньшие значения и удаляет исчезнувшие файлы, а повышение требует `python3 scripts/flaky-ratchet.py update --allow-increase <файл> <правило> "<причина>"` — причина попадает в базу. Исправление одного файла не оплачивает появление паттерна в другом. Комментарии и строковые литералы не считаются; в Rust-исходниках считаются только `#[cfg(test)]`-модули, в `crates/*/tests/**` — весь файл.

Адреса `resolved` в отслеживаемых `package-lock.json` проверяет `scripts/lockfile-registry-check.py` (самотесты в `scripts/test-lockfile-registry-check.py`): любой адрес не с `https://registry.npmjs.org/` валит проверку, скрипт печатает файл и первые строки. Причина проверки: приватное зеркало npm в локальной сети делегата однажды записало в `web/package-lock.json` 113 таких адресов. Лечится заменой origin через `sed` (подсказка печатается вместе с ошибкой); хеши `integrity` остаются верными, потому что зеркало лишь проксирует npm. `scripts/check.sh` гоняет проверку в быстром и полном режимах сразу после храповика. Чтобы `npm install` не брал зеркало из пользовательских настроек, `web/.npmrc` закрепляет публичный реестр.

Все тесты всех бинарников идут одним пулом, процесс на тест (`.config/nextest.toml`): потоков по числу ядер (`CANTERLOT_TEST_THREADS`); вдвое больше ускоряет пул, но рядом с линтом ломает тайминги тестов с сопровождением. Лимиты внутри процесса в таком режиме не работают, поэтому тяжёлые сценарии с сопровождением ограничены группой `heavy-e2e`, а три теста на голодание управляющего канала идут по одному и занимают часть пула (группа `starvation`). Долгие тесты видны в итоге как SLOW, `scripts/slowest-tests.py` печатает самые долгие. Повтор упавшего теста разрешён только для карантина: записи помечены `QUARANTINE` с причиной в `.config/nextest.toml` и в тестах, `scripts/list-quarantine.sh` их перечисляет, а `.superpowers/carry/flaky-tests.md` хранит историю; остальные тесты молча не перезапускаются. `cargo test` по-прежнему работает, но без групп. Сквозные сценарии пилота: `cargo nextest run --workspace --exclude canterlot-speech --all-features -E 'binary(it) & test(/^pilot_e2e::/)'`; процессы сопровождения и синтетического CLI тест убивает при завершении. Стенд с настройками как у `serve` (лимиты, активность, планировщик, хранилище вложений) собирает `testkit::spawn_test_hub_with`. Перед запуском `scripts/reap-stray-tests.sh` снимает тестовые супервизоры этой копии старше 30 минут: они намеренно переживают воркера, поэтому убитый прогон оставляет их работать. Там же он удаляет каталоги `/dev/shm/canterlot-test-*` старше шести часов, если ни у одного живого процесса нет в них рабочего каталога или открытого файла: `TempDir` снимает их при обычном завершении теста, а убитый по таймауту прогон оставляет их в памяти. Самотест `scripts/test-reap-stray-tests.sh` (его зовёт `check.sh`) работает только во временном каталоге через `REAP_SCRATCH_ROOT` и настоящий `/dev/shm` не трогает. Каждая пересборка оставляет старые копии тестовых бинарников; `scripts/prune-target.sh` (его зовёт каждая проверка, включая `--fast`, и при падении тоже) убирает все, кроме свежих. После `check.sh --all` скрипт удаляет и `target/debug/incremental` своей копии: при тех же исходниках это ничего не пересобирает, а следующая правка один раз соберёт изменённые крейты без инкрементального кэша. Сборка тестов гейта с `CARGO_INCREMENTAL=0` проверена и отвергнута: переключение режима само не пересобирает, но держит вторую копию тестовых бинарников (`deps` 26 ГБ против 19), а `prune-target.sh` удаляет инкрементальный вариант, и следующий `--fast` перелинковывает четыре крейта (71 с).

Нагрузочные проверки вынесены в профиль `stress` (`.config/nextest.toml`): группа `starvation`, `crunch::lock_order_has_no_deadlocks_across_ingest_dispatch_scheduler_and_http`, `crunch::create_racing_reserve_entry_always_ends_held`, `attachments_gc::gc_never_removes_blob_under_concurrent_link`, `sj_ingest::wave2_n2_sj_batch_and_stop_share_lock_order` и `sj_ingest::sj_ingest_cost_does_not_grow_with_block_size`. Обычный профиль `default` (и `fast`) группу `starvation` и `sj_ingest_cost` не запускает, а круговые тесты идут с коротким числом кругов — по умолчанию 10, чтобы гейт не зависел от нагрузки; `--profile stress` запускает ровно эти тесты с полным числом кругов. Число кругов задаёт `CANTERLOT_STRESS_ROUNDS`, он перекрывает оба значения. `scripts/gate.sh` добавляет профиль отдельным шагом, когда версия в `Cargo.toml` — `X.Y.0` (минорный или мажорный выпуск), и по явному `--stress`; патч-выпуски его пропускают. Вручную: `cargo nextest run --workspace --exclude canterlot-speech --all-features --profile stress`.

В профиле `dev` зависимости собираются с `opt-level = 1`: SCRAM-аутентификация sqlx в неоптимизированной сборке стоила 0,3 с процессора на каждое подключение к тестовой базе. Инкрементальная сборка включена (кеш выходит на плато около 6 ГБ).

Спека на диске и IPC переживают релиз, который их записал: сопровождение живёт дольше воркера. `tests/it/spec_compat.rs` держит замороженную спеку старого релиза в `tests/it/fixtures/spec/`: при удалении или переименовании поля настройки адаптера добавляйте сюда спеку уходящего релиза. Совместимость со старым сопровождением проверяется вручную, без переменных тесты идут на текущем бинарнике: `CANTERLOT_OLD_RELEASE_BIN=<бинарник релиза> cargo test -p canterlot-worker --all-features --test it spec_compat::` (рукопожатие и журнал настоящего выпущенного бинарника; тест берёт из `tests/it/fixtures/spec/` спеку, которую бинарник принимает, поэтому для каждого выпуска с удалённым полем настройки нужна своя) и `CANTERLOT_E2E_SUPERVISOR_BIN=<бинарник старого коммита, собранный с --all-features> cargo test -p canterlot-worker --all-features --test it exec_e2e::` (весь сценарий на синтетическом CLI).

Обновление Pi проверяет `scripts/pi-upgrade-check.sh [<версия>|latest]`: ставит выпуск `@earendil-works/pi-coding-agent` во временный префикс npm, пишет фикстуры stage-0 во временный каталог, сравнивает их с закоммиченными без ids, меток времени, путей, портов заглушки и длительностей и гоняет `pi_live` против той же установки. `~/.pi/` и глобальный префикс npm не трогаются, временные каталоги удаляются. Код 0 — тесты прошли и фикстуры не изменились, 2 — тесты прошли, но фикстуры изменились (их список печатается), 1 — ошибка или упавшие тесты. Решение о `VERIFIED_VERSIONS` принимает оркестратор, скрипт его не меняет.

Перегенерация перечня лицензий зависимостей — `scripts/gen-licenses.sh` (обновляет `docs/licenses/THIRD_PARTY.md`).

Для тестов хаба нужны Docker и `strace` (регрессии порядка fsync); `strace` также используется сквозной проверкой долговечности каталогов worker. Из корня репозитория запустите PostgreSQL 18.6 и тесты:

```bash
scripts/test-db.sh up
source ~/.cargo/env
cargo nextest run --workspace --exclude canterlot-speech --all-features
```

База доступна на `127.0.0.1:55440`. Тестовые пользователь, пароль и база: `canterlot`.
Сервер пускает по TCP без пароля (`POSTGRES_HOST_AUTH_METHOD=trust`): SCRAM стоил клиенту 11–20 мс процессора на каждое соединение. Пароль в `DATABASE_URL` по-прежнему допустим, сервер его просто не спрашивает. Порт опубликован только на `127.0.0.1`, и это единственная граница доступа: подключиться может любой процесс этой машины. `up` пересоздаёт контейнер, если у него другой `max_connections` или в `pg_hba` осталась проверка пароля.
`DATABASE_URL` задан в `.cargo/config.toml`; переменная окружения позволяет использовать другую тестовую базу.
Каждый тест с базой получает свою базу, поэтому пользователю PostgreSQL нужно право `CREATEDB`. Тест хаба или воркера объявляется `#[tokio::test]` и первой строкой берёт `let pool = canterlot_hub::testkit::db().await;`: миграции хаба применяются один раз в шаблон `canterlot_tpl_<хэш набора миграций>` (его строит первый тест под advisory-замком, на сервере остаются текущий и один предыдущий), а тест получает `CREATE DATABASE … TEMPLATE`; клон удаляется, когда завершается поток теста (после рантайма теста), в том числе при панике. Тесты миграций (`hub_cli`, тесты с частичным набором миграций или без миграций) остаются на `#[sqlx::test(…)]` и прогоняют миграции сами; в `schema` с нуля идёт `migrations_apply_and_seed_works`, а проверки итоговой схемы и логики установки идут на клоне шаблона. Табличные случаи на одном клоне описаны в `tests/it/support/cases.rs`: перед каждым случаем `Snapshot` возвращает строки базы к снимку, схему случай возвращает сам.
Функции подготовки данных доступны с feature `testkit` и автоматически подключаются при тестировании хаба.
Параллельные рабочие копии на одной машине поднимают отдельный сервер: `CANTERLOT_TEST_PG_PORT=55441 scripts/test-db.sh up`.
Затем `DATABASE_URL=postgres://canterlot:canterlot@127.0.0.1:55441/canterlot cargo nextest run --workspace --exclude canterlot-speech --all-features`. Одной переменной порта для `cargo test` мало: `.cargo/config.toml` указывает на общую базу 55440. `scripts/check.sh` сам выставляет `DATABASE_URL` по `CANTERLOT_TEST_PG_PORT`, если `DATABASE_URL` не задан.
sqlx и `testkit::db()` называют тестовые базы по пути теста, поэтому две копии на одном сервере удаляли бы базы друг друга.
`down` и `psql` принимают ту же переменную.

Тесты дампа перед миграцией (`it/bootstrap.rs`) берут `pg_dump` и `pg_restore` из `PATH`, если они не старше сервера (PostgreSQL 18, как в гейте); иначе запускают клиент внутри контейнера тестовой базы через `docker exec`, поэтому база должна быть поднята `scripts/test-db.sh`.

```bash
scripts/test-db.sh psql
scripts/test-db.sh down
```

Данные контейнера хранятся в tmpfs и теряются при его остановке.

### Очередь тяжёлых задач

Тяжёлые прогоны одной машины встают в очередь воркера, а не толкаются: `scripts/check.sh` и `scripts/check-web.sh` перезапускают себя под `canterlot-worker lease run`, если аренда ещё не взята. `scripts/deploy/tests/run.sh` тоже берёт аренду `build`, когда его запускают отдельно; под `check.sh` или `gate.sh` он видит уже взятую и второй не берёт. Вид аренды:

- `gate` (весь станок) — `check.sh --all` и полный гейт;
- `build` (один слот) — всё остальное, в том числе обычный `check.sh` без флагов и обычный `check-web.sh`.

Ёмкость — `[machine].lease_slots` воркера (по умолчанию 2). Очередь FIFO по времени запроса с преимуществом гейта: пока ждёт гейт, сборка, пришедшая после него, не начинается раньше; сборка, пришедшая раньше, получает слот, если помещается. Пока ждёт, обёртка печатает в stderr одну строку и повторяет её при смене места: `canterlot lease: waiting for gate, position 2 (holders: build «check.sh --fast · <каталог>» 0190a1b2, build owner)` — метка `--label`, имя рабочего каталога и короткий номер исполнения (`owner` — процесс без метки исполнения, например терминал владельца). `canterlot-worker lease status` показывает держателей и очередь с pid обёртки и его состоянием (`T` — остановлен, например Ctrl-Z в терминале: такая аренда держится, пока процесс жив).

Флаг `lease run --strict` включает строгий режим: без воркера или сокета обёртка не запускает команду вне аренды, а ждёт (отказ сервера три раза подряд завершает её кодом 75). Так ждут своей очереди задачи на месте (`docs/configuration.md`); обычные вызовы флага не используют и ведут себя как прежде.

Ограничения ресурсов приходят командам через окружение. Бюджет `B = max(2, nproc · вес / слоты)` (гейт — `nproc`): `CANTERLOT_LEASE_BUDGET` и `CANTERLOT_TEST_THREADS` равны `B`, `CARGO_BUILD_JOBS` — `B`, но не больше уже заданного меньшего значения (воркер ставит сессиям 6). `check.sh` делит потоки сборки между параллельными линтом и тестовой сборкой: каждой `⌈CARGO_BUILD_JOBS / 2⌉`, тестам `B` потоков. В начале каждого прогона `check.sh` печатает `load1`, число ядер и номер аренды: гейт исключителен только среди арендованных задач, и эта строка объясняет ложные падения под чужой нагрузкой.

Аренда держится, пока жива обёртка (pid и время старта) и открыто её соединение с воркером; выданные аренды переживают рестарт воркера (`<data_dir>/leases.json`), а обёртка переподключается сама. Запись очереди на диск идёт вне замка состояния и в блокирующем пуле: медленный `fsync` не задерживает ответы аренде. В файл идёт и число ожидающих: если перед рестартом очередь была непустой, воркер три секунды не выдаёт слоты — ожидающие переподключаются шагом 250 мс, возвращаются на свои места по времени запроса, и сборка, пришедшая в это окно, не обгоняет ждущий гейт. Ожидающий, который так и не вернулся за три секунды, теряет место — это цена того, что очередь не хранится поэлементно. Воркер никого не убивает. Команда остаётся в сессии обёртки, а в её группе процессов — только когда терминал принадлежит группе обёртки, то есть при запуске на переднем плане из терминала: Ctrl-C, Ctrl-Z и `tcsetpgrp` команды работают как у обычного процесса. В исполнениях агента, скриптах и фоновых заданиях терминал обёртке не принадлежит, и команда получает свою группу процессов: групповой сигнал (`kill -TERM -<pgid>`, Ctrl-C, закрытие терминала) достаётся одной обёртке и приходит команде ровно один раз — пересланным. TERM и HUP пересылаются всегда, INT и QUIT — только в отдельной группе (там группа их не получила). Остаточный компромисс: при запуске на переднем плане из терминала групповой TERM и HUP по-прежнему доходят до команды дважды, от ядра и пересланные: отличить групповую доставку от адресной нельзя, а без пересылки `kill -TERM <обёртка>` не дошёл бы до команды; Ctrl-C в терминале и так достаётся команде один раз, потому что INT и QUIT обёртка не пересылает. В отдельной группе убийство группы обёртки (`kill -KILL -<pgid>`) команду не забирает: осиротевшую команду находит и завершает группа исполнения по сессии. Код выхода — код команды, смерть от сигнала повторяется тем же сигналом, 127 — команда не найдена, 2 — неверные аргументы. `kill -9` одной обёртки освобождает слот раньше, чем закончится команда.

Аренда никогда не мешает сборке. Без воркера, без пути к сокету, при отказе подключения (в том числе EACCES из песочницы), при сокете, который не отвечает дольше 60 с, при ошибке протокола и со старым бинарником без подкоманды `lease` (скрипты проверяют `"$bin" lease --help`) команда идёт без аренды с одной строкой в stderr, а `CANTERLOT_LEASE_HELD=unleased` не даёт вложенным скриптам пробовать снова. Внутри аренды (`CANTERLOT_LEASE_HELD` задан) `lease run` сразу запускает команду с одной строкой-пометкой: вложенный `check.sh` → `check-web.sh` слота не занимает. Бинарник ищется в `$CANTERLOT_WORKER_BIN` (воркер передаёт его исполнениям вместе с `CANTERLOT_LEASE_SOCKET`), затем `canterlot-worker` в `PATH`, затем установка воркера `$HOME/.local/opt/canterlot/current/bin/canterlot-worker`, если файл исполняемый: прод-юнит запускает воркер по этому пути, а в `PATH` его нет. В `CANTERLOT_WORKER_BIN` воркер кладёт абсолютный argv[0], если это исполняемый файл (ссылка `current/bin` переживает выкатку и чистку релизов), иначе свой `current_exe` без суффикса ` (deleted)`; сокет — в `$CANTERLOT_LEASE_SOCKET`, иначе `$XDG_RUNTIME_DIR/canterlot/lease.sock` (терминал владельца).

`CANTERLOT_NO_LEASE=1` отключает обёртку (для отладки). Очередь не защищает от обмана, у машины один владелец: подделанная метка `CANTERLOT_EXECUTION_GROUP` только неверно подписывает держателя, а `CANTERLOT_NO_LEASE=1` или `CANTERLOT_LEASE_HELD=x` только выводят прогон из очереди. `sudo`, `env -i`, `systemd-run` и `docker run` теряют метку и сокет: такой прогон идёт как `owner` или без аренды. Голый `cargo test`, набранный моделью, не арендуется. Во время обслуживания локальный запрет воркера закрывает и обычную обёртку, и запасной путь без бинарника или сокета (`scripts/lease.sh` и `lease run` завершаются кодом 75): скрипт проверяет и регистрирует запасной запуск через скрытую `canterlot-worker lease admission`, а без нового бинарника — тем же атомарным замком через Python; вложенный запуск внутри прежней выданной попытки продолжается по живому происхождению, а не по одной переменной; на открытом управляемом запрете устаревшая `CANTERLOT_LEASE_HELD` тоже попадает в регистрацию запасного запуска до exec/продолжения скрипта. Скан занятости воркера (`worker_activity_under`) считает отдельную локальную обёртку аренды под корнем воркера занятостью, но не трогает чужие корни и короткие запросы статуса.

Свой скрипт гейта (например `scripts/gate.sh`, который ставит зависимости веба один раз и зовёт `check.sh --all --no-web` и `check-web.sh`) берёт одну аренду `gate` на весь прогон, иначе между двумя гейтами в очередь вклиниваются сборки. Проще всего — обернуть запуск: `canterlot-worker lease run --kind gate --label gate -- bash scripts/gate.sh`. Чтобы скрипт делал это сам, первые строки после `set -euo pipefail`:

```bash
source /path/to/canterlot/scripts/lease.sh
lease_self_wrap gate gate bash "$(realpath "$0")" "$@"
```

Вложенные `check.sh` и `check-web.sh` видят `CANTERLOT_LEASE_HELD` и второй аренды не берут. `CANTERLOT_LEASE_DRY=1` печатает решение обёртки (вид и причину) и завершает скрипт без прогона: так тест `tests/it/lease_scripts.rs` проверяет классификацию.

## Гейт перед выпуском

Полный гейт перед выпуском — `scripts/gate.sh`. Он берёт одну аренду `gate` на весь прогон и проводит веб ровно один раз:

1. проверка зависимостей по OSV и один `npm ci` в `web/`;
2. `scripts/check.sh --all --no-web` — версия, fmt, clippy, nextest и `canterlot-speech`; флаг `--no-web` снимает только веб-этап, остальные шаги не меняются;
3. `cargo nextest run --profile stress` — нагрузочные тесты с полным числом кругов; шаг идёт при версии `X.Y.0` или с `--stress`, а патч-выпуски его пропускают (`stress_exit=skipped`);
4. `scripts/deploy/tests/run.sh` — только если с последнего тега `vX.Y.Z` менялась обвязка выката (на коммите, который сам уже помечен тегом, база — предыдущий тег, иначе diff был бы пуст; тега раньше нет — наборы идут); идёт отдельным шагом, чтобы тайминговые наборы не пересекались с тяжёлыми проверками, в аттестацию пишется `deploy_exit=0` или `deploy_exit=skipped`;
5. `scripts/build-release.sh --gate` — настоящая контейнерная сборка выпуска на HEAD (те же образ, `in-container.sh` и проверки состава, что у `release.sh ship`), но без тега, `origin` и публикации: результат во временном каталоге проверяется и удаляется, `dist` не остаётся. Шаг идёт только если с последнего тега `vX.Y.Z` (та же база, что у наборов выката) менялись входы сборки: `scripts/release-build/`, `scripts/build-release.sh`, `docker/release*`, `crates/canterlot-speech/` (transcribe.cpp собирается CMake), `rust-toolchain.toml`, `.cargo/` или внешние пакеты `Cargo.lock` (версии крейтов самого репозитория, которые правит подготовка выпуска, не в счёт). Без таких правок в аттестацию пишется `release_build_exit=skipped` и `release_build_note=входы сборки выпуска не менялись с последнего тега`. Если входы менялись, но собрать нельзя — нет docker, он не отвечает на `docker info` или гейт идёт в контейнере (`gate-remote.sh`, гейт на раннере: в нём docker только заглушка базы), — шаг пропускается с причиной (`release_build_exit=skipped`, `release_build_note=<причина>`, тот же текст в выводе и в `state.tsv` как `release_build_reason`), и тогда сборку нужно запустить вручную на машине с docker: `scripts/build-release.sh --gate` (чистое дерево, лог `.superpowers/gate/<sha8>/release-build.log` у гейта, у ручного запуска — в stdout). Провал сборки проваливает гейт, а `--rerun-failed` повторяет шаг целиком. `release.sh ship` принимает `release_build_exit=skipped`, а ненулевой код отказывает.
6. `scripts/check-web.sh` — сверка типов API, svelte-check, eslint, token lint, vitest, сборка PWA, `vitest.build` и прокрутка в Chromium.

Гейт гоняет веб ровно один раз и не собирает web отдельным шагом — `check-web.sh` собирает сам.

#### Предупреждения о зависимостях

Полный гейт на машине разработчика и в контейнере запускает
`python3 -I scripts/gate/advisories.py`. Этой же командой можно проверить обновление отдельно.
Нужны Python 3.11 или новее, curl и доступ к [OSV](https://google.github.io/osv.dev/api/post-v1-querybatch/).
В запрос попадают только экосистема, имя и версия каждого пакета из публичных реестров
в `Cargo.lock` и `web/package-lock.json`. Учитываются зависимости разработки, сборки и
всех платформ, в том числе пакеты вне текущего дерева сборки. Быстрая проверка гоняет
искусственные примеры без сети.

Код `advisories_exit=1` означает, что нужно разобрать предупреждение или пересмотреть
исключение. В `advisories.log` указаны пакет, версия и идентификатор. Сверьте бюллетень
и исправленную версию с реестром. Для Rust используйте `cargo update -p ИМЯ --precise ВЕРСИЯ`.
В `web/` обновляйте прямую зависимость через `npm install --save-exact ИМЯ@ВЕРСИЯ`
(для разработки добавьте `--save-dev`), транзитивную через `npm update --package-lock-only ИМЯ`.
Проверьте изменения lock-файла, сборку и затронутые тесты.

Если совместимого исправления нет, проверьте пути подключения в обычной сборке
и с `--all-features` (`cargo tree --workspace --locked -i ИМЯ`) или через `npm explain ИМЯ`.
После согласования внесите в `scripts/gate/exceptions.json` отдельную запись для точных
`ecosystem`, `name`, `version` и `id`. В `reason` укажите, почему предупреждение
не затрагивает этот способ использования. Даты `accepted` и `review` задаются по UTC
в формате ГГГГ-ММ-ДД. Исключение действует с первого дня до начала дня пересмотра,
не более 30 дней. Удалите запись при обновлении или отзыве предупреждения.
Просроченная и лишняя запись блокируют гейт.
Для выпуска 1.81.0 согласованы только три уведомления о прекращении поддержки
(`chrono`, `chrono-tz` и `humantime`). Дата пересмотра миграций для каждого пакета
в файле исключений — 26 января 2027 года. С начала этого дня исключения не действуют.
Остальные предупреждения по тем же версиям блокируют гейт сразу.

Код 2 означает, что проверка не завершена. Проверьте формат файлов, сеть, доступ к
`https://api.osv.dev/v1/querybatch` и полноту ответа. Устраните причину и повторите
`scripts/gate.sh --rerun-failed` на том же коммите. Успех проверки зависимостей можно
переиспользовать только в те же сутки UTC. Для нового коммита нужен полный прогон.

Порт тестовой PostgreSQL по умолчанию 55441 (`CANTERLOT_TEST_PG_PORT`), временный каталог — свой `/dev/shm/cg-XXXXXX` этого прогона (`CANTERLOT_GATE_TMPDIR` задаёт свой; путь должен быть коротким, иначе сокет исполнения не влезает в `SUN_LEN`), бинарник воркера для аренды — установка воркера в `$HOME/.local/opt/canterlot/current/bin/canterlot-worker` (`CANTERLOT_WORKER_BIN`); все три переменные перекрываются окружением.

TMPDIR в памяти нужен из-за fsync: e2e-тест воркера делает 90–160 fsync, а `/tmp` лежит на диске, который делят сборки других сессий, и один fsync там занимал от 2 до 470 мс. Каталог создаёт процесс гейта уже под арендой и убирает по точному пути при любом выходе (ловушка `EXIT`). Гейт остаётся на `/tmp`, если `/dev/shm` нет или он не пишется, если запуск пробного файла из него не проходит (noexec) или если свободно меньше 4 ГБ (пик TMPDIR полного прогона — 0,14 ГБ); выбранный каталог и причину отказа он печатает строкой `гейт <sha8>: TMPDIR=…`. Тесты, которым нужен путь вне `/dev` (`share_file` и проба пути отказывают во всём под `/dev`), берут каталог в `/tmp` сами. `scripts/gate/test.sh` подменяет корень швом `CANTERLOT_GATE_SHM`. `check.sh` и обычные прогоны TMPDIR не меняют.

Сводка в формате прежнего `result.txt` (sha, коды возврата и длительности шагов, включая `deploy`, строки nextest и первые упавшие тесты) печатается в stdout и пишется в `.superpowers/gate/<sha8>/` вместе с логами `advisories.log`, `npm-ci.log`, `check.log`, `stress.log`, `deploy.log` и `web.log`. При полном успехе, чистой рабочей копии в начале и в конце и неизменном HEAD гейт атомарно (временный файл и `rename`) пишет аттестацию `.superpowers/gate/<full sha>.ok` с sha, временем начала и конца, длительностями и строками сводки — её требует `release.sh ship`; из кодов шагов пропуск допускается только для `deploy_exit=skipped` и `stress_exit=skipped`. Грязная рабочая копия аттестации не даёт: гейт отказывается работать, пока его не попросят явно с `--no-attest` (тогда прогон идёт, аттестация не пишется). `.superpowers/` не отслеживается git.

Состояние каждого прогона пишется в `.superpowers/gate/<sha8>/state.tsv` строками
`<ключ><TAB><значение>`: `schema`, полный `sha`, `started`, `finished`,
`completed`, `mode`, `*_exit`, `*_duration_s`, `*_failed` (`ok`, `tests` или
`other`) и идентичности упавших тестов — `rust_fail=rust|binary|test`
(nextest JUnit) и `deploy_fail=deploy|suite` (файлы `.rc` набора).
Также в состоянии хранятся `rerun_of`, `rerun_done`, `flaky` и `tree`
(`clean` — дерево было чистым в начале прохода и осталось чистым на том же HEAD
в конце; иначе `dirty`).

`scripts/gate.sh --rerun-failed` читает состояние предыдущего завершённого
прогона ровно этого HEAD при чистом дереве, берёт ту же аренду `gate` и
перезапускает упавшие шаги и проверку OSV, если наступили новые сутки по UTC. Шаг с
`*_failed=tests` получает точный фильтр (`binary_id(=…) & test(=…)` для nextest,
`RUN_SUITES` для наборов выката), шаг с `*_failed=other` идёт целиком. Упавшие
тесты `canterlot-speech` (binary id `canterlot-speech` или `canterlot-speech::<цель>`)
`check.sh --all` гоняет отдельным запуском после воркспейса, поэтому и перезапуск делит
выбор: воркспейс идёт как `cargo nextest run --workspace --exclude canterlot-speech`,
речь — отдельным `cargo nextest run -p canterlot-speech` с тем же профилем; запуск без
своих упавших тестов пропускается, но второй всё равно идёт, если первый упал.
Веб-шаг при любом провале получает отметку `other` и повторяется целиком.
Каждая идентичность попадает в `rerun_done`;
повторный `--rerun-failed` для неё отказывает, а повторное падение проваливает гейт.
При успехе в аттестацию добавляются `rerun_of=<started первого прогона>` и
`flaky=<идентичность>` для тестов, прошедших только на перезапуске. В конце
печатается отчёт о нестабильных тестах с напоминанием про
`.superpowers/carry/flaky-tests.md`; гейт этот файл не редактирует.
`--no-attest` сохраняет работу и с полным прогоном, и с перезапуском.
Перезапуск с аттестацией принимает только состояние с `tree=clean`: проход
`--no-attest` на грязном дереве, проход, за который дерево стало грязным, и
состояние старого формата без этого ключа чистый коммит не доказывают, и
`--rerun-failed` отказывает с просьбой запустить полный гейт. Перезапуск
`--no-attest` после такого прохода идёт, но метку `dirty` наследует.
Чистота дерева и неизменный `HEAD` проверяются в начале прохода, после
каждого шага и в конце; проход, хоть раз увидевший грязное дерево или
другой `HEAD`, аттестацию не получает, даже если к концу дерево снова
чистое. Шаги идут в рабочей копии, а не в отдельной копии закреплённого
коммита: правка, сделанная и возвращённая внутри одного шага, этими
проверками не видна.

Что гейт состоит из тех же шагов, проверяет `scripts/gate-coverage.sh`: он сверяет по тексту скриптов шаги OSV, версии, Rust, речи, статики, vitest и Chromium (в том числе `npm run lint:tokens` в `check-web.sh`). `scripts/gate/test.sh` гоняет гейт на подменённых шагах `CANTERLOT_GATE_STEP_*` и настоящие команды не видит, поэтому сверка нужна отдельно; она идёт за доли секунды в каждом `scripts/check.sh`, в любом режиме, сразу после проверки лок-файлов, а значит и в гейте. Те же проверки доказывают паритет контейнерного пути: `scripts/gate/in-container.sh` не перечисляет шаги заново, а зовёт `scripts/gate.sh --no-attest` (с `CANTERLOT_NO_LEASE=1`), поэтому `scripts/gate-remote.sh` и гейт на раннере гоняют те же `npm ci`, `check.sh --all --no-web`, наборы выката и `check-web.sh`, без тестовых швов `CANTERLOT_GATE_*`; образ `docker/gate/Dockerfile` несёт `shellcheck` и `zstd` для наборов выката. Сверка падает, если контейнерный путь начал вызывать шаги сам, подменять их или перестал запускать наборы выката.

### Гейт на раннере

`job run` принимается только из терминала владельца (и из задачи, которую владелец сам подал на эту машину): из сессии агента, включая команду её `job_run`, воркер отказывает с `not_allowed`, и гейт на раннере падает с кодом задачи 2. Агент гейтит на раннере через `job_run` и пишет аттестацию `scripts/gate.sh --from-job` (см. «Гейт на раннере из сессии агента» ниже), а без раннера — `scripts/gate.sh --runner local` под `job_run` с арендой `gate`.

`scripts/gate.sh --runner prefer|local|auto|<имя машины>` по умолчанию (`prefer`) идёт на первого доступного статического раннера, а если такого нет — гейтит на этой VM (`local`, всё как выше, без изменений). `prefer` читает `[[runners.ssh]]` из конфига воркера `${CANTERLOT_WORKER_CONFIG:-$HOME/.config/canterlot/worker.toml}` через `tomllib`, как `scripts/deploy/verify.sh`, и в порядке записей проверяет `ssh -o BatchMode=yes -o ConnectTimeout=5 <ssh> true`. Выбор объясняется одной строкой: `гейт: раннер <machine> доступен — гейт идёт на нём` или `гейт: раннеров нет или они недоступны — гейт идёт на этой машине`. Нет конфига, записей или доступных раннеров — локальный гейт. Облако `prefer` не выбирает: оно стоит денег; для облака нужно явное `--runner`. Шов `CANTERLOT_GATE_RUNNER_PROBE` (команда, которой передаётся ssh-алиас, код 0 — доступен) заменяет пробу в тестах, без сети; в обычном прогоне он пуст. Явные `auto` и имя машины сохраняют прежний смысл. Не-локальное значение требует чистой рабочей копии (`--no-attest` её не отменяет) и берёт полный sha `HEAD`; аренду `gate` оно берёт на раннере, а не на VM:

```
canterlot-worker job run --title "Гейт <sha8>" --machine <значение> \
    --lease gate --timeout-minutes 240 --expected-minutes 45 --source <repo>@<sha> \
    --output .gate-out --wait -- scripts/gate/runner-gate.sh <sha>
```

Метка ядра `kernel-6.12` в задаче больше не требуется (решение владельца 23.11.2026): гейт идёт на первого доступного статического раннера, риск немногочисленных ядерно-зависимых тестов принят.

`scripts/gate/runner-gate.sh <sha>` работает в подготовленной носителем рабочей копии `<корень>/jobs/<домен>/<задача>`: проверяет `git rev-parse HEAD` против аргумента, находит корень по пути (без `<корень>/worker.toml` отказывает), собирает или берёт готовый образ `canterlot-gate:<hash Dockerfile + rust-toolchain.toml>` из `docker/gate/Dockerfile` этой же копии, создаёт (`docker create`) и затем запускает (`docker start --attach`) контейнер `canterlot-gate-<sha12>-<случайное>` (`--cpus` и `--memory` от `nproc` и `free` минус 2 ядра и 4 ГБ; TERM и INT делают `docker rm -f` по имени, и после отмены контейнер не остаётся, в какой бы момент она ни пришла) с кэшами `<корень>/cache/{cargo,target,npm}`, своим tmpfs на `/tmp` и оставляет `result.txt`, `state.tsv` и логи в `./.gate-out`. В `state.tsv` попадает строка `runner<TAB>имя` (`CANTERLOT_RUNNER_NAME`, иначе имя хоста). Код выхода — код гейта.

Рабочая копия задачи создаётся до очереди аренды, а `target` на раннере общий: без защиты копия с содержимым B и старым временем выглядит для Cargo свежей рядом с артефактами задачи A. Поэтому `scripts/gate/in-container.sh` после всех отказов предусловий и до первого вызова Cargo освежает время всех отслеживаемых файлов и их каталогов в `/src` (общий путь обоих контейнерных маршрутов, включая `scripts/gate-remote.sh`): содержимое, режим и чистота дерева не меняются, кэш зависимостей сохраняется, локальные крейты пересобираются. Отсутствующие файлы, жёсткие связи, ссылки в пути и пути под `.git`/`target`/каталогами результата — отказ запуска, а не тихий пропуск; саму ссылку-лист касаются по ней (`touch -h`), не переходя по ней наружу.

`gate.sh --runner` читает собранные `<каталог результатов>/.gate-out/result.txt`, `state.tsv` и `web.log` (каталог печатает `job run` строкой `canterlot job: outputs:`) и атомарно пишет `.superpowers/gate/<full sha>.ok` в прежнем формате плюс `runner=<имя, как его назвал раннер>`, только если result.txt называет этот sha8, `state.tsv` — этот полный sha с `tree=clean` и без тестовых швов, каждый шаг вышел с 0 (`deploy_exit=skipped` и `stress_exit=skipped` допустимы), код задачи 0, `HEAD` не сместился и дерево осталось чистым. Иначе называет причину и ничего не пишет. Копия собранного лежит в `.superpowers/gate/<sha8>/runner/`, а вывод `job run` — в `runner-job.out` и `runner-job.err` рядом. `release.sh ship` принимает такую аттестацию без изменений (набор `release` проверяет строку `runner=`). С явным `--runner auto|<машина>` перезапуск в v1 отказывается: такой гейт идёт целиком. При значении по умолчанию `prefer` поведение `--rerun-failed` другое: если на этом коммите есть локальное состояние `.superpowers/gate/<sha8>/state.tsv`, перезапуск идёт локально, как описано выше; если его нет (первый прогон ушёл на раннер, и его результаты лежат в `.superpowers/gate/<sha8>/runner/`), полный гейт повторяется через `prefer`. Обычная пара `scripts/gate.sh || scripts/gate.sh --rerun-failed` работает в обоих случаях.

Отмены у `job run` нет, и новых API хаба для неё не заведено: Ctrl-C (или TERM) на `gate.sh --runner` останавливает только ожидание, печатает идентификатор задачи, а сама задача на раннере продолжает работать (иначе она остановится по своему таймауту в 240 минут). Отменить задачу можно в PWA, в её карточке. Проверки без сети и без настоящего docker — `scripts/gate/test.sh` с подменами `scripts/gate/fake-worker` (`CANTERLOT_WORKER_BIN`) и `scripts/gate/fake-docker` (`CANTERLOT_DOCKER`).

#### Гейт на раннере из сессии агента

Внутри сессии canterlot `canterlot-worker job run` отказывает, поэтому гейт на раннере сессия ставит сама, а аттестацию пишет по его результатам:

1. MCP-инструмент `job_run` с `machine: "auto"` (метки выбирают раннер), `lease: "gate"`, `source: {repo, rev: <полный sha HEAD>}`, `outputs: [".gate-out"]`, `shell: "scripts/gate/runner-gate.sh <sha>"` (`--stress` добавляется после sha). `env` не передаётся: через него, например `CANTERLOT_DOCKER`, подменяется содержимое гейта.
2. Дождаться сообщения об итоге. Аттестацию писать только по задаче, которая в этом сообщении закончилась с кодом 0.
3. `scripts/gate.sh --from-job <id задачи>` в чистой рабочей копии на том же `HEAD`.

`--from-job` ничего не гоняет и с другими ключами не сочетается. Он берёт `<data_dir>/job-outputs/<id>/.gate-out` (`data_dir` — из конфига воркера `${CANTERLOT_WORKER_CONFIG:-$HOME/.config/canterlot/worker.toml}`), проверяет `result.txt`, `state.tsv` и `web.log` той же функцией, что и `gate.sh --runner`, и дополнительно требует имя раннера. Затем копирует собранное в `.superpowers/gate/<sha8>/runner/` и пишет аттестацию с `source=job`, `job=<id>` и `runner=<имя>`; `started`, `finished` и `duration_s` берутся из прогона на раннере. `release.sh ship` принимает её как локальную. Отказ с причиной: нет каталога результатов (задача не завершена или результаты уже убраны, срок — `[jobs].output_retention`, по умолчанию 7 дней), нет файлов, другой sha, незавершённый или упавший прогон, грязное дерево, ссылка в каталоге, каталог внутри рабочей копии. `--job-outputs <каталог>` подменяет `<data_dir>/job-outputs` только для тестов: аттестация получает `test_seams=1`.

Модель угроз: проверка защищает от честных ошибок (не тот коммит, упавший или незавершённый гейт), а не от процесса под учётной записью владельца, который и без того может записать `.ok` сам. Код выхода задачи, её команду, `env` и вид машины скрипту прочитать нечем (у воркера нет такого чтения для сессии), поэтому он их не проверяет: за пункты 1 и 2 отвечает тот, кто запускал задачу.

При ненадёжной связи с раннером до запуска выберите локальный гейт. Запустите `job_run` с `lease: "gate"`, `workdir` — абсолютным путём к чистой рабочей копии на нужном коммите, и `shell: "scripts/gate.sh --runner local"`, без `source` и `env`. Аттестация появится в этой копии, `--from-job` не нужен. Для выпуска используйте основную копию на локальной ветке кандидата, не передвигая `main` до проверки. Не переносите `.ok` вручную.

Для гейта на раннере проверьте не только `succeeded` и код 0, но и машину, исходный коммит, аренду и успешный сбор оригинального `.gate-out`. При `outputs not collected: timeout` хаб завершает задачу и планирует уборку. Повторно запросить файлы нельзя. Не восстанавливайте их из частичных копий или вывода задачи. Сначала исключите ошибку в пути и незавершённый сбор. Новый гейт нужен только при утрате результатов и отсутствии действующей аттестации.

### Быстрая проверка делегата

Полный гейт нужен кандидату выпуска, а не каждому коммиту делегата. Готовую задачу (один или несколько атомарных локальных коммитов) проверяет отдельная задача `fast job`: финальный `HEAD` против начального sha задачи. Обычно это одна задача на готовый `HEAD`; отдельная задача для временного коммита с красными тестами — по п. 2. Список параметров ниже — канонический.

1. По ходу работы — лёгкие локальные проверки, где они есть: один точечный тест, отдельный файл Vitest, svelte-check и eslint по изменённым файлам. Тяжёлую проверку локально не дублируйте; неограниченный `scripts/check.sh --fast` не заменяет быструю задачу. PostgreSQL и `target` — только для настоящего исключения (см. ниже), с коротким временным путём и отдельным портом на делегата, без `timeout`.
2. Если для красного Rust-теста нужен свежий большой `target`, закоммитьте красные тесты отдельным коммитом на локальной ветке задачи и поставьте отдельную быструю задачу на этот временный коммит, если это уместно. Тяжёлая локальная сборка до удалённой проверки не требуется.
3. В рабочей копии делегата на чистом дереве: `scripts/gate/fast-job.sh <base-ref>`, где `<base-ref>` — база для `merge-base`, обычно sha начального коммита задачи. Скрипт печатает объект аргументов MCP `job_run` и ничего не отправляет; коммит не меняется.
4. Объект передаётся в `job_run` как есть: `shell` — `scripts/gate/runner-fast.sh <полный sha HEAD> <полный sha merge-base>`, `source.repo` — основная рабочая копия, `source.rev` — полный sha `HEAD`, `lease: "gate"` (исключительность кэша), `machine: "auto"`, `placement: ["runner", "local"]`, `outputs: [".fast-out"]`, `wait_seconds: 0`; `labels` и `env` не передаются. Вывод скрипта не вставляется в оболочку, а `canterlot-worker job run` из сессии не вызывается. Коммит, который ставится в `source`, должен содержать помощника, а база — быть в его истории. Если рабочая копия старше помощника, делегат сообщает родителю; локальная тяжёлая сборка молчаливой заменой не считается.
5. Место выбирает хаб по рангу среди подходящих: более высокий ранг статического раннера предпочтительнее несущей (`local`), порядок массива `placement` роли не играет; занятый, но здоровый раннер держит задачу в очереди аренды `gate`. Это следствие настроенных раннеров и их доступности, а не жёсткое правило. Прямой ssh не используется.
6. Ожидание — сообщением: закончите ход строкой `WAITING FOR FAST JOB <id>`, без `STATUS: DONE` и без опроса. Команду в оболочке не оставляйте. Красную или неоднозначную задачу повторно не запускайте: сначала разберите её результат.
7. Если MCP или режим bypass недоступны, задачу ставит оркестратор: передайте ему оба sha, не обходя ограничение.
8. По итогу сверьте `job_status`, исходные результаты и точную пару sha для финального коммита; в отчёте назовите id задачи, состояния и пропущенные шаги.
9. Быстрая проверка — не гейт выпуска: `.gate-out`, `.ok` и `--from-job` к ней не относятся, push не делается. Новый изменённый коммит требует своих проверок.

Раннер один раз печатает последние 80 строк `.fast-out/check.log`, даже если контейнер не успел записать `result.txt`. При ненулевом коде он добавляет до 12 строк из более ранней части журнала: сообщения о падениях nextest, панике или ошибке компиляции. Так вывод линта не вытесняет из сообщения имя упавшего теста. Это выдержка, а не критерий успеха. Полный журнал остаётся в `.fast-out/check.log`.

Исключения остаются на обычных локальных арендованных проверках со своим PostgreSQL и `target`, когда они действительно нужны: грязное дерево, узкий локальный TDD, тесты конкретной машины и docker-интеграция только на хосте, которую удалённый помощник отклоняет. В исключении — короткий временный путь и отдельный порт на делегата, без `timeout`. Полный гейт по-прежнему идёт один раз на чистом кандидате выпуска (см. выше). Быстрая проверка не меняет смысл прямого `scripts/check.sh` и права воркера.

### Полный гейт на сборочной машине

Тот же прогон можно снять на сборочной машине (`CANTERLOT_BUILD_HOST`) в контейнере Debian 13, без влияния на рабочую VM:

```bash
scripts/gate-remote.sh 4d884712            # коммит на сборочной машине
scripts/gate-remote.sh 4d884712 --local    # то же на местном docker, для проверки
```

`REV` — любой коммит, не только тег (по умолчанию `HEAD`). Скрипт отправляет его в `~/canterlot.git` как `refs/gate/<sha12>`, создаёт отсоединённую рабочую копию `~/gate/src-<sha12>` и запускает в контейнере тот же `scripts/gate.sh --no-attest`, что идёт на VM (через `scripts/gate/in-container.sh`, с тестовой PostgreSQL). Без тега `vX.Y.Z` в рабочей копии наборы выката идут всегда.

Образ `canterlot-gate:<hash>` (`docker/gate/Dockerfile`) — Debian trixie по digest, Rust из `rust-toolchain.toml`, Node 24, PostgreSQL 18 и те же шрифты, что на VM. Тег считается из Dockerfile и `rust-toolchain.toml`. База поднимается внутри контейнера на `127.0.0.1:55441` с выключенным fsync; на хосте порт не занимается, поэтому гейт на VM можно запускать одновременно.

Ограничения контейнера — `--cpus 30 --memory 48g --pids-limit 8192 --shm-size=2g`: общая память 2 ГБ вместо 64 МБ по умолчанию, `strace`-тестам выдаётся `SYS_PTRACE`, `--init` пожинает осиротевших потомков. Кэши на сборочной машине — `~/gate/cache/{cargo,target,npm}`, локально — `~/.cache/canterlot-gate` (`CANTERLOT_GATE_CACHE`); повторный прогон того же коммита их переиспользует. `/tmp` контейнера (база и временные каталоги тестов) — свой tmpfs прогона, `--tmpfs /tmp:exec,size=8g`: пустой при старте и уходит вместе с контейнером, поэтому `scripts/gate/in-container.sh` ничего не чистит, а непустой `/tmp` считает чужим и отказывает. `exec` обязателен: `--tmpfs` по умолчанию монтирует noexec, двойники CLI из TMPDIR тогда не запускаются, и тесты ждут до таймаута (так выглядела прежняя пометка «на tmpfs проверки ловят таймауты»). Размер задан явно, потому что страницы tmpfs входят в `--memory`. Overlay контейнера на `/tmp` не годится: он мешает параллельным тестам. `scripts/gate/in-container.sh` задаёт `CANTERLOT_GATE_TMPDIR=/tmp`, поэтому `scripts/gate.sh` в контейнере остаётся на `/tmp`. Скрипт запускается только в контейнере: без метки `CANTERLOT_GATE_CONTAINER=1` (запуск руками на машине) он отказывает до любой записи, как и при HEAD рабочей копии, не равном `--sha`.

Результат и логи (`gate.log`, `npm-ci.log`, `check.log`, `deploy.log`, `web.log`, `result.txt` и `state.tsv` в формате `scripts/gate.sh`) складываются в `/tmp/gate-remote/<sha12>` (`CANTERLOT_GATE_OUT`). Код возврата — код гейта. Рабочая копия и ref на сборочной машине убираются автоматически (`git worktree remove --force` и `update-ref -d`); `rm` касается только каталога `/tmp` этого прогона.

## Выпуск

Запись версии в `CHANGES.rst` пишется руками и только плоскими пунктами: вложенные списки экран «Что нового» теряет, и `web/tests/unit/changelog.test.ts` роняет гейт. Правила бампа — в [versioning.md](versioning.md). Дальше три команды (ранбук — §11.7 [deploy/pilot.md](deploy/pilot.md)):

```bash
scripts/release.sh prepare 1.35.0    # бамп версии во всех местах, cargo update -w, check-version, коммит «Выпустить версию 1.35.0»
scripts/gate.sh                      # полный гейт, аттестация .superpowers/gate/<sha>.ok
scripts/release.sh ship 1.35.0       # тег, push, сборка, stage, репетиция, боевой прогон, check-proxy, публикация, журнал
scripts/release.sh ship 1.35.0 --full   # то же без быстрого пути: всегда репетиция и vzdump
```

Для принятого хоста установщика тот же выпуск можно готовить заранее и переключать короткой командой:

```bash
scripts/release.sh prebuild 1.35.0       # приватная сборка и доказательства; конец awaiting_compose
scripts/release.sh validate 1.35.0 --from-job <UUID> [--updater-job <UUID>]
scripts/release.sh stage 1.35.0 --from-job <UUID> [--updater-job <UUID>]
scripts/release.sh activate 1.35.0       # только по слову владельца
```

`--from-job` принимает только штатный каталог job-outputs после проверки оркестратором `job_status` (успех, код 0, машина, источник, аренда). `prebuild` ничего не публикует; `validate` только проверяет отчёт; `stage` ставит подписанный тег, пушит `main`, versioned-образы и 12 файлов payload, но не переключает установку и не создаёт Release/`latest`; `activate` не собирает и не запускает E2E. Неизменяемые входы и снимки окна лежат в `.superpowers/deploy/split-X.Y.Z/`, состояния `awaiting_compose`, `prepared` и `done` различимы, а legacy `ship` и раздельные команды не смешивают форматы состояния. Подробности — «Раздельная подготовка» в §11.7 [deploy/pilot.md](deploy/pilot.md).

`prepare` правит `Cargo.toml`, `web/package.json`, `docs/api/openapi.json`, бейдж версии и строку «Текущая версия — X.Y.Z.» в `README.md`; формат обоих мест менять нельзя, его сверяет `scripts/check-version.sh`.

Выпуск прикладного кода без миграций идёт быстрым путём: `ship` сам сравнивает развёрнутый релиз с целью (`scripts/deploy/fastpath.sh`, точные хэши коммитов и список прикладного кода). Если изменились только исходники, тесты, веб, документация и номер версии, репетиции нет (`cutover.sh --fast` сам повторяет проверки, и все ворота остаются), а vzdump пропускается, только когда манифест миграций бинаря цели (`canterlot-hub migrations manifest --json`) точно совпал с `_sqlx_migrations` живой базы (проверенный `pg_dump` остаётся точкой отката). Любая неясность — полный путь; путь и причины пишутся в лог, файл итога и журнал. Подробности — §11.1 и §11.7 [deploy/pilot.md](deploy/pilot.md).

На принятом хосте установщика (`/etc/canterlot/install.toml`) `ship` выбирает backend `installer` до тега и не запускает нативные `stage.sh`, fastpath, репетицию и `cutover.sh`. Нативный backend включается только явным `CANTERLOT_DEPLOY_BACKEND=native`: одного отсутствия `install.toml` при чужих маркерах установщика недостаточно. Живые привязанные исполнения не запрещаются: по каждому сопровождению идёт `spec_compat`, после перезапуска проверяются те же id и бинарники, а оболочки задач отвергаются. Непосредственно перед обновлением снимается `vzdump` и ожидается проверка PBS этого снимка. Вместо них после `stage-assets`: `payload` (ровно 12 файлов `publish/`, внутренние и внешние суммы, содержимое архивов и SHA12 в `_app/version.json`), `stage-installer` (точная копия в `/var/lib/canterlot/staging/installer-<sha12>` со сверкой на хосте), `hub-update` (`canterlot update --version X.Y.Z --from-dir …` на хабе) и `worker-update` (та же утилита целевого выпуска из `publish`, от обычного пользователя, после того как воркер увидел новый хаб). Установленная утилита хаба закреплена `INSTALLER_CTL_SHA256` в `site.env`: без отпечатка или при расхождении выпуск отказывает до тега; после законного обновления CLI отпечаток меняют. Отказы до отправки (код 2) безопасно повторяет `--continue`; достоверный отказ после отправки и неоднозначный исход (в том числе пропавший ответ при совпадающей записи `Done`) автоматически не повторяются — оператор сверяет записи операций и стек. Подробности и ручное восстановление — «Принятый хост установщика» в §11.7 [deploy/pilot.md](deploy/pilot.md).

`ship` можно запускать в фоне: ход — в `.superpowers/deploy/release-1.35.0.log`, итог — в `release-1.35.0.result`. Он публикует только после `cutover done` без мягких ошибок, репетицию повторяет один раз и только на переходных кодах (стартующая сессия, идущий vzdump), боевой прогон не повторяет никогда; после остановки — `scripts/release.sh ship 1.35.0 --continue`.

Выкат production идёт только через `scripts/deploy` (§11 [deploy/pilot.md](deploy/pilot.md)): он проверяет готовый dist из `build-release.sh`, `cutover.sh <id> --dry-run` или `--rehearse` (весь путь записи, записи только печатаются) выдаёт токен, а боевой прогон `cutover.sh --execute <id> --confirm <токен>` принимает его 2 часа и только для того же плана. Значения своего стенда — в `.superpowers/site.env`, образец в [deploy/site.env.example](deploy/site.env.example).

Архивы выпуска публикует `scripts/publish-release.sh vX.Y.Z` из того же каталога сборки, без повторной компиляции.

## Сборка выпуска и кэш

Выпуск собирается один раз в контейнере Debian 13, а готовый каталог затем используют и выкат, и публикация. Собирать напрямую, без контейнера, нельзя: прод — Debian 13 с glibc 2.41, и бинарники, собранные на системе с более новой glibc, на нём не запустятся.

```bash
scripts/build-release.sh v1.24.0            # сборочная машина (CANTERLOT_BUILD_HOST, по умолчанию canterlot-build)
scripts/build-release.sh v1.24.0 --local    # та же сборка на местном docker
scripts/build-release.sh --gate             # проверочная сборка HEAD без тега: ничего не публикуется, dist не остаётся
```

`--gate` — тот же контейнер и те же проверки состава, но берёт закоммиченный HEAD (дерево должно быть чистым), версию читает из `Cargo.toml`, не смотрит на `origin` и после проверок удаляет результат; его зовёт гейт, когда менялись входы сборки (см. «Полный гейт»), и руками его запускают, если гейт этот шаг пропустил из-за отсутствия docker.

Тег должен быть локально и на origin. На сборочной машине нужны ssh-доступ (алиас `canterlot-build`), работающий docker и bare-репозиторий `~/canterlot.git`. Скрипт:

1. отправляет тег в bare-репозиторий `~/canterlot.git` на сборочной машине;
2. создаёт там чистую рабочую копию `~/release/src-<sha12>` на коммите тега;
3. собирает или переиспользует образ `canterlot-release-build:<hash Dockerfile + rust-toolchain.toml>` из `docker/release-build/Dockerfile`: Debian trixie по digest, Rust из `rust-toolchain.toml`, Node 24 с проверкой sha256;
4. запускает контейнер от uid хоста с ограничениями `--cpus 24 --memory 40g --pids-limit 4096` (systemd-лимиты сборочной машины на контейнеры dockerd не действуют);
5. переносит готовый каталог по ssh tar-потоком в `.superpowers/deploy/dist/<sha12>` этой рабочей копии (`CANTERLOT_DIST_ROOT`), проверяет SHA256SUMS, `RELEASE`, `--version` и состав файлов; существующий каталог не перезаписывается;
6. убирает рабочую копию на сборочной машине через `git worktree remove --force`.

Внутри контейнера `scripts/release-build/in-container.sh` собирает хаб, воркер, синтетический воркер, `canterlot-speech` без CUDA (`hub/bin/canterlot-speech`; transcribe.cpp собирает только Silero VAD на CPU, nvcc не нужен), утилиту `canterlot` (`ctl/bin/canterlot`) и PWA (`npm ci`, `PWA_VERSION=<sha12> npm run build`) и проверяет то же, что выкат: отсутствие libssl и CUDA у хаба, прямые зависимости `canterlot-speech` (только `ld-linux`, `libc`, `libm`, `libgcc_s` и `libstdc++`; libcuda, libcudart, libcublas, cuDNN и ONNX Runtime приходят на хост отдельно и грузятся в рантайме), `hub openapi` против `docs/api/openapi.json`, CSP, `_app/version.json`, `synthetic-cli` только в синтетическом воркере, SHA256SUMS и максимальную версию GLIBC не выше 2.41. Тестов здесь нет: полный гейт уже прошёл на этом коммите. Сборочный инструмент берётся из этой рабочей копии, а не из тега.

Публикуемые файлы лежат в `publish/`: `canterlot-hub-X-x86_64-linux-gnu.tar.gz`, `canterlot-worker-X-x86_64-linux-gnu.tar.gz`, `canterlot-web-X.tar.gz`, `canterlot-csp-X.txt`, `canterlot-X-x86_64-linux.tar.gz`, `install.sh` и `SHA256SUMS` на первые шесть файлов. Распакованные деревья `hub/bin`, `worker/bin`, `web/`, `csp.txt`, `EXPECT` и `RELEASE` остаются рядом: пока их читает `scripts/deploy`, укладка dist меняется только добавочно. `scripts/publish-release.sh` загружает `publish/*` как есть и не упаковывает заново. Утилита собрана под glibc 2.41 (Debian 13), поэтому `install.sh` проверяет `getconf GNU_LIBC_VERSION` до запуска и на более старой системе предлагает собрать её из исходников. Локальную проверку `install.sh` (`scripts/test-install-sh.sh`, без сети) гоняет `scripts/check.sh`, когда изменился скрипт или его тест.

Сборка переиспользует общий каталог кэша (`CANTERLOT_BUILD_CACHE`; локально
`~/.cache/canterlot-release-build`, на сборочной машине `~/release/cache`):

| Путь | Что лежит | Когда обновляется |
| --- | --- | --- |
| `cargo/` | реестр crates.io и распакованные исходники зависимостей из `Cargo.lock` | при новых зависимостях |
| `npm/` | кэш `npm ci` для PWA | при новых зависимостях веба |
| `target/<ключ>/` | весь `CARGO_TARGET_DIR`: объекты Rust и нативные объекты `transcribe.cpp`/ggml (CMake) | `cargo build --locked` идёт каждый раз и пересобирает изменившееся; нативные объекты переиспользуются, пока не менялись ключ и код |

`<ключ>` — 16 шестнадцатеричных символов sha256 от версии схемы, **id сборочного
образа** (`docker image inspect --format '{{.Id}}'`) и строки `TRANSCRIBE_CMAKE_ARGS`
(`-DGGML_NATIVE=OFF -DTRANSCRIBE_USE_SYSTEM_BLAS=OFF`). Поэтому:

- изменился `docker/release-build/Dockerfile` (база, Rust),
  `rust-toolchain.toml` или digest базы — у нового образа другой id, другой
  `<ключ>`, и нативная часть собирается заново один раз (около минуты на 24
  ядрах сборки); каталог прежнего ключа удаляется после успешной сборки;
- изменились флаги CMake (переменная `CANTERLOT_TRANSCRIBE_CMAKE_ARGS`) — другой
  `<ключ>` и тоже полная пересборка нативной части;
- изменился только код Canterlot или `Cargo.lock` — `<ключ>` прежний, cargo
  пересобирает изменившееся, а объекты `transcribe.cpp`/ggml остаются;
- `canterlot-speech` не менялся вовсе — шаг службы речи занимает секунды вместо
  холодной нативной сборки.

Готовый бинарник из кэша не копируется: каждый шаг — это `cargo build --release
--locked`, и cargo сам решает, что пересобрать.

На всё время сборки `build-release.sh` берёт `flock` на `<кэш>/.build.lock`:
вторая сборка с тем же кэшем ждёт, а не пишет в те же каталоги. После успешной
сборки скрипт оставляет в `target/` только каталог текущего ключа; каталоги с
другим 16-символьным именем-ключом удаляются, прочие файлы (в том числе старый
расклад `target/release` и `target/debug` до появления ключей) не трогаются.
После перехода на ключи старый расклад больше не используется: его можно удалить
руками, следующая сборка один раз соберёт всё заново.

Очистить кэш вручную: `rm -rf ~/.cache/canterlot-release-build` — всё, включая
загрузки cargo и npm; или только `target/`, если нужно пересобрать Rust и нативную
часть, сохранив загрузки. Не удаляйте каталог, пока идёт сборка: она пишет в него.

Если меняется само правило сборки (другая CUDA, другая схема ключа), меняйте
версию схемы в `scripts/release-build/cache.sh`: иначе старый каталог может быть
принят за текущий.

## Обновление контракта пилота

Порядок обновления: хаб первым, затем воркер. Возможность `todo_v1` разрешает запись `TodoUpdated`: со старым хабом воркер отбрасывает список задач, ход не страдает. Возможность `background_v1` так же разрешает `BackgroundWorkChanged`. Возможность `pilot_v1` согласуется через `Hello.optional_capabilities` и `Accepted.capabilities`; до её подтверждения записи и команды пилота не используются. Возможность `session_tools_v1` разрешает рабочие копии (`StartExecution.worktree`, `RemoveWorktree`, `WorktreeRemoved`), факты git в `RunFinished` и в конечном `ExecutionState` хода, оборванного смертью CLI (поле `interrupted_git`: старый хаб его пропускает, старый воркер не шлёт, итог тогда пишет `Git: unknown`), и признак `isolate_mcp` делегированных сессий; миграция `0035_session_tools` выполняется внутри `serve`, поэтому хаб обновляется первым (неизвестная запись `RecordBody` останавливает журнал, `streams.md` §3), затем PWA и воркер. Со старым воркером команды с этой возможностью остаются ожидающими, изолированный запуск отвечает `capability_missing`, а делегированная сессия ждёт обновления воркера и ни при каких условиях не стартует с серверами владельца; обычные сессии не меняются. Работающие CLI сохраняют прежний список инструментов и инструкции до перезапуска. Возможность `limits_fable_v1` разрешает записи окна `weekly_fable`: со старым хабом воркер подменяет наблюдение Fable безвредной диагностикой, а упор отправляет недельным окном с тем же сбросом, поэтому журнал подтверждается до конца и сессия не останавливается; строку Fable в машинном отчёте старый хаб не получает. `owner_exit_v1` так же требует хаб первым: без неё команда `resolve_owner_lost` остаётся ожидающей. `guarded_interrupt_v1` (охранный `interrupt` с именем хода и отметкой прогресса, `docs/design/streams.md`): со старым воркером хаб прерывает зависший ход только по кнопке владельца, а автоматическое спасение остаётся карточкой. `send_now_v1` («Отправить сейчас», команда `steer_input`) и `owner_instructions_v1` (лист «Как у владельца») так же требуют обновлённого воркера; со старым кнопка отвечает отказом с подписью (`capability_missing`). `forget_conversation_v1` (команда `ForgetConversation`, запись `ConversationForgotten`: хаб убирает на машине записи тредов Codex и квитанции команд окончательно удалённого разговора; поле `execution_ids` аддитивно — старый воркер его пропускает и убирает только треды, а новый воркер со старым хабом квитанции не трогает) требует хаба первым; машине без возможности команда не ставится вовсе, и записи остаются, как прежде. Возможность `journal_seal_v1` разрешает `Hello.truncated`: воркер называет потерянную точку обрезки журнала, хаб сверяет её со своим закоммиченным номером и при потере данных запечатывает журнал стопом с причиной `storage_lost_data` (`cj_journal_sealed`/`sj_journal_sealed`). Хаб обновляют первым; воркер без возможности с потерянным хвостом не пишет и останавливается, а старый хаб поле `Hello.truncated` пропускает. Возможность `go_native_catalog_v1` объявляется только при настроенных секциях `[go_profiles.*]` и согласуется вместе с `go_declarations_v1`; она разрешает полю 15 `MachineReport.go_native_catalog` нести отдельный снимок нативного каталога подготовленных входов. Старый хаб поле 15 пропускает, v1 объявления не меняются; штатный хаб согласует её только вместе с `go_declarations_v1` и без зависимости от планировщика опроса, а без согласования обеих возможностей пробы не запускаются. В производстве прямой опрос именованных пар, его фон, ручной прямой/пробный спрос и подтверждение перехода дополнительно требуют одновременно открытые рубильники объявлений Go и прямого опроса: частичная настройка не открывает переключатель и не переоткрывает подтверждённый старый вход. Тестовые швы объявлений и прямого опроса остаются независимыми, а совместный тестовый шов включает только их пару. Возможности `go_usage_poll_v1` и `go_legacy_suppression_v1` согласуются только при включённом выпускном рубильнике прямого опроса Go: воркер объявляет их в `Hello`, хаб принимает их лишь при настроенном планировщике прямого опроса. По `go_usage_poll_v1` хаб шлёт адресный `GoUsagePoll` и получает `GoUsagePollResult` мимо `LimitsReport`; по `go_legacy_suppression_v1` воркер на соединении объявляет свою локальную учётную запись `opencode` (`GoLegacyAccount`), а хаб отвечает адресным `GoLegacySuppression {account, suppressed}` по `quota_pair_lifecycle` владельца машины при подключении, после postcommit-уведомления `limits_pair_invalidated` и периодической сверкой. Ответ ограничен одной записью и не зависит от числа пар владельца; имя от воркера только выбирает строку, авторитетом остаётся lifecycle хаба. Воркер прекращает старый `opencodego` после валидного `suppressed=true`; некорректный или чужой статус закрывает `opencode` до следующего валидного, а подтверждённое подавление не открывается прежним `false` в том же соединении. Старый воркер или отказ хаба оставляют прежний путь. Возможность `go_native_execution_v1` согласуется отдельно от объявления каталога, именованного запуска и опроса. Воркер предлагает её вместе с `data_incarnation_v1` только после проверки локальной привязки и перехода на V4. Перед выдачей нужны согласие хаба и поддержка текущего сопровождения. Для ввода требуется также `go_native_input_ready_v1`. Сверка `go_native_input_reconcile_v1` доступна только на стенде. Условия запуска, повтора и проверки платного хода описаны в [design/go-native-execution.md](design/go-native-execution.md). Возможность `block_final_text_omitted_v1` объявляется клиентом PWA при подписке: с ней `block_final` может прийти без повторного текста, чтобы клиент сверил собранное с checksum. Старый клиент возможности не объявляет и всегда получает полный текст; хаб обновляется первым. Откат хаба ниже возможности, которую воркер уже использовал, не поддерживается; после подключения воркера откат через миграцию 0035 невозможен. Если обновление всё же разошлось и хаб не может применить запись журнала, запись не теряется: она остаётся на машине неподтверждённой, а на экране машины появляется предупреждение `cj_journal_stopped` или `sj_journal_stopped`. Журнал команд держит всю машину, журнал сессии только свою сессию. Обновление хаба или воркера снимает стоп само, ручных действий не требуется; в логах искать `journal_stopped` у хаба и `journal_refused` у воркера. Обновление управляющей службы воркера сохраняет живые процессы сопровождения и их исполнения.

Фоновые службы (`singleton.rs`) восстанавливают отдельное соединение и advisory lock после сбоя с задержкой 250 мс → 30 с, которая сбрасывается после 60 с непрерывной работы; второй хаб остаётся пассивным. `readyz` сообщает имена недоступных служб (`reason: service`, `services`). Планировщик считает ошибки отдельно от опросов и обрабатывает задания независимо. Временные ошибки пробуждений и проверок лимита повторяются неограниченно с задержкой не более 60 с; для остальных заданий действует `max_attempts`. Ежечасное обслуживание удаляет завершённые и ошибочные задания через 30 дней, общие ключи идемпотентности и события через 7 дней. Ключ отправки ввода и хеш запроса сохраняются в самом вводе: поздний повтор после очистки возвращает исходный ответ. Новый лимит получает собственный срок автопродолжения; поздний факт прерванного владельцем хода его не включает. Подробности восстановления, срок автоматического продолжения и форматы событий: [контракт API](design/api.md#восстановление-фоновых-служб-и-обслуживание).
