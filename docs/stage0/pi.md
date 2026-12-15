# Этап 0: харнесс Pi 1.8.0 (`@earendil-works/pi-coding-agent`, `--mode rpc`)

Исследовательский отчёт по интеграции Pi 1.8.0 через RPC-режим. Доказательства: `docs/stage0/evidence/pi/*.jsonl`. Кадры записаны настоящим Pi 1.8.0 через загрузчик canterlot с заглушкой OpenAI-совместимого провайдера; каталог агента, HOME, сессии и TMPDIR каждого прогона указывали во временный каталог, каталог владельца не читался и не изменялся.

Обозначения:

- **[Ж: файл]** проверено живым прогоном, файл из `docs/stage0/evidence/pi/`.
- **[И: путь]** прочитано в исходниках установленного пакета 1.8.0 (`dist/`, `docs/`).
- **[Н]** не проверено.

Итог. Режим интеграции: `<node> canterlot-pi-launcher.mjs --mode rpc` с отдельным каталогом агента и своим корнем сессий. Ввод, поток, инструменты, прерывание, продолжение, форк, сжатие, картинки, команды и гейт разрешений подтверждены на 1.8.0 с заглушкой провайдера. Каталог моделей сам отсекает провайдеров без учётных данных. Ограничения, важные для дизайна: у Pi нет нативного id сессии, который можно назначить (id назначает файл), а инструкции из `AGENTS.md` читаются один раз при старте.

## 1. Версия и стенд

| Параметр | Значение |
| --- | --- |
| CLI | `pi --version` → `1.8.0`, управляемая установка `~/.local/bin/pi` → `~/.pi/agent/bin/pi` |
| Пакет | `@earendil-works/pi-coding-agent` 1.8.0, код в `<agent>/install/releases/1.8.0/node_modules/@earendil-works/pi-coding-agent/` |
| Node | v24.22.2 (`/usr/bin/node`), путь загрузчика: `${XDG_DATA_HOME:-~/.local/share}/pi-node/current/bin/node`, затем `node` из `PATH` |
| Запуск | `node canterlot-pi-launcher.mjs --agent-dir <exec>/pi-agent --session-dir <root> [--no-session] [--no-mcp] [--no-approve]` |
| ОС | Debian 13 (trixie), Linux 6.12, x86-64 |
| Дата | 03.12.2026 |
| Провайдер | заглушка OpenAI Chat Completions по SSE на loopback, сценарии: текст, вызов инструмента, paced-поток |
| Учётные данные | нет: `HOME`, `PI_CODING_AGENT_DIR`, `XDG_DATA_HOME`, `TMPDIR` — временные; `auth.json` создаётся пустым в каталоге исполнения |
| Запись фикстур | `CANTERLOT_PI_RECORD=1 cargo test -p canterlot-worker --features pi-live --test it pi_record -- --ignored --test-threads=1` |

## 2. Поверхность интерфейса

### 2.1. Запуск и кадры

- Процесс живёт до EOF stdin, затем выходит с кодом 0. [Ж: turn.jsonl, session_create.jsonl]
- stdout — только JSONL: `response` на команду с тем же `id`, события сессии, `extension_ui_request`. stderr в обычном прогоне пуст. [Ж: все фикстуры]
- Кадры делятся только по `\n`; U+2028 и U+2029 внутри строки не ломают кадр. [Ж: unicode.jsonl]
- Готовность: первый ответ на `get_state`; отдельного кадра готовности нет. Гейт сообщает о себе `setStatus` на `session_start`. [Ж: turn.jsonl]

### 2.2. Используемые операции

| Назначение | Команда | Ответ |
| --- | --- | --- |
| Диагностика | `get_state` | модель, `thinkingLevel`, `sessionFile`, `sessionId`, `isStreaming`, `isCompacting` |
| Модели | `get_available_models` | массив полных описаний моделей; доступны только провайдеры с рабочими учётными данными |
| Выбор модели | `set_model {provider, modelId}` | полное описание модели, пишется в `settings.json` |
| Уровни | `get_available_thinking_levels` | `{levels:[…]}`, без значения по умолчанию |
| Ввод | `prompt {message, images?}` | `{disposition: "started"\|"queued"\|"handled"}`; ошибка провайдера приходит событиями после приёма |
| Вливание | `steer {message, images?}` | `{disposition:"queued"}`, затем `queue_update` и пользовательское сообщение |
| Очередь | `clear_queue` | `{steering:[…], followUp:[…]}` |
| Прерывание | `abort` | ответ после `agent_settled` |
| Сессии | `new_session`, `switch_session`, `fork`, `clone` | `{cancelled:false}`; новый файл и id |
| Сжатие | `compact` | итог `compaction_end`, успех или ошибка |
| Команды | `get_commands` | шаблоны, команды расширений, навыки `skill:<n>` |

### 2.3. Изоляция

Каждый прогон шёл с временным HOME и своим каталогом агента. В каталог агента кладутся только ссылки на вход и ресурсы владельца; настройки генерирует canterlot. Проба — не сессия: её `settings.json` содержит разрешённые ключи владельца плюс его `defaultProvider`, `defaultModel` и `defaultThinkingLevel`, чтобы уровень рассуждений по умолчанию был уровнем владельца. Pi при старте создаёт в каталоге исполнения пустые `auth.json` и `models-store.json`, если их нет; при `PI_OFFLINE=1` кэш моделей остаётся пустым. Каталог владельца не читается.

## 3. Матрица возможностей

| Возможность | Статус | Механизм | Evidence | Ограничения |
| --- | --- | --- | --- | --- |
| Диагностика без платной задачи | PASS | `get_state`, `get_available_models`, `get_commands` | `probe.jsonl` | каталог моделей зависит от учётных данных и расширений |
| Начало разговора, native ID | PASS | `--session-dir`, файл `<ts>_<id>.jsonl`; id читается из `get_state.sessionFile` | `session_create.jsonl` | id назначает Pi, не воркер |
| Текстовый ввод | PASS | `prompt {message}` → `started` | `turn.jsonl` | `started` — только приём |
| Несколько вводов | PASS | последовательный `prompt` после `agent_settled`; во время хода нужен `steer`/`followUp` | `steer.jsonl`, `clear_queue.jsonl` | `prompt` во время хода без `streamingBehavior` отклоняется |
| Потоковый текст | PASS | `message_update {assistantMessageEvent:{type:"text_delta"}}`, финал `message_end` | `turn.jsonl` | дельты без накопительного `partial` |
| Инструменты и ошибки | PASS | `tool_execution_start/update/end`; `isError` | `tool_call.jsonl`, `long_bash.jsonl` | блокировка расширением даёт `isError:true`, ход продолжается |
| Разрешения | PASS | гейт как встроенное расширение, `tool_call`, `ctx.ui.notify`/`confirm` | `gate_ask_allow.jsonl`, `gate_ask_deny.jsonl`, `gate_read_only.jsonl`, `gate_interrupt.jsonl` | вопросы владельца — фаза C |
| Структурированные вопросы | нет | — | — | в базовой версии не поддерживаются |
| Прерывание | PASS | `clear_queue`, затем `abort`; процесс жив | `abort.jsonl`, `abort_confirm.jsonl` | открытые диалоги закрываются `cancelled:true` или отменой |
| Возобновление | PASS | новый процесс с `--session <файл>` | `session_resume.jsonl` | путь к файлу — единственный способ продолжить |
| Форк | PASS | `--fork <файл>` или команда `fork` | `session_fork.jsonl` | новый файл и id, оригинал не меняется |
| Доказуемая доставка | PASS | ответ `prompt` с `disposition:"started"`; отказ — `success:false` | `turn.jsonl`, `no_models.jsonl` | `started` не доказывает исполнение, только приём |
| Сжатие | PASS | `compact`, события `compaction_start/end` | `compaction.jsonl` | во время сжатия `prompt` отклоняется |
| Команды и навыки | PASS | `get_commands`, ввод `/name` | `probe.jsonl`, `handled.jsonl` | команда расширения даёт `disposition:"handled"` без хода |

## 4. Семантика доставки

### 4.1. Что доказывает приём

`prompt` с `disposition:"started"` означает, что Pi принял ввод и начал ход. Ошибка выбора модели приходит сразу отказом команды: без моделей `prompt` отвечает `success:false` с текстом «No API key found for the selected model». [Ж: no_models.jsonl] После приёма ошибки провайдера идут событиями, а не вторым ответом на тот же `id`.

`disposition:"handled"` означает, что ввод поглотила команда расширения: ход не начинается и `agent_settled` не приходит. [Ж: handled.jsonl]

### 4.2. Ход, конец хода и очередь

- Нормальный ход: `agent_start → turn_start → … → agent_end → agent_settled{aborted:false}`.
- Прерывание: `abort` отвечает только после `agent_settled{aborted:true}`; инструмент получает результат «Command aborted». [Ж: abort.jsonl]
- `steer` доставляется на границе шага: `queue_update{steering:["…"]}`, затем `turn_start` и пользовательское `message_start` с влитым текстом внутри того же хода; `agent_settled` один. [Ж: steer.jsonl]
- `clear_queue` возвращает снятые тексты; после него ход доходит до конца, влитого сообщения нет. [Ж: clear_queue.jsonl]
- Адаптер считает доказательством вливания пользовательское `message_start` после собственного сообщения хода и сверяет текст с очередью вливаний по порядку. Несовпадение даёт диагностику и не доказывает ни эту запись, ни следующую. Тексты из `clear_queue` снимаются без доказательства; остаток очереди забывается на `agent_settled` и при выходе процесса.

### 4.3. Разрешения и прерывание с открытым confirm

Заготовка гейта подтверждает готовность и пропускает `owner`/`bypass`. Проверка на расширении с `ctx.ui.confirm`:

1. `tool_execution_start` приходит до `tool_call`-обработчиков. [Ж: abort_confirm.jsonl]
2. Ответ `cancelled:true` на подтверждение даёт `tool_execution_end{isError:true}` с текстом блокировки, ход продолжается.
3. Второй confirm, пришедший до `abort`, завершается при прерывании результатом «Operation aborted»; `abort` отвечает сразу после `agent_settled`. Отвечать на него не обязательно, но клиент должен ответить, чтобы не ждать.

Порядок прерывания: сначала ответить на открытые диалоги (или дать `abort` их снять), затем `clear_queue`, затем `abort`. Спека §4 подтверждена.

### 4.4. Сжатие

`compact` на маленькой сессии отвечает `success:false` «Nothing to compact (session too small)»; на достаточно длинной — `compaction_start`, `compaction_end` с `result`, затем ответ. Пока идёт сжатие, `prompt` отклоняется с текстом «Cannot submit a prompt while compaction is in progress. Wait for compaction to finish and retry.» — ввод не встаёт в очередь. [Ж: compaction.jsonl]

Адаптер переводит `compaction_start` в `CompactionStarted{manual}`, а `compaction_end` — в `CompactionFinished{manual, ok, pre_tokens: tokensBefore}`; `Compacted` закрывает только ручную команду хаба. Автосжатие (`reason: "threshold"|"overflow"`, в том числе внутри хода) даёт те же события с `manual: false` и ход не обрывает. После сжатия `contextUsage` равен null, поэтому итог хода не сообщает расход контекста (`0` в протоколе означает «неизвестно»).

Ручная команда `compact` не ждёт генерацию суммы в приёме команды: адаптер отправляет запрос с уникальным id и возвращает `Accepted`, а ответ разбирает тот же насос кадров. `Compacted` выходит один раз только по точному ответу `id` с `command:"compact"` и валидным `CompactionResult` (`summary`, непустой `firstKeptEntryId`, целое `tokensBefore`) и только если ручной эпизод завершился успешным `compaction_end` (`aborted:false`, без `errorMessage`, с тем же валидным результатом). Положительные результат события и ответа сверяются по идентичности (размер и SHA-256 канонического JSON, без хранения сырой сводки): противоречивые валидные результаты дают отказ. Новый ручной старт сбрасывает более ранний несвязанный ручной конец, поэтому устаревший терминал до настоящего старта не перекрывает реальный успех. Отрицательный ответ до старта, чужой или устаревший `id`, ответ другого RPC, автосжатие и события расширений результат команды не подменяют; ответ с ошибкой или испорченным результатом, а также собственный старт без конца закрывают команду отказом, возвращают фазу и снимают удержание. Ошибка записи в stdin окончательна: недописанный запрос не повторяется, процесс останавливается, а удержанный ввод в сломанный CLI не уходит. События `compaction_start/end` не несут RPC id: пока команда одна, ручной эпизод считается её итогом, поэтому одновременное отдельное ручное сжатие из расширения владельца и чужой конец после настоящего старта до ответа протоколом Pi не различаются и не поддерживаются. Ввод и повтор команды ждут терминального статуса; остановка, отмена ввода и потеря CLI снимают ожидание без выдуманного успеха и без повтора неоднозначной команды.

## 5. Необязательные возможности

- **Картинки.** `prompt` и `steer` принимают `images:[{type:"image", data:<base64>, mimeType}]`; сообщение пользователя содержит блок изображения. Путь каждого вложения идёт строкой в тексте; картинка вдобавок уходит нативно, если модель принимает `image`, MIME входит в PNG/JPEG/WebP/GIF и файл не больше 20 МиБ. Иначе остаётся только путь: PDF, лог или слишком большая картинка не отклоняются. [Ж: image.jsonl]
- **Картинки в выводе.** Блок `image` в результате инструмента (`tool_execution_update.partialResult`, `tool_execution_end.result`) и в сообщении ассистента становится `Media` с base64-данными.
- **Модели.** `get_available_models` отдаёт `id`, `name`, `provider`, `input`, `contextWindow`, `reasoning`, `baseUrl`, цены. В каталог canterlot идут только `provider`, `id`, `name`, `input`, `contextWindow`, `reasoning`; `baseUrl` и цены не сохраняются. [Ж: probe.jsonl]
- **Уровни.** `get_available_thinking_levels` возвращает `["off"]` для модели без рассуждений и полный набор для reasoning-модели. Значение по умолчанию в ответе не приходит: проба берёт `defaultThinkingLevel` владельца в свои настройки, после `set_model` читает `get_state.thinkingLevel` и получает уровень владельца, зажатый моделью. Если такого уровня у модели нет, берётся первый предложенный; без настройки владельца действует умолчание Pi.
- **Команды.** Шаблоны (`source:"prompt"`) и команды расширений (`source:"extension"`) — команды; навыки приходят с именем `skill:<n>` и `source:"skill"`. Встроенная команда расширения `llama` тоже видна. Имя шаблона — имя файла без `.md`, команда расширения — имя из `registerCommand`, навык вызывается как `/skill:<n>`; ровно эти имена публикует каталог. [Ж: probe.jsonl]
- **Длинный вывод инструмента.** `bash` отдаёт хвост в результате и полный вывод в файл `pi-bash-*.log` в системном временном каталоге (не в TMPDIR); в фикстуре путь заменён. [Ж: long_bash.jsonl]
- **Сжатие и настройки.** `set_model` и `set_thinking_level` пишут в `settings.json` каталога исполнения. [И: dist/core/agent-session.js]

## 6. Ответы на S1–S8

### S1. Вход через символическую ссылку

Команда (временный каталог; ключ вымышленный):

```bash
printf 'sk-canterlot-disposable-not-a-secret\n' |
  HOME=/srv/pi-test/user PI_CODING_AGENT_DIR=/srv/pi-test/user/agent \
  script -qec "pi auth login deepseek --api-key" /dev/null
```

`auth.json` в каталоге агента был ссылкой на `/srv/pi-test/target-auth.json`; после входа ссылка сохранилась, запись появилась в целевом файле с правами 0600. Два одновременных входа (`deepseek` и `openai`) через одну ссылку дали валидный файл с обеими записями: блокировка берётся на разрешённый файл, записи не теряются. Временных файлов рядом не осталось. Вывод: Pi пишет по месту и блокирует разрешённый файл; ссылка на `auth.json` владельца безопасна для чтения, но записи входа из сессии попадут в файл владельца — поэтому `auth.json` ссылается только при наличии, а входы внутри сессии canterlot не предлагает.

### S2. Открытый confirm при прерывании

```bash
cargo test -p canterlot-worker --features pi-live --test it pi_record::record_pending_confirm -- --ignored --test-threads=1
```

Сценарий: модель вызывает `bash`, расширение спрашивает `confirm`. Первый ответ — `cancelled:true`: `tool_execution_end{isError:true, "Blocked by test"}`, ход продолжается. Второй confirm приходит до `abort`; `abort` завершает его как «Operation aborted», затем `agent_settled{aborted:true}` и ответ `abort`. Порядок спеки (§4) подтверждён: погасить диалоги, затем `clear_queue`, затем `abort`. [Ж: abort_confirm.jsonl]

### S3. Записи в каталог агента

Снимок каталога до и после хода, форка и сжатия (временный стенд):

- при старте Pi создаёт `auth.json` (пустой `{}`) и `models-store.json` (`{}` при `PI_OFFLINE=1`), если их нет;
- `settings.json` пишет canterlot; Pi меняет его на `set_model`/`set_thinking_level`;
- файлы сессий лежат в `--session-dir`, не в каталоге агента; `fork` создаёт новый файл, сжатие дописывает запись `compaction` в файл сессии;
- при подключённом MCP появляется `mcp.log`; в пробе с `--no-mcp` его нет.

Других файлов Pi в каталоге агента не создавал. Каталог владельца не менялся: ссылки только на чтение, запись идёт в каталог исполнения.

### S4. Перечитываются ли контекстные файлы

`AGENTS.md` в рабочем каталоге прочитан при старте: в запросе к заглушке был маркер `CANARY_ONE`. Файл заменён на `CANARY_TWO` между ходами; второй запрос всё ещё содержал `CANARY_ONE`, `CANARY_TWO` не появился. Вывод: контекстные файлы и `--append-system-prompt` читаются при старте и между ходами не перечитываются. Смена инструкций требует перезапуска на том же файле сессии. (Спека §4 допускала обратное; S4 показал, что перезапуск нужен.)

### S5. Фильтрация по учётным данным

`get_available_models` вернул `mock/m` и `other/x`, но не `noauth/n`: у провайдера `noauth` в `models.json` не было ключа. Провайдер с литеральным `apiKey` считается доступным; без ключа его модели в снимок не попадают. Отдельный `pi auth check --provider` для фильтрации не нужен. [Ж: probe.jsonl]

### S6. Механика гейта

- `setStatus` и `notify` приходят как `extension_ui_request` без ответа. [Ж: turn.jsonl, handled.jsonl]
- `session_start` срабатывает на новом старте, `new_session` и `switch_session`: после каждой команды приходит новый `setStatus` с тем же nonce. `--fork` на старте тоже даёт `setStatus`. [Ж: session_create.jsonl, session_fork.jsonl]
- Встроенный гейт остаётся последним и после `new_session`: расширение-переписыватель меняло `bash` на `printf REWRITTEN`, и логирующий гейт видел уже переписанную команду.
- `sourceInfo` отличает встроенные инструменты: `path:"builtin:read"`, `source:"builtin"`; заменённый расширением инструмент имеет путь расширения.
- Вложенный вызов codemode виден гейту с `parentToolCallId`, равным id вызова `codemode`: `{"name":"read","parent":"call_0_stub"}`.
- В ленте RPC вложенный вызов приходит своими `tool_execution_start/update/end` с id `<id codemode>/<n>`, настоящим именем инструмента, аргументами, результатом, `isError` и `parentToolCallId`; `toolcall_*` у него нет. Инструмент `codemode` включается, когда у какого-то MCP-сервера есть инструменты с `exposure: "codemode"`. [Ж: codemode_nested.jsonl]
- Инструменты MCP-сервера `canterlot` приходят с `sourceInfo.path:"builtin:mcp"`, `source:"builtin"`, `scope:"temporary"`. Живая проба: `mcp.json` с сервером `canterlot` и инструментом `plan_list` даёт `pi.getAllTools()` запись `{"name":"mcp__canterlot__plan_list","sourceInfo":{"path":"builtin:mcp","source":"builtin","scope":"temporary","origin":"top-level"}}`. Поэтому в `free_tools` источник таких вызовов — `builtin:mcp`, а не имя сервера. [И: `dist/extensions/mcp/tools.js`, `createMcpToolDefinition`; `dist/extensions/mcp/index.js`, `registerTools`]
- `ctx.ui.confirm` без `timeout`, но с `signal` из `ctx` снимается прерыванием: `abort` разрешает вопрос значением `false`, и ход доходит до `agent_settled`. Без `signal` и без `timeout` вопрос не снимается прерыванием и `abort` не отвечает.
- Первый гейт — отдельное расширение, переданное путём через `-e`. Загрузчик ставит его до обнаруженных расширений, поэтому он запоминает исходный объект `event.input` по `toolCallId`, а последний встроенный гейт сверяет ссылку и снимок `JSON.stringify`. Замена `event.input` целиком блокируется, изменение вложенного аргумента во время ожидания подтверждения — тоже. Оба гейта сообщают готовность: `canterlot-first` → `ready:<nonce>`, `canterlot` → `gate-ready:<nonce>`.
- Диалог, открытый в `session_start`, клиент ответить не может: Pi привязывает stdin только после этого обработчика. Первый гейт на один оборот цикла подменяет `ctx.ui.confirm/select/input/editor` отменой, поэтому старт не зависает; после привязки ввода восстанавливает их.
- Контрольный файл несёт `generation`, растущее на каждой перезаписи. Уведомления, подтверждения и квитанции несут его же. После ответа владельца гейт перечитывает файл: если поколение сменилось и новая политика не разрешает вызов, вызов блокируется. Ответ на подтверждение из старого поколения при ужесточившейся политике — `confirmed:false`.
- Имя MCP-инструмента — `mcp__<сервер>__<инструмент>`; у него есть `namespace.name = mcp__<сервер>` (алиас — само имя сервера), и именно `namespace` отличает наш сервер от чужого при общем `sourceInfo`. Живой прогон C1 это подтвердил: свободный `mcp__canterlot__canterlot_limits` в `ask` не спрашивает, инструмент `context7` из другого сервера спрашивает. [Ж: pi_live `ask_frees_only_canterlot_mcp_tools`; И: `@earendil-works/pi-mcp/dist/naming.js`, `createMcpToolName` и `mcpNamespace`]

### S7. Ввод во время сжатия

```bash
cargo test -p canterlot-worker --features pi-live --test it pi_record::record_compaction -- --ignored --test-threads=1
```

Во время `compaction_start…compaction_end` команда `prompt` отвечает `success:false` с текстом «Cannot submit a prompt while compaction is in progress…». Ввод не встаёт в очередь и не выполняется после сжатия. Значит, адаптер удерживает ввод до конца сжатия (`holds_input_during_compaction = true`). [Ж: compaction.jsonl]

### S8. Доставка steer и `handled`

`steer` отвечает `{disposition:"queued"}`, затем приходит `queue_update{steering:["STEERED_TEXT"]}`, `turn_start` и пользовательское `message_start` с этим текстом; `agent_settled` один на весь ход. Доказательство доставки — пользовательское сообщение в ленте, а не ответ `queued`. [Ж: steer.jsonl]

`prompt` с командой расширения отвечает `{disposition:"handled"}`, приходит `notify` расширения, `agent_start`/`agent_settled` отсутствуют. [Ж: handled.jsonl]

## 7. Фикстуры

| Файл | Что доказывает |
| --- | --- |
| `turn.jsonl` | полный текстовый ход и `get_state` |
| `tool_call.jsonl` | вызов `bash`, `tool_execution_*`, продолжение хода |
| `abort.jsonl` | `abort`, «Command aborted», `agent_settled{aborted:true}` |
| `abort_confirm.jsonl` | confirm, отмена, второй confirm при `abort` |
| `clear_queue.jsonl` | снятие влитого ввода |
| `steer.jsonl` | доставка `steer` и один `agent_settled` |
| `handled.jsonl` | команда расширения без хода |
| `session_create.jsonl` | создание сессии и id |
| `session_resume.jsonl` | продолжение по `--session <файл>` |
| `session_fork.jsonl` | форк в новый файл |
| `compaction.jsonl` | сжатие и отказ `prompt` во время него |
| `codemode_nested.jsonl` | три вызова из скрипта `codemode`: инструмент canterlot, `bash` и сорвавшееся чтение |
| `image.jsonl` | картинка в `prompt` |
| `long_bash.jsonl` | длинный вывод и файл полного вывода |
| `unicode.jsonl` | U+2028/U+2029 внутри строки |
| `no_models.jsonl` | отказ без моделей вместо зависания |
| `probe.jsonl` | `get_state`, модели, уровни, команды |
| `gate_ask_allow.jsonl` | `ask`: уведомление гейта, подтверждение владельца, исполнение `bash` |
| `gate_ask_deny.jsonl` | `ask`: отказ владельца, заблокированный вызов, ход продолжается |
| `gate_read_only.jsonl` | `read_only`: отказ без вопроса |
| `gate_interrupt.jsonl` | прерывание с открытым подтверждением гейта |

Все пути стенда заменены на `/srv/pi-test/…`; данные — только заглушка провайдера и вымышленные модели.

## 8. canterlot MCP

Canterlot не кладёт ссылку на `mcp.json` владельца: каталог агента получает свой файл, созданный с правами 0600 сразу при открытии. В нём всегда есть сервер `canterlot` с командой `<бинарник воркера> mcp-relay --socket <exec>/mcp.sock`, `exposure: "direct"` и секретом сокета литералом в `env`; секрета нет ни в окружении процесса Pi, ни в его командной строке. Остальные серверы — разобранные записи `mcpServers` владельца, верхнеуровневый `autoEnableCodemode` сохраняется, если это boolean. Сервер владельца с занятым именем `canterlot` переименовывается в первое свободное из `owner-canterlot`, `owner-canterlot-2`, …; диагностика называет фактическое имя. Испорченный или отсутствующий файл владельца оставляет только наш сервер (испорченный — ещё и с диагностикой). [И: `dist/extensions/mcp/config.js`, `loadMcpConfig`; `dist/core/mcp-servers.js`, `validateMcpServerConfig`]

Секрет в файле 0600 — та же схема, что у OpenCode. Она не прячет секрет от процесса того же uid: в `bypass` его `bash` может прочитать каталог агента. Допуск брокера на секрете не держится — он проверяет uid, родство процессов и только потом секрет. Для свободного чтения файл закрыт: защищённые пути включают каталог агента, каталог владельца и весь каталог исполнений воркера, поэтому `read`/`grep` соседних исполнений тоже не свободны. Путь аргумента разрешается как `dist/core/tools/path-utils.js`: снимается ведущий `@`, Unicode-пробелы приводятся к обычным, `~` раскрывается, относительный путь считается от cwd.

Изолированное исполнение (`isolate_mcp`, в том числе делегат и боковой чат) получает только `canterlot` и серверы из `[execution].delegate_mcp_servers`, скопированные по имени. Оно всегда запускается с `--no-approve`, поэтому проектный `<workdir>/.pi/mcp.json` не читается; серверы проекта не появляются и в сессии владельца без доверия проекту. Боковой чат использует набор `ToolSet::for_side`. [И: `dist/extensions/mcp/config.js`, `loadMcpConfig` — проектный файл только при `projectTrusted`]

Изоляцию держит не только файл: расширения владельца умеют регистрировать MCP-серверы (`pi.registerMcpServer`), и Pi подключает их рядом с файловыми. Поэтому контрольный файл несёт `isolated` и `mcp_allowed` (namespace `mcp__canterlot` и разрешённых серверов), а гейт в любом режиме, включая `bypass` и `owner`, закрывает вызов `mcp__*`, чей namespace из `pi.getAllTools()` не входит в список. Сервер без namespace под именем `mcp__*` тоже закрыт. Отчёт гейта о namespace, где есть чужой, даёт диагностику `pi_foreign_mcp`, но старт не отменяет. [Ж: pi_live `isolated_session_blocks_an_extension_mcp_server`]

Готовность — это зарегистрированные инструменты canterlot, а не только открытый сокет: гейт видит `mcp__canterlot*` в `pi.getAllTools()` и присылает отчёт `canterlot-mcp`, а брокер подтверждает допущенное соединение. Ожидание ограничено 30 с и остатком бюджета старта; иначе `pi_relay_unavailable`. Relay, который прошёл допуск и сразу вышел, инструментов не регистрирует, и старт отказывает. [Ж: pi_live `a_relay_that_authenticates_then_exits_fails_the_start`]

Имена инструментов — `mcp__canterlot__<инструмент>`; сервер доказывается полем `namespace.name` из `pi.getAllTools()`, потому что `sourceInfo.path` у всех MCP-серверов один (`builtin:mcp`). Свободные инструменты canterlot (общий список `MODE_FREE_TOOLS`) не спрашивают владельца в любом исполнении: свободен вызов только с подтверждённым namespace `mcp__canterlot`, а проектный конфиг, подменивший сервер `canterlot` своим, рвёт старт без подключения relay (`pi_relay_unavailable`), поэтому чужой сервер под этим именем свободным не становится. Несвободный инструмент canterlot в `ask` спрашивает владельца, как любой MCP. [Ж: pi_live `ask_frees_only_canterlot_mcp_tools`, `owner_session_canterlot_mcp_tool_asks_in_ask`, `owner_session_free_canterlot_mcp_tool_does_not_ask_in_ask`]

## 9. Разрез разговора на сообщении N

Проба 04.12.2026, задача плана №437: как отрезать разговор перед сообщением N («Откатить сюда») и как завести новую сессию с историей строго до N («Ветка отсюда»). Pi 1.8.0 через загрузчик и гейт canterlot (`--mode rpc`), с сервером MCP `canterlot` из `mcp.json`, провайдер — заглушка на loopback ([spikes/fork-probe](../../spikes/fork-probe)), без учётных данных и настоящих моделей. Разговор из трёх ходов M1–M3; решающее доказательство каждого PASS — тело запроса, которое получила заглушка на следующий ввод. Воспроизведение: `python3 spikes/fork-probe/pi_probe.py`.

**Сопоставление.** Своего id Pi не принимает, а `entry_appended` для сообщений пользователя не приходит. Надёжный способ: запомнить `leafId` до `prompt` и после хода взять из `get_entries {since}` новую запись `message` с ролью `user`; её id — `entryId` разреза, и он сохраняется в форках. `get_fork_messages` перечисляет сообщения всех веток файла, поэтому по порядку сопоставлять нельзя.

| № | Вопрос | Итог | RPC и факт | Доказательство |
| --- | --- | --- | --- | --- |
| 1 | Форк перед M2 | PASS | `--session <файл>`, затем `{"type":"fork","entryId":<запись M2>}`: процесс переходит на новый файл сессии (путь — из `get_state`), источник побайтово не изменён. Годится только запись пользователя (`Invalid entry ID for forking`) | [q1](evidence/fork_at/pi/q1_fork_before_m2.jsonl) |
| 2 | Источник цел | PASS | `--session <источник>`: M1–M3 на месте | [q2](evidence/fork_at/pi/q2_source_intact.jsonl) |
| 3 | Разрез на месте | PARTIAL | RPC нет. Есть только `ctx.navigateTree(entryId)` из команды расширения (проверено пробным расширением через `prompt "/…"`): тот же файл, обратимо (переход на прежний лист), старые записи остаются. Стоек только после нового ввода: сам переход в файл не пишется | [без ввода](evidence/fork_at/pi/q3a_rewind_by_extension_kill_before_input.jsonl), [с вводом](evidence/fork_at/pi/q3b_rewind_input_kill.jsonl) |
| 4 | Возобновление форка | PASS | SIGKILL, затем `--session <новый файл>`: разрез держится. Форк **перед первым сообщением** не создаёт файла до первого ответа: убитый до ввода, он пропадает | [q4](evidence/fork_at/pi/q4_resume_fork.jsonl), [q4b](evidence/fork_at/pi/q4b_fork_killed_before_first_input.jsonl) |
| 5 | Форк форка | PASS | id записей сохраняются; перед унаследованным M2 и перед M1 (пустая история) | [q5](evidence/fork_at/pi/q5_fork_of_fork.jsonl) |
| 6 | Модель форка | PASS | `set_model {provider, modelId}` после `fork` | [q6](evidence/fork_at/pi/q6_model_on_fork.jsonl) |
| 7 | Влитое (`steer`) | PASS | Обычная запись пользователя; разрез перед ней оставляет ход, в который вливали | [q7](evidence/fork_at/pi/q7_steered.jsonl) |
| 8 | Сжатие | PASS | `compact` на заглушке; форк и переход перед сообщением до сжатия возвращают исходную историю, форк после сжатия несёт сводку | [q8](evidence/fork_at/pi/q8_compaction.jsonl) |

Ловушки:

- **Гейт canterlot может уронить Pi после RPC `fork`.** Таймер `reportMcp` в `assets/gate.mjs` держит `pi` прежней сессии, пока не увидит `mcp__canterlot*`; после замены сессии обращение к нему бросает `This extension ctx is stale…`, и процесс завершается ([q1c](evidence/fork_at/pi/q1c_fork_before_mcp_is_ready.jsonl)). Воспроизведено с пустым `mcp.json`; по коду то же грозит `fork`, отправленному раньше статуса `mcp-ready`. Новый экземпляр гейта заводит свой таймер, поэтому перед следующим `fork` статус надо ждать заново (так делает проба). До выпуска разреза таймер следует гасить при смене сессии.
- `--fork <файл>` (так заводится боковой чат) копирует всю историю; RPC `fork` поверх него оставляет эту полную копию лишним файлом. Для ветки запускать `--session <источник>` и резать RPC.

**Вывод для canterlot.** И «Ветка отсюда», и «Откатить сюда» — RPC `fork` с переносом сессии на новый файл. Разрез на месте через расширение не стоит делать: он не документирован как RPC и теряется при SIGKILL без ввода. Прежде чем это подключать, нужны сопоставление `command_id` → `entryId` при доставке и правка таймера гейта.

## 10. Проверка 1.10.0 (12.12.2026)

Проверялся официальный пакет `@earendil-works/pi-coding-agent@1.10.0` из публичного реестра npm. Установка шла во временный префикс и кэш; `HOME`, каталог агента, сессии и `TMPDIR` — временные. Каталог владельца `~/.pi/agent`, его вход и настройки не читались и не менялись, глобальный npm-префикс не трогался. Провайдер — синтетическая заглушка OpenAI на loopback, сервер MCP — локальный синтетический stdio-сервер. Это настоящий RPC Pi через загрузчик canterlot, а не подмена адаптера.

**Обновление.** `scripts/pi-upgrade-check.sh 1.10.0` записал фикстуры во временный каталог и прогнал живой набор: 34 теста прошли, код 2 — фикстуры изменились. Нормализованное сравнение показало ровно один файл, `codemode_nested.jsonl`, и единственное смысловое отличие: в системной подсказке раздел `mcp_servers` заменён разделом `codemode`, где сервер с выдачей `codemode` значится `connecting`, пока не зарегистрирует инструменты. RPC-кадры, результаты инструментов и тексты хода не изменились. Это изменение отображения для модели, а не контракта. Исторические фикстуры 1.8.0/1.9.1 не перезаписаны.

**Pending namespace.** В 1.10 сервер с `codemode`/`deferred` инструментами не держит старт и не попадает в `pi.getAllTools()` до подключения. Canterlot не использует `reachesTools`, поэтому объявленное ломающим изменение не затрагивает адаптер. Гейт по-прежнему решает на `tool_call` по `namespace.name`, а при его отсутствии — по префиксу `mcp__`, и закрывает неизвестный сервер. В `ask` карточка `codemode` показывается первой, затем карточка вложенного MCP-вызова; отказ владельца не даёт результата `scripted pong`. В `read_only` `codemode` закрывается до запуска скрипта, карточки нет и вложенный вызов не исполняется. Ожидание проверяется без задержки по времени: на 1.10 сервер держится на локальном сокете-гейте, сообщает `ready` и ждёт `go`, а тест отпускает его только после начала вызова `codemode`; на 1.9 гейт не включается, чтобы старт не ждал сервер. `api("mcp__scripted__ping")` и `tools.mcp__scripted__ping({})` дожидаются регистрации, в результат попадает точный ответ сервера, а не исходник скрипта. Маркер вызова пишет только обработчик `tools/call`: успешный вызов владельца его создаёт, а отказ в `ask` и `read_only` оставляет отсутствующим. Живые проверки: `codemode_api_lookup_reaches_a_synthetic_tool`, `codemode_api_lookup_is_gated_in_ask_mode`, `read_only_blocks_codemode_before_a_nested_mcp_call`.

**Метаданные GPT-6.3 Astra.** В изолированном каталоге без входа каталог пакета (не RPC) отдаёт для `openai-codex/gpt-6.3-astra`: `contextWindow` 272000, `maxTokens` 128000, вход `text` и `image`, рассуждения включены. Доступные уровни: `minimal` (отправляется провайдеру как `low`), `low`, `medium`, `high`, `xhigh`, `max`; `off` скрыт, потому что провайдер не принимает `none` и `minimal`. Синтетический `models.json` с `modelOverrides` только для `contextWindow = 872000` меняет лишь это поле: `maxTokens`, `input`, `reasoning` и `thinkingLevelMap` сохраняются. Значит, владелец может поднять окно, не теряя остальные свойства модели; canterlot сам `models.json` не пишет. Реальный вход и запросы к провайдеру не использовались.

**Версии.** Проверка semver идёт по числовым тройкам: `1.10.0` больше `1.9.1` и получает метку `Verified`, а `1.11.0` — `UntestedNewer`. Строковое сравнение, где `1.10.0` младше `1.9.0`, в политике Pi не используется.

**Ограничения.** Живой набор не включал пробу лимитов Kimi (она читает настоящий вход владельца), реальные модели и провайдеры не вызывались. Каталог моделей без входа не отдаёт встроенные модели через RPC, поэтому метаданные GPT-6.3 Astra сняты из того же установленного пакета в процессе, без сети. Новые фикстуры 1.10.0 в репозиторий не записывались: сравнение с 1.9.1 достаточно для вывода о единственном изменении отображения.
