# Установка в Docker Compose

Весь canterlot одним `docker compose up -d`: хаб, PostgreSQL, Caddy с PWA, воркер с агентами и диктовка. На хосте нужен только Docker Engine с плагином compose, архитектура x86_64. Это быстрый способ попробовать canterlot и держать небольшую установку. Для полноценной рабочей машины агентам нужны инструменты хоста, и тогда подходит [родной воркер](#отличия-от-родного-воркера).

Это отдельная поставка, не [установщик `canterlot`](release-archives.md#установка-одной-строкой): у неё свои имя проекта, подсети и тома, и обе могут стоять на одном хосте.

## Быстрый старт

Образы выпуска лежат в двух реестрах с одними и теми же digest: `ghcr.io/fenicu`, из которого они берутся по умолчанию, и `git.fenicu.com/fenicu` — собственный реестр проекта, где выпуск появляется первым (`CANTERLOT_REGISTRY` в `.env`).

```bash
mkdir -p canterlot/projects && cd canterlot
curl -fsSLO https://github.com/Fenicu/canterlot/releases/latest/download/compose.yaml
curl -fsSLO https://github.com/Fenicu/canterlot/releases/latest/download/env.example
docker compose up -d
docker compose logs init | grep 'canterlot: sign-in link' | tail -n 1
```

Последняя команда печатает строку `canterlot: sign-in link: …`. Ссылка действует 10 минут и срабатывает один раз. Откройте её в браузере на этом же компьютере (`http://localhost:8480`), затем в «Настройки» → «Вход и безопасность» задайте пароль или добавьте ключ доступа. Новую ссылку выдаёт

```bash
docker compose exec hub canterlot-hub auth recovery-link --config /etc/canterlot/hub/hub.toml
```

Пока у владельца нет ни пароля, ни ключа, каждый запуск `init` тоже печатает новую ссылку. Журнал `init` читают только root и группа `docker`, а они и так распоряжаются хостом.

Без файла `.env` действуют значения по умолчанию. Чтобы что-то изменить, скопируйте `env.example` в `.env` рядом с `compose.yaml` и раскомментируйте нужные строки.

Каталог `./projects` виден агентам как `/workspace`. Воркер работает от uid и gid 1000. Если ваши проекты принадлежат другому пользователю, задайте `CANTERLOT_UID` и `CANTERLOT_GID` (их печатают `id -u` и `id -g`), иначе агенты не смогут писать в каталог, а git откажется с `dubious ownership`. Ноль не принимается.

### Первый запуск и место на диске

Сам стек поднимается примерно за минуту после загрузки образов. Образы на диске занимают примерно: хаб 0,3 ГБ, воркер 0,6 ГБ, web и speech меньше 0,2 ГБ каждый, образ модели диктовки 2,6 ГБ (загружается около 1 ГБ) и отдельно PostgreSQL.

Агентских CLI в образах нет. Воркер при первом старте ставит Claude Code, Codex, OpenCode и Pi из npm в свой том, в версиях, закреплённых выпуском. На диске это около 2 ГБ самих CLI и около 0,9 ГБ кэша npm; в пробном прогоне установка заняла около 6 минут. Пока она идёт, машина `compose` в PWA не на связи. Ход виден в `docker compose logs -f worker`.

Без выхода в npm хаб, PWA и диктовка работают, а на карточке машины `compose` (экран «Машины») каждый агент значится «не установлен» с причиной последней неудачи; начать на нём сессию нельзя. Повтор установки — `docker compose restart worker`. Если при обновлении версии установка не прошла, агент остаётся на прежней версии, а причина видна только в `docker compose logs worker`.

## Вход агентов в провайдеров

Входы выполняются внутри контейнера воркера тем же пользователем, от которого работают агенты:

```bash
docker compose exec worker claude                      # затем /login
docker compose exec worker codex login --device-auth
docker compose exec worker pi                          # затем /login
```

У OpenCode под управлением воркера своя база, и обычный `opencode auth login` в контейнере до неё не доходит. Вход делается в базу воркера, когда нет идущих сессий OpenCode:

```bash
docker compose exec worker sh -c 'd=$HOME/.local/state/canterlot-worker/opencode
XDG_DATA_HOME=$d/data XDG_STATE_HOME=$d/state XDG_CACHE_HOME=$d/cache \
  opencode auth login --standalone'
docker compose restart worker
```

`--standalone` обязателен: без него команда идёт через фоновую службу OpenCode. Проверить входы можно той же командой с `auth list` вместо `auth login`.

Если `CANTERLOT_UID` не 1000, вызывайте через точку входа образа, например `docker compose exec worker /usr/local/lib/canterlot/entrypoint.sh claude`: она заводит запись о пользователе, без которой часть программ не стартует.

Входы, настройки и истории CLI лежат в домашнем каталоге `/home/canterlot`, это том `worker-home`. Они переживают перезапуск и обновление. Если после входа агент или его модели не появились в PWA за несколько минут, перезапустите воркер: `docker compose restart worker` (идущие сессии при этом остановятся).

Имя и почту для коммитов можно задать там же: `docker compose exec worker git config --global user.name "…"` и так же `user.email`. Если нужны ключи ssh или готовый `.gitconfig` хоста, не правьте `compose.yaml` (обновление заменит его), а положите рядом `compose.override.yaml`:

```yaml
services:
  worker:
    volumes:
      - ~/.gitconfig:/home/canterlot/.gitconfig:ro
      - ~/.ssh:/home/canterlot/.ssh:ro
```

Compose читает этот файл сам; если задан `COMPOSE_FILE`, впишите его туда. Агент в режиме bypass может прочитать всё, что смонтировано, поэтому отдавайте только то, что готовы ему доверить.

<a id="opencode-providers"></a>

### Модели OpenCode

В выборе модели по умолчанию есть только модели `opencode-go`. Другие провайдеры, в которых вы вошли или которые описали в `/home/canterlot/.config/opencode/opencode.json`, перечислите в `.env` и выполните `docker compose up -d`:

```bash
CANTERLOT_OPENCODE_PROVIDERS=anthropic,openrouter
# необязательно: оставить у провайдера только часть моделей и выбрать первую в списке
CANTERLOT_OPENCODE_PROVIDER_MODELS=openrouter=anthropic/*,openrouter=*:free
CANTERLOT_OPENCODE_DEFAULT_MODEL=openrouter/anthropic/claude-sonnet-4.5
```

Идентификатор провайдера — это часть имени модели до первой `/`: латинские буквы, цифры, `.`, `_` и `-`. Шаблон фильтра сравнивается с остальной частью имени, `*` допускается только в начале и в конце. Фильтр и модель по умолчанию могут называть только `opencode-go` и провайдеров из списка. С негодным значением `init` отказывает (`invalid CANTERLOT_OPENCODE_…`), и `up -d` заканчивается ошибкой. Эти настройки `init` записывает в `worker.toml`, поэтому их смена пересоздаёт воркер, и идущие сессии останавливаются.

## Переменные

Все настройки задаются в `.env`; образец с пояснениями — `env.example`.

| Переменная | По умолчанию | Что задаёт |
| --- | --- | --- |
| `COMPOSE_PROJECT_NAME` | `canterlot-aio` | имя проекта compose и приставка имён томов. Другое имя — это другая, пустая установка |
| `COMPOSE_FILE` | не задана | список файлов через двоеточие, чтобы включить `compose.grpc.yaml`, `compose.sandbox.yaml` и `compose.updater.yaml` |
| `CANTERLOT_REGISTRY` | `ghcr.io/fenicu` | реестр образов выпуска: `ghcr.io/fenicu` для всех или `git.fenicu.com/fenicu` — собственный реестр проекта, где выпуски появляются первыми |
| `CANTERLOT_ORIGIN` | `http://localhost:8480` | адрес PWA вида `scheme://host[:port]`: разрешённый origin, область cookie, сайт Caddy и RP ID ключей входа |
| `CANTERLOT_TLS` | `off` | `off` (HTTP, только `localhost` и `127.0.0.1`), `acme` или `internal` |
| `CANTERLOT_ACME_EMAIL` | пусто | необязательная почта учётной записи ACME |
| `CANTERLOT_HTTP_BIND` | `127.0.0.1:8480` | адрес и порт на хосте для порта 80 Caddy |
| `CANTERLOT_HTTPS_BIND` | `127.0.0.1:8443` | адрес и порт на хосте для порта 443 Caddy |
| `CANTERLOT_OWNER_LOGIN` | `owner` | логин владельца для входа паролем |
| `CANTERLOT_PROJECTS` | `./projects` | каталог хоста, который воркер видит как `/workspace` |
| `CANTERLOT_UID` | `1000` | uid воркера и агентов |
| `CANTERLOT_GID` | `1000` | gid воркера и агентов |
| `CANTERLOT_GRPC_PUBLIC` | пусто | `host:port`, под которым хаб видят другие машины: имя в сертификате и в коде присоединения |
| `CANTERLOT_GRPC_BIND` | пусто | адрес и порт на хосте для `compose.grpc.yaml` |
| `CANTERLOT_UPSTREAM_NET` | `172.30.232` | первые три октета подсети `/24` между Caddy и хабом; Caddy получает адрес `.10`, и хаб доверяет только ему |
| `CANTERLOT_CORE_SUBNET` | `172.30.233.0/24` | подсеть между хабом и воркером |
| `CANTERLOT_DICTATION` | `on` | `off` убирает диктовку из PWA |
| `CANTERLOT_RELEASE_CHECK` | `on` | хаб сам спрашивает GitHub о новом выпуске и показывает его в настройках; `off` — ни одного запроса наружу |
| `CANTERLOT_RELEASE_BASE` | пусто | адрес источника выпусков вместо GitHub, вместе с путём; нужен только стендам и сквозной проверке, обычной установке не задаётся |
| `CANTERLOT_SPEECH_MODEL` | `gigaam-ml2-int8` | модель диктовки; выпуск предлагает только эту |
| `CANTERLOT_SPEECH_THREADS` | `4` | потоки распознавания службы `speech` |
| `CANTERLOT_OPENCODE_PROVIDERS` | пусто | [провайдеры OpenCode](#opencode-providers) в выборе модели сверх `opencode-go`, через запятую |
| `CANTERLOT_OPENCODE_PROVIDER_MODELS` | пусто | фильтр их моделей: пары `провайдер=шаблон` через запятую |
| `CANTERLOT_OPENCODE_DEFAULT_MODEL` | пусто | модель OpenCode `провайдер/модель`, первая в выборе |
| `CANTERLOT_CLI_CLAUDE` | пусто | версия Claude Code вместо закреплённой выпуском: `latest` или `X.Y.Z` |
| `CANTERLOT_CLI_CODEX` | пусто | то же для Codex |
| `CANTERLOT_CLI_OPENCODE` | пусто | то же для OpenCode |
| `CANTERLOT_CLI_PI` | пусто | то же для Pi |

Своя версия CLI ставится без lock-файла выпуска, то есть без проверки целостности пакетов; воркер пишет об этом в журнал. Закреплённые версии и минимальные поддерживаемые перечислены в [конфигурации](../configuration.md).

### Применить изменения

```bash
docker compose up -d
```

Настройки хаба пишет в `hub.toml` служба `init`. Если изменилась одна из них (`CANTERLOT_ORIGIN`, `CANTERLOT_OWNER_LOGIN`, `CANTERLOT_GRPC_PUBLIC`, `CANTERLOT_DICTATION`, `CANTERLOT_RELEASE_CHECK`, `CANTERLOT_RELEASE_BASE`, `CANTERLOT_UPSTREAM_NET`), `up -d` после `init` пересоздаёт и хаб. Так же смена переменной `CANTERLOT_OPENCODE_…`, которые `init` пишет в `worker.toml`, пересоздаёт воркер. После смены `CANTERLOT_UPSTREAM_NET` или `CANTERLOT_CORE_SUBNET` сначала выполните `docker compose down`, затем `docker compose up -d`.

## Доступ с телефона

PWA на телефоне требует HTTPS. Режим `off` по умолчанию слушает только `127.0.0.1` самого хоста и не принимает другие имена: защищённые cookie и ключи доступа работают без HTTPS только на `localhost`.

### Только этот компьютер или туннель: `off`

Менять ничего не нужно. Если стек стоит на удалённом сервере, а открыть его хочется со своего компьютера, пробросьте порт: `ssh -L 8480:localhost:8480 user@hub.example.internal`, затем откройте `http://localhost:8480`.

### Домен с сертификатом Let's Encrypt: `acme`

Домен должен указывать на хост, а порты 80 и 443 быть доступны из интернета.

```dotenv
CANTERLOT_ORIGIN=https://chat.example.com
CANTERLOT_TLS=acme
CANTERLOT_HTTP_BIND=0.0.0.0:80
CANTERLOT_HTTPS_BIND=0.0.0.0:443
CANTERLOT_ACME_EMAIL=
```

Те же порты занимает установщик `canterlot` в своём режиме `acme`: вдвоём на одном адресе они не уживутся. Страница входа окажется доступна всему интернету, поэтому сразу задайте пароль или ключ доступа.

### Имя в локальной сети с УЦ Caddy: `internal`

```dotenv
CANTERLOT_ORIGIN=https://canterlot.lan
CANTERLOT_TLS=internal
CANTERLOT_HTTP_BIND=0.0.0.0:80
CANTERLOT_HTTPS_BIND=0.0.0.0:443
```

Имя `canterlot.lan` должно разрешаться на телефоне в адрес хоста (запись в DNS роутера). Можно взять и адрес, но с IP-адресом вместо имени ключи доступа недоступны, вход только паролем. Если 443 занят, опубликуйте другой порт и впишите его в origin: `CANTERLOT_HTTPS_BIND=0.0.0.0:8443`, `CANTERLOT_ORIGIN=https://canterlot.lan:8443`.

Сертификат подписывает собственный УЦ Caddy, и его корневой сертификат нужно установить на каждое устройство:

```bash
docker compose cp web:/data/caddy/pki/authorities/local/root.crt canterlot-root.crt
```

Передайте файл на телефон. Android: настройки безопасности → установка сертификата → «Сертификат ЦС». iOS: установите профиль, затем включите полное доверие в «Основные» → «Об этом устройстве» → «Доверие сертификатам». Браузеру со своим хранилищем сертификатов может понадобиться отдельная настройка. УЦ хранится в томе `caddy-data`; если том потерять, появится новый УЦ и его придётся ставить заново.

### Смена адреса

После смены `CANTERLOT_ORIGIN` примените изменения [как выше](#применить-изменения). Ключи доступа привязаны к старому адресу. Если пароля у вас нет, а ключи есть, `init` напечатает новую ссылку входа: войдите по ней и добавьте ключ заново.

## Другая машина с родным воркером

Чтобы подключить к этому хабу ещё одну машину, опубликуйте gRPC. Скачайте override рядом с `compose.yaml`:

```bash
curl -fsSLO https://github.com/Fenicu/canterlot/releases/latest/download/compose.grpc.yaml
```

и добавьте в `.env`:

```dotenv
COMPOSE_FILE=compose.yaml:compose.grpc.yaml
CANTERLOT_GRPC_BIND=0.0.0.0:7443
CANTERLOT_GRPC_PUBLIC=hub.example.internal:7443
```

Примените изменения и выдайте код привязки:

```bash
docker compose up -d
docker compose exec hub canterlot-hub machine join-code --config /etc/canterlot/hub/hub.toml --name machine-b
```

Дальше всё как у установщика: [добавить машину](release-archives.md#добавить-машину). Без `compose.grpc.yaml` gRPC наружу не выходит, а PostgreSQL не публикуется ни в каком случае.

## Второй стек на одном хосте

Нужны другой каталог, другое имя проекта, другие подсети и порты. `.env` второго стека:

```dotenv
COMPOSE_PROJECT_NAME=canterlot-aio-2
CANTERLOT_ORIGIN=http://127.0.0.1:8580
CANTERLOT_HTTP_BIND=127.0.0.1:8580
CANTERLOT_HTTPS_BIND=127.0.0.1:8543
CANTERLOT_UPSTREAM_NET=172.30.234
CANTERLOT_CORE_SUBNET=172.30.235.0/24
```

Адрес `127.0.0.1` вместо `localhost` выбран намеренно: cookie не различают порты, и два стека на одном имени разлогинивали бы друг друга. Ключи доступа с IP-адресом недоступны, во втором стеке входите паролем. У каждого стека свои тома и своя установка; образы общие.

## Диктовка

Распознавание идёт на CPU в службе `speech`, без GPU; звук не покидает хост. Модель одна: `gigaam-ml2-int8` (GigaAM-Multilingual-v2, int8). Служба `speech-model` один раз копирует её из образа в том `speech-models`.

- Память: около 2 ГиБ, пока движок загружен, с пиками до 3 ГиБ; предел контейнера 3 ГиБ.
- Холодная загрузка движка — около 16 секунд. Она начинается при фокусе поля ввода; после 30 минут простоя движок выгружается.
- При 4 потоках итоговый текст фразы длиной 12 с приходит примерно через 1,3 с после её конца, при 8 потоках — примерно через 0,9 с. Это замеры на серверном процессоре; живой хвост идёт в обоих случаях.
- Микрофон браузер даёт только по HTTPS или на `localhost`.

Число потоков задаёт `CANTERLOT_SPEECH_THREADS`, по умолчанию 4. Предела CPU у контейнера `speech` нет, поэтому стек запускается и на хосте, где процессоров меньше. Если нужен жёсткий предел, добавьте его в `compose.override.yaml`, не больше числа процессоров хоста (если задан `COMPOSE_FILE`, впишите этот файл и туда):

```yaml
services:
  speech:
    cpus: 2
```

`CANTERLOT_DICTATION=off` убирает микрофон из PWA, и движок не загружается. Служба `speech` при этом всё равно запущена и простаивает, а образ модели всё равно скачивается.

## Режим «только чтение» у Codex

Песочница Codex (bubblewrap) не стартует в контейнере с профилями Docker по умолчанию. Поэтому без дополнительной настройки у Codex на этой машине нет режима `read_only` (PWA его не предлагает и объясняет причину), а боковой чат и отчёт рутины из сессии Codex хаб отклоняет. Режимы `ask` и `bypass` работают, остальные агенты не затронуты.

Включить песочницу можно файлом `compose.sandbox.yaml`:

```bash
curl -fsSLO https://github.com/Fenicu/canterlot/releases/latest/download/compose.sandbox.yaml
```

```dotenv
COMPOSE_FILE=compose.yaml:compose.sandbox.yaml
```

и `docker compose up -d`. Вместе с gRPC: `COMPOSE_FILE=compose.yaml:compose.grpc.yaml:compose.sandbox.yaml`.

Файл снимает с контейнера воркера seccomp, AppArmor и маскировку системных путей. Это ослабляет изоляцию всего контейнера, а не только Codex, то есть и для агентов в режиме bypass. Включайте его, только если режим «только чтение» нужен. Воркер сам проверяет, заработала ли песочница; коды отказа описаны в [конфигурации](../configuration.md).

## Обновление

Команды выполняются на хосте в каталоге с `compose.yaml`. Хаб сам узнаёт о новом выпуске на GitHub (`CANTERLOT_RELEASE_CHECK`) и показывает его вместе с заметками в «Настройки» → «Приложение»; команда ниже остаётся запасным способом. PWA показывает её же: действующую версию она подставляет сама, новую вы вписываете.

```bash
OLD=A.B.C   # действующая версия
V=X.Y.Z     # новая, из списка выпусков на GitHub
url=https://github.com/Fenicu/canterlot/releases/download/v$V
test -f compose.yaml &&
(for f in compose*.yaml; do
  [ -f "$f.$OLD.prev" ] || { cp "$f" "$f.$OLD.part" && mv "$f.$OLD.part" "$f.$OLD.prev"; } || exit 1
done) &&
mkdir -p "release-$V" &&
(cd "release-$V" &&
  curl --fail-early -fsSL --remote-name-all "$url/compose.yaml" "$url/compose.grpc.yaml" "$url/compose.sandbox.yaml" "$url/compose.updater.yaml" "$url/SHA256SUMS" &&
  for f in compose.yaml compose.grpc.yaml compose.sandbox.yaml compose.updater.yaml; do grep " [ *]$f\$" SHA256SUMS | sha256sum -c - || exit 1; done) &&
cp "release-$V/compose.yaml" "release-$V/compose.grpc.yaml" "release-$V/compose.sandbox.yaml" "release-$V/compose.updater.yaml" . &&
docker compose pull &&
docker compose up -d
```

Одного `docker compose pull` недостаточно: образы в `compose.yaml` закреплены по digest, и новую версию приносит только новый файл. `.env` и `compose.override.yaml` команды не меняют. На время обновления стек недоступен, идущие сессии и задачи воркера заканчиваются с итогом `machine_shutdown`; сессия продолжается следующим сообщением. Новые закреплённые версии CLI воркер скачивает при старте.

### Обновление кнопкой

Если в `COMPOSE_FILE` есть `compose.updater.yaml`, тот же выпуск можно поставить из PWA одной кнопкой. Команда выше остаётся запасным путём и работает всегда.

**Контейнер `updater` равносилен root на хосте.** Ему смонтированы сокет Docker и каталог установки, поэтому он может запускать любые контейнеры и менять ваши файлы. Воркер этого сокета не видит; связь идёт только через unix-сокет `updater.sock`, доступный хабу (группа 980), а TCP-портов у обновления нет. Включайте файл, только если такой уровень доступа приемлем.

Включить (файл берётся из **действующей** версии, а не из последней):

```bash
V=$(sed -n '1s/^# canterlot \([0-9][0-9.]*\).*/\1/p' compose.yaml)
url=https://github.com/Fenicu/canterlot/releases/download/v$V
tmp=$(mktemp -d)
curl --fail-early -fsSL -o "$tmp/compose.updater.yaml" "$url/compose.updater.yaml" -o "$tmp/SHA256SUMS" "$url/SHA256SUMS"
(cd "$tmp" && grep " [ *]compose.updater.yaml\$" SHA256SUMS | sha256sum -c -) &&
install -m 0644 "$tmp/compose.updater.yaml" .
rm -rf -- "$tmp"
```

Добавьте `compose.updater.yaml` в `COMPOSE_FILE` рядом с остальными файлами, например:

```dotenv
COMPOSE_FILE=compose.yaml:compose.grpc.yaml:compose.sandbox.yaml:compose.updater.yaml
```

и выполните `docker compose up -d`. Отключить: уберите файл из `COMPOSE_FILE` и выполните `docker compose up -d --remove-orphans`. Тома `<проект>_updater-run` и `<проект>_updater-state` при этом остаются; их можно удалить вручную, когда журналы больше не нужны.

Кнопка доступна только на rootful Docker Engine для Linux x86_64. Если Docker работает без root или с userns-remap, хаб показывает причину, а обновление отказывает; команда выше при этом работает.

Что делает кнопка: хаб проверяет, что выпуск новее и его файлы сходятся с `SHA256SUMS`; `updater` скачивает файлы в том состояния, сверяет их, проверяет окружение владельца, место на диске и итоговый `docker compose config`, записывает принятый прогон и сразу отвечает хабу. Отказ — это код (`environment_mismatch`, `low_disk`, `no_restore`, …) и подробность `details.detail`: имена разошедшихся сервисов, файлов и переменных, без значений и секретов. Образ нового `updater` скачивается и helper запускается уже после ответа, независимо от соединения с хабом. Helper сохраняет прежние файлы как `<файл>.<версия>.prev`, ставит новые, выполняет `docker compose pull` и `docker compose up -d`. Стек на несколько минут останавливается, идущие сессии прерываются. `.env` и `compose.override.yaml` не меняются. Повторная доставка того же запроса возвращает тот же прогон и второй раз ничего не запускает.

| Итог | Что произошло | Что делать |
| --- | --- | --- |
| `done` | Новый выпуск запустился, хаб отвечает | ничего |
| `restored`, `pull_failed` | Новые образы не скачались; файлы вернулись, старый выпуск работает | проверить сеть и реестр, повторить |
| `failed`, `pull_failed` | Образ нового `updater` не скачался уже после ответа хабу; файлы установки не менялись | проверить сеть и реестр, повторить |
| `restored`, код из журнала `init` | `init` отказал до миграций; файлы вернулись, старый выпуск работает | исправить причину из `docker compose logs init` и повторить |
| `failed`, `timeout` | `up -d` не уложился в 30 минут | смотреть журнал; автоматического отката нет |
| `failed`, `helper_lost` | Контейнер обновления пропал (перезагрузка, нехватка памяти) | смотреть журнал; повторить ту же версию |
| `failed` после миграций | Новый выпуск не поднялся после точки возврата | повтор той же версии или ручное вмешательство; обновление на другую версию отклоняется, пока установка не заработает на этой версии |

Если после сбоя стек сам поднялся на новой версии (перезагрузка, ручной `docker compose up -d`), повтор этой версии не нужен: обновление на следующий выпуск снова разрешено, как только хаб и файлы установки называют эту же версию.

Итог последнего прогона `updater` печатает при старте, поэтому его видно и в `docker compose logs updater`. Запись целиком и журнал helper лежат в томе состояния:

```bash
docker compose exec updater cat /state/run.json
docker compose exec updater sh -c 'ls /state/runs && cat /state/runs/*.log'
```

Если контейнер `updater` не запускается, причина — в `docker compose logs updater`; без него кнопка недоступна, а обновление командой выше работает.

Чистка завершённых контейнеров (`docker container prune`) обновлению не мешает: сервис из файлов, у которого не осталось контейнера (например, уже отработавший `init`), расхождением не считается. Обратное — работающий контейнер, которого нет в файлах, — по-прежнему отказ `environment_mismatch`.

Что делает `init` перед запуском нового хаба:

1. Сверяет тома между собой. По частично потерянной установке новая не создаётся.
2. Отказывает, если схема базы новее, чем знает этот выпуск, ещё до первой записи.
3. Если выпуск меняет схему, снимает дамп базы (`pg_dump -Fc`) во временный файл, проверяет его оглавление, читает архив целиком и только затем называет `pre-<из>-to-<в>-<время>.dump` в томе `backups`. Без проверенного дампа миграции не начинаются.
4. Записывает попытку обновления (откуда, куда, какой дамп) в `attempt.json` в томе `backups` с копией в `hub-etc`. Повтор неудавшегося обновления использует тот же дамп и не снимает новый с промежуточной схемы.
5. Применяет миграции.

Лишние дампы убирает очередной запуск `init`, и только после того, как хаб успешно стартовал на новой версии: остаются пять новейших. Если `init` отказал, хаб, web и воркер не запускаются; причина — в `docker compose logs init`.

<a id="restore"></a>

## Откат и восстановление

**Откат на прежний выпуск и восстановление из копии пока не поддерживаются.** Команды восстановления нет: чтобы вернуть базу назад, хаб должен сверить её с воркерами, а этот протокол ([recovery.md](../design/recovery.md)) ещё не реализован. Файлы `*.prev` и дампы сохраняются, но поддерживаемого способа вернуться по ним нет.

Что хранить:

- том `backups` с проверенными дампами базы, снятыми перед обновлениями. Дамп содержит только базу;
- согласованную копию томов `postgres`, `hub-data` (вложения), `hub-etc` (тождество установки и УЦ) и `pg-secret` (пароль базы). Эти четыре тома имеют смысл только вместе и снятые в один момент;
- по желанию `worker-home`: входы CLI, их истории, изолированные рабочие копии агентов с незакоммиченными правками и журнал воркера;
- `caddy-data` в режиме `internal`, `.env` и сами проекты.

Тома `proxy-secret`, `worker-conf`, `speech-run`, `speech-models` и `speech-cache` создаются заново. Полное имя тома — `<имя проекта>_<том>`, например `canterlot-aio_postgres`.

Копия на остановленном стеке:

```bash
docker compose stop
mkdir -m 700 canterlot-copy
for v in postgres hub-data hub-etc pg-secret backups; do
  docker run --rm -v "canterlot-aio_$v:/v:ro" -v "$PWD/canterlot-copy:/out" alpine tar -C /v -cf "/out/$v.tar" .
done
docker compose up -d
```

В копии лежат ключ УЦ и пароль базы, держите её как секрет. Только дампы можно забрать и без остановки: `docker compose cp init:/var/lib/canterlot/backups ./canterlot-backups`.

`docker compose down` тома сохраняет. `docker compose down -v` удаляет всю установку вместе с дампами.

### Если стек не запускается

Сообщение с причиной ищите в `docker compose logs init`, `docker compose logs secrets` или `docker compose logs hub`. Пока причина не ясна, не удаляйте тома: чаще всего том не пропал, а подключён не тот (другое имя проекта, правки в compose-файлах).

| Сообщение | Что случилось | Что делать |
| --- | --- | --- |
| `schema_newer_than_binary from=… to=…` | запущен выпуск старее схемы базы | вернуть compose-файлы более нового выпуска (они в `release-X.Y.Z/`) и `docker compose up -d` |
| `pending_migrations from=… to=…` | хаб запущен, а `init` не отработал | `docker compose up -d` |
| `backup_unusable dump=…` | обновление прервано на середине, а исходный дамп потерян или повреждён | вернуть в том `backups` файл дампа с этим именем из своей копии и повторить |
| `attempt_invalid` | запись о попытке обновления не читается | поддерживаемого пути нет; сохраните тома |
| `secret_missing_pg` | том `pg-secret` потерял пароль существующей базы | вернуть том |
| `secret_missing_proxy` | в томе `proxy-secret` нет секрета | `docker compose up -d && docker compose restart hub`: служба `secrets` создаст его заново, а работающий хаб читает секрет только при старте |
| `db_without_manifest`, `manifest_without_db` | база и `hub-etc` не пара: один из томов пуст или чужой | вернуть тот том |
| `identity_mismatch` | тома от разных установок | подключить тома одной установки |
| `data_missing`, `data_without_identity` | потерян `hub-data` либо остались данные без тождества установки | вернуть тома |
| `ca_missing`, `ca_mismatch`, `ca_expired` | УЦ установки в `hub-etc` потерян, не тот или просрочен | вернуть `hub-etc` |
| `restore_pending` | в манифесте стоит незаконченное восстановление | поддерживаемого пути нет; сохраните тома |

Код выхода `init` 3 означает, что `bootstrap run` остановился до шага миграций и незакрытой попытки обновления нет: база та же, что была, и вернуть прежние compose-файлы безопасно. Любой другой отказ `init` выходит с кодом 1: если миграции уже начались, прежние файлы базе не пара.

Если вернуть потерянное нечем, поддерживаемый выход — новая установка: сначала скопируйте то, что осталось (хотя бы `backups`), затем `docker compose down -v` и `docker compose up -d`. История сессий при этом теряется, каталог проектов остаётся.

Другие отказы `init` (`db_unreachable`, `pg_dump_failed`, `invalid CANTERLOT_…`) миграций не начинают: исправьте названную причину (база, свободное место, значение переменной) и повторите `docker compose up -d`.

## Отличия от родного воркера

Машина `compose` — это воркер в контейнере, а не ваш хост.

- Из файлов хоста агенты видят только `/workspace`. Ваши настройки, плагины и входы CLI с хоста в контейнер не попадают.
- В образе есть git, curl, клиент ssh, Node 24 и npm. Компиляторов, Python и Docker нет, а ставить пакеты системы агенту нечем: он не root.
- `worker.toml` пересоздаётся при каждом запуске, поэтому свои корни, метки учётных записей и раннеры по SSH не настроить. Из настроек воркера через `.env` задаются только [провайдеры и модели OpenCode](#opencode-providers).
- Остановка, перезапуск и обновление контейнера заканчивают сессии и задачи с итогом `machine_shutdown`. Родной воркер переживает свой перезапуск, не трогая сессии.
- Карточка машины помечена «контейнер»: CPU и память — пределы контейнера, средней нагрузки нет.
- CodexBar в образе нет: вне идущих сессий лимиты Claude и OpenCode Go не опрашиваются.
- Версии CLI закреплены выпуском; меняет их переменная `CANTERLOT_CLI_<ИМЯ>`, а не `npm i -g`.
- Режим «только чтение» у Codex требует [`compose.sandbox.yaml`](#режим-только-чтение-у-codex).

Если что-то из этого мешает, оставьте хаб в Docker и [подключите рабочую машину](#другая-машина-с-родным-воркером) с родным воркером.
