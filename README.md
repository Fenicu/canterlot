# Canterlot

<p align="center">

[![GitHub](https://img.shields.io/badge/GitHub-Fenicu%2Fcanterlot-brightgreen?logo=github)](https://github.com/Fenicu/canterlot)
![версия](https://img.shields.io/badge/%D0%B2%D0%B5%D1%80%D1%81%D0%B8%D1%8F-1.75.1-00f4ee)
[![история](https://img.shields.io/badge/%D0%B8%D1%81%D1%82%D0%BE%D1%80%D0%B8%D1%8F-CHANGES.rst-6c757d)](CHANGES.rst)
[![лицензия](https://img.shields.io/badge/%D0%BB%D0%B8%D1%86%D0%B5%D0%BD%D0%B7%D0%B8%D1%8F-MIT-blue)](LICENSE)
![агенты](https://img.shields.io/badge/%D0%B0%D0%B3%D0%B5%D0%BD%D1%82%D1%8B-Claude%20Code%20%C2%B7%20Codex%20%C2%B7%20OpenCode%20%C2%B7%20Pi-1f5457)
![Rust](https://img.shields.io/badge/rust-1.100.0-orange?logo=rust)
![SvelteKit](https://img.shields.io/badge/SvelteKit-3-FF3E00?logo=svelte&logoColor=white)
![PostgreSQL](https://img.shields.io/badge/PostgreSQL-18-4169E1?logo=postgresql&logoColor=white)
![Node](https://img.shields.io/badge/node-24-339933?logo=node.js&logoColor=white)

</p>

Canterlot — self-hosted хаб для агентов программирования. Claude Code, Codex, OpenCode и Pi работают на ваших машинах, а вы ведёте их с телефона или компьютера: читаете ленту, отвечаете на разрешения и вопросы, раздаёте задачи делегатам и следите за лимитами подписок. Canterlot рассчитан на одного владельца и несколько его машин.

Разработка идёт в [Forgejo](https://git.fenicu.com/Fenicu/canterlot); GitHub — зеркало.

## Установка

Проще всего — Docker «всё в одном»: хаб, PWA, воркер с агентами и диктовка поднимаются одним файлом, на хосте нужен только Docker с compose (x86_64):

```bash
curl -fsSLO https://github.com/Fenicu/canterlot/releases/latest/download/compose.yaml
docker compose up -d && docker compose logs init   # ссылка первого входа на http://localhost:8480
```

CLI агентов воркер скачивает из npm при первом старте. Вход в провайдеров делается внутри контейнера воркера, для OpenCode — командой `canterlot-worker opencode auth login`; на машине с новым воркером OpenCode можно подключить из приложения на карточке машины. Доступ с телефона, переменные, обновление (в том числе кнопкой в настройках с необязательным `compose.updater.yaml`) и ограничения — в [docs/deploy/compose.md](docs/deploy/compose.md).

Другие способы:

- **Установщик одной строкой**: `curl -fsSL https://github.com/Fenicu/canterlot/releases/latest/download/install.sh | bash` ставит хаб, базу, Caddy и PWA в Docker, а воркер — службой на хосте ([подробнее](docs/deploy/release-archives.md#установка-одной-строкой)).
- **Из архивов выпуска**: собранные хаб, воркер и PWA для x86_64 и glibc 2.41 и новее (Debian 13, Ubuntu 25.04) лежат в [выпусках на GitHub](https://github.com/Fenicu/canterlot/releases); понадобятся PostgreSQL 18, Caddy и CLI нужных агентов (`claude`, `codex`, `opencode`, `pi`). Пошагово, вместе со второй машиной, раннерами и обновлением, — в [docs/deploy/release-archives.md](docs/deploy/release-archives.md). Уже работающую ручную установку в установщик переводит `sudo canterlot adopt` (фазы и возврат — в том же документе).
- **Из исходников** — в [docs/development.md](docs/development.md).

## Скриншоты

<p align="center">
  <a href="docs/screenshots/desktop-dark.png"><img src="docs/screenshots/desktop-dark.png" width="100%" alt="Рабочий стол: список сессий, чат оркестратора с карточками плана и правая панель плана и делегатов"></a>
</p>
<p align="center">
  <a href="docs/screenshots/sessions-dark.png"><img src="docs/screenshots/sessions-dark.png" width="24%" alt="Телефон: список сессий с разделом «Ждут вас» и лимитами четырёх подписок"></a>
  <a href="docs/screenshots/chat-light.png"><img src="docs/screenshots/chat-light.png" width="24%" alt="Телефон: чат с правкой файла, прогоном тестов и сообщением в очереди"></a>
  <a href="docs/screenshots/permission-dark.png"><img src="docs/screenshots/permission-dark.png" width="24%" alt="Телефон: карточка разрешения на команду"></a>
  <a href="docs/screenshots/delegation-dark.png"><img src="docs/screenshots/delegation-dark.png" width="24%" alt="Телефон: лист делегирования с состоянием делегатов"></a>
</p>
<p align="center">
  <a href="docs/screenshots/limits-light.png"><img src="docs/screenshots/limits-light.png" width="24%" alt="Телефон: окна Claude, Codex, OpenCode Go и Kimi"></a>
  <a href="docs/screenshots/branch-light.png"><img src="docs/screenshots/branch-light.png" width="24%" alt="Телефон: «Ветка отсюда» к другому агенту и модели с поправленным сообщением"></a>
  <a href="docs/screenshots/models-dark.png"><img src="docs/screenshots/models-dark.png" width="24%" alt="Телефон: выбор модели с недавними и группами провайдеров и вендоров"></a>
  <a href="docs/screenshots/machines-dark.png"><img src="docs/screenshots/machines-dark.png" width="24%" alt="Телефон: ресурсы машины и очередь тяжёлых задач"></a>
</p>
<p align="center">
  <a href="docs/screenshots/desktop-light.png"><img src="docs/screenshots/desktop-light.png" width="100%" alt="Рабочий стол в светлой теме: список сессий и чат с раскрытой правкой файла"></a>
</p>

## Возможности

- **Лента и список.** Ответы, вызовы инструментов и субагенты идут одной лентой. Сессии, которым нужен ваш ответ, собраны наверху списка в разделе «Ждут вас».
- **Наглядные ответы.** В чате можно посмотреть схему, сравнить показатели или заполнить форму. Предложенный ответ можно проверить и добавить в черновик. Отправляете его только вы.
- **Разрешения, вопросы и секреты.** Агент спрашивает карточкой, вы отвечаете одним касанием. Секрет вводится один раз отдельной карточкой и хранится только в файле в tmpfs на машине сессии.
- **Ветка и откат.** «Ветка отсюда» на любом своём сообщении начинает новую сессию с другим агентом или моделью: у того же агента Claude Code или Codex история переносится целиком, когда на машине есть точка разреза, иначе текстом, код берётся с коммита того хода. «Откатить сюда» возвращает разговор к своему сообщению и кладёт его обратно в поле ввода; файлы и коммиты остаются как есть.
- **Очередь сообщений.** Пока идёт ход, новое сообщение встаёт в очередь или вливается в текущий ход. Черновики и вложения общие для всех устройств.
- **Выбор модели.** Лист с поиском: сверху недавние модели, ниже группы по провайдерам, а большой провайдер вроде OpenRouter разбит по вендорам. Бесплатные модели OpenCode помечены. Вариант «Авто» отдаёт выбор агента и модели политике маршрутизации.
- **Делегирование и план.** Оркестратор раздаёт задачи делегатам в отдельных рабочих копиях, в том числе на другой машине, ведёт доску плана и принимает результат. Исполнителя выбирает ваша политика маршрутизации по типу задачи и остатку лимитов.
- **Лимиты по подпискам.** Окна Claude Max, ChatGPT, OpenCode Go и Kimi (пятичасовое, недельное, месячное), подписка названа по тарифу или своим именем, вторая подписка того же провайдера считается отдельно. Есть прогноз расхода, пауза и автопродолжение после сброса, цена каждого хода и напоминание о дне оплаты. Экран «Использование моделей» отдельно показывает вход и выход в токенах по каждой модели за выбранный период и за всё время.
- **Временные ошибки API.** Если ход оборвался на перегрузке модели или ошибке сервера, canterlot сам продолжает сессию через 1, 3 и 10 минут.
- **Машины.** Ресурсы, сторож кэшей и утёкших процессов, очередь тяжёлых задач, команды на месте и раннеры для сборок. На карточке машины видны и правятся MCP-серверы и набор моделей OpenCode; каталоги моделей Pi и OpenCode обновляются без перезапуска воркера.
- **Инструкции агентов.** Глобальные и проектные `CLAUDE.md` и `AGENTS.md` правятся из приложения с показом разницы перед записью.
- **Память и поиск.** Общая память агентов с доменами `work` и `personal` и поиск по истории всех сессий.
- **Будильники и расписание.** Агент просыпается по времени, по состоянию других сессий или по сбросу лимита; повторяющиеся задачи идут по cron.
- **Ввод.** Диктовка с локальным распознаванием, меню slash-команд и навыков, подсказка следующего сообщения, вставка файлов и скриншотов. Прикреплённую картинку можно обрезать, дорисовать от руки и подписать стрелками.
- **Уведомления.** Пуши через Gotify, когда сессия ждёт вас, закончила ход или упала.
- **Интерфейс.** PWA для телефона, планшета и компьютера, пятнадцать тем в светлом и тёмном режиме. Без связи таймеры останавливаются, а приложение показывает время последних данных.

Полный перечень — в [docs/features.md](docs/features.md), история изменений — в [CHANGES.rst](CHANGES.rst).

## Архитектура

- **Хаб** (`canterlot-hub`, Rust) хранит состояние в PostgreSQL, отдаёт HTTP и WebSocket для PWA и сам проверяет вход владельца: пароль, ключи доступа, ссылка восстановления, сеансы.
- **Воркер** (`canterlot-worker`, Rust) стоит на каждой рабочей машине, запускает CLI агентов и подключается к хабу по gRPC поверх TLS; сессии переживают перезапуск воркера.
- **PWA** — статическая сборка SvelteKit. Её раздаёт обратный прокси Caddy, отдельного сервера приложений нет.
- **Диктовка** — необязательная служба `canterlot-speech` на хосте хаба (GigaAM-Multilingual-v2 через ONNX Runtime на GPU NVIDIA, живой хвост потоком); отдельный int8-пакет сохраняет живой хвост в запасном режиме на CPU. Звук и текст не попадают на диск.

Подробнее — в [docs/design](docs/design/README.md).

## Документация

- [Возможности](docs/features.md) — полный перечень того, что умеют интерфейс и инструменты агента.
- [Docker «всё в одном»](docs/deploy/compose.md) — установка одним файлом compose, доступ с телефона, обновление.
- [Развёртывание из архивов](docs/deploy/release-archives.md) и [пилотный контур](docs/deploy/pilot.md) — установка, Caddy, выкат и обновление.
- [Конфигурация](docs/configuration.md) — `hub.toml` и `worker.toml`, адаптеры и версии CLI, лимиты, пуши, раннеры.
- [HTTP и вход](docs/http.md) — вход владельца, сеансы, CSRF, Caddy и WSS.
- [PWA](docs/pwa.md) — модули клиента, статическая публикация (CSP и `wss://<origin-host>`), установка и обновление.
- [Контракт API](docs/design/api.md) — маршруты, ошибки и события; машинные схемы в `docs/api/`.
- [Проектирование](docs/design/README.md) — автоматы состояний, порядок блокировок, идемпотентность и восстановление.
- [Разработка](docs/development.md) — тулчейн, проверки, гейт, сборка и выпуск. Canterlot разрабатывают ИИ-агенты; правила для них — в [AGENTS.md](AGENTS.md).
- [Версионирование](docs/versioning.md) — правила бампа и проверка версии.

## Версия и лицензия

Текущая версия — 1.75.1. История изменений — [CHANGES.rst](CHANGES.rst).

Canterlot распространяется по лицензии MIT, текст — [LICENSE](LICENSE). Сторонние зависимости и их лицензии — [docs/licenses/THIRD_PARTY.md](docs/licenses/THIRD_PARTY.md).
